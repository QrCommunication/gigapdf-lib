//! **Fixed-layout export** — one page per source page, the page rendered without
//! its text as the background picture, and one absolutely positioned, editable
//! text box per text fragment at the fragment's exact box.
//!
//! This is the 1:1 counterpart of [`crate::convert::export_model`], which
//! rebuilds flowing paragraphs from the reconstructed model and therefore drops
//! the page geometry (measured on real documents: 36 % of the words kept, a
//! median position error of 296 pt, 1 page becoming 2).
//!
//! # What goes where
//!
//! * **Background picture** — [`Document::render_page_fixed_background`], so the
//!   picture carries vectors, images, shadings, patterns and the annotations'
//!   non-text ink, but neither page text nor annotation values.
//! * **Text boxes** — one per *fragment*: a run's [`TextSegment`](crate::content::TextSegment)s
//!   when it has any (justified / positioned text tiles per word), the run itself
//!   otherwise. Each box is anchored to the page at the fragment's exact
//!   position, sized to the fragment's advance, bottom-anchored so the baseline
//!   lands on the source baseline, with zero insets and no wrapping.
//! * **Painted into the picture instead** — mirrored, sheared or translucent
//!   text, and text under a non-normal blend mode. ODF rotates its frames at any
//!   angle. DOCX uses vertical text boxes for quarter turns. Other angles keep
//!   their exact source ink in the picture and gain a horizontal searchable
//!   underlay: LibreOffice only rotates arbitrary text as WordArt, which changes
//!   the glyphs and is outlined on PDF export.
//! * **Below the page picture** — invisible runs (rendering mode 3/7, zero fill
//!   alpha) and text covered by later opaque content. DOCX emits those before the
//!   background so they remain extractible without resurfacing. The visible part
//!   of a partially covered run is restored from the paint-order prefix ending
//!   at its cover. Empty or whitespace-only runs are not emitted. Annotation text
//!   follows the same emitted/painted split as page text; the background keeps
//!   only the appearance's non-text ink, so a filled value stays editable.
//!
//! # Coordinates
//!
//! The engine reports fragment boxes in **page user space, origin bottom-left**;
//! a fragment's box spans `[baseline − 0.2·size, baseline + size]` vertically
//! (see `content::text_bounds`), so the baseline is at `y + height / 6` for
//! upright text. Everything is mapped into the **displayed** frame (the page as
//! a reader sees it after `/Rotate`), in points, origin top-left, y down.

use std::collections::{BTreeMap, BTreeSet};

use crate::content::{Bounds, ElementKind};
use crate::convert::zip::ZipWriter;
use crate::document::{Document, PageRenderOptions, TextElementInfo};
use crate::raster::Canvas;
use crate::text::Direction;

/// EMU (English Metric Units) per point — the unit of every DrawingML offset.
const EMU_PER_PT: f64 = 12700.0;
/// Twips per point — the unit of `w:pgSz` / `w:spacing`.
const TWIPS_PER_PT: f64 = 20.0;

/// How a right-to-left fragment's text is written into its text box.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RtlTextOrder {
    /// Write the fragment in its **drawn** (visual) order inside a left-to-right
    /// override (`U+202D … U+202C`). The page then renders exactly what the
    /// source drew, whatever the consumer's bidi implementation does — measured:
    /// LibreOffice neither mirrors brackets nor keeps a mixed digit/Hebrew run in
    /// one piece, which costs words on a Hebrew form. The cost is that the text
    /// is stored visually, so a right-to-left line reads mirrored in an editor.
    #[default]
    Visual,
    /// Write the fragment in the engine's **logical** order, marked right-to-left
    /// (`w:bidi` + `w:rtl`). Readable and editable, but the rendering depends on
    /// the consumer's bidi: LibreOffice splits a mixed run into one show
    /// operation per direction level (which text extractors read as word breaks)
    /// and leaves brackets unmirrored.
    Logical,
}

/// Knobs of the fixed-layout export.
#[derive(Debug, Clone)]
pub struct FixedLayoutOptions {
    /// Device pixels per PDF point for the background picture. `2.0` (144 dpi)
    /// keeps a 21-page A4 document around 2.4 MB of background; `1.0` halves it
    /// at the price of visibly soft vectors.
    pub background_scale: f64,
    /// Keep form-field (`/Subtype /Widget`) appearance streams' **non-text** ink
    /// (borders, backgrounds, check marks) in the background picture. The field's
    /// text is always emitted as an editable box and removed from the picture, so
    /// it stays extractable without being doubled. When `false`, the widget's own
    /// border/background is omitted too.
    pub background_keeps_widget_appearances: bool,
    /// How right-to-left fragments are written — see [`RtlTextOrder`].
    pub rtl_text_order: RtlTextOrder,
}

impl Default for FixedLayoutOptions {
    fn default() -> Self {
        Self {
            background_scale: 2.0,
            background_keeps_widget_appearances: true,
            rtl_text_order: RtlTextOrder::Visual,
        }
    }
}

// ── displayed frame ─────────────────────────────────────────────────────────

/// A page's **displayed** frame: the `/MediaBox` plus the `/Rotate` a viewer
/// applies to it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Frame {
    pub(crate) left: f64,
    pub(crate) bottom: f64,
    /// Media-box extents (unrotated).
    pub(crate) w: f64,
    pub(crate) h: f64,
    /// `/Rotate` normalized to 0/90/180/270 — the viewer's clockwise rotation.
    pub(crate) rotation: i32,
    /// Displayed size (swapped for 90°/270°).
    pub(crate) width: f64,
    pub(crate) height: f64,
}

impl Frame {
    pub(crate) fn new(media: [f64; 4], rotation: i32) -> Frame {
        let left = media[0];
        let bottom = media[1];
        let w = (media[2] - media[0]).abs();
        let h = (media[3] - media[1]).abs();
        let rotation = rotation.rem_euclid(360);
        let (width, height) = if rotation == 90 || rotation == 270 {
            (h, w)
        } else {
            (w, h)
        };
        Frame {
            left,
            bottom,
            w,
            h,
            rotation,
            width,
            height,
        }
    }

    /// A page-space point (origin bottom-left) → displayed space (origin
    /// top-left, y down). Mirrors the rasterizer's device mapping followed by a
    /// clockwise `/Rotate` of the picture.
    pub(crate) fn point(&self, x: f64, y: f64) -> (f64, f64) {
        let dx = x - self.left;
        let dy = self.bottom + self.h - y;
        match self.rotation {
            90 => (self.h - dy, dx),
            180 => (self.w - dx, dy),
            270 => (dy, self.w - dx),
            _ => (dx, dy),
        }
    }

    /// A page-space direction (y up) → displayed direction (y down).
    pub(crate) fn direction(&self, dx: f64, dy: f64) -> (f64, f64) {
        match self.rotation {
            90 => (dy, dx),
            180 => (-dx, dy),
            270 => (-dy, -dx),
            _ => (dx, -dy),
        }
    }
}

// ── fragments ───────────────────────────────────────────────────────────────

/// One positioned piece of text to place as a text box.
#[derive(Debug, Clone)]
pub(crate) struct Fragment {
    pub(crate) text: String,
    /// Page-space box (origin bottom-left), as the engine reports it.
    pub(crate) bounds: Bounds,
    pub(crate) size: f64,
    pub(crate) font_key: (String, String),
    pub(crate) fallback_family: String,
    pub(crate) bold: bool,
    pub(crate) italic: bool,
    pub(crate) color: [f64; 3],
    pub(crate) rotation_deg: f64,
    pub(crate) scale_x: f64,
    pub(crate) scale_y: f64,
    pub(crate) skew_x: f64,
    pub(crate) direction: Direction,
    /// The fragment is written in drawn order inside an LRO override, so it must
    /// be laid out left-to-right (no `w:bidi`, no `w:rtl`).
    pub(crate) force_ltr: bool,
    /// The source does not show this text (invisible mode or a later opaque
    /// cover). DOCX keeps it below the page picture, where it stays searchable.
    pub(crate) hidden: bool,
}

#[derive(Debug, Clone, Copy)]
struct Painted {
    quad: Quad,
    /// Paint-order prefix whose full layer carries the visible part of an
    /// occluded fragment without pulling in any later text.
    prefix_ops: Option<usize>,
}

/// A fragment's text frame: the pen origin **on the baseline**, the unit vectors
/// of the baseline and of the glyph "up" axis, the advance, the frame height and
/// how much of that height sits below the baseline (the engine's frame spans
/// `[baseline − 0.2·size, baseline + size]`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Quad {
    pub(crate) origin: (f64, f64),
    pub(crate) dir: (f64, f64),
    pub(crate) up: (f64, f64),
    pub(crate) advance: f64,
    pub(crate) height: f64,
    pub(crate) descender: f64,
}

impl Quad {
    /// The four corners of the fragment's text frame, in page space.
    pub(crate) fn corners(&self) -> [(f64, f64); 4] {
        let (ox, oy) = self.origin;
        let (dx, dy) = self.dir;
        let (ux, uy) = self.up;
        let a = self.advance;
        let (lo, hi) = (-self.descender, self.height - self.descender);
        [
            (ox + ux * lo, oy + uy * lo),
            (ox + dx * a + ux * lo, oy + dy * a + uy * lo),
            (ox + dx * a + ux * hi, oy + dy * a + uy * hi),
            (ox + ux * hi, oy + uy * hi),
        ]
    }
}

/// The text frame of a fragment box.
///
/// Upright text (the overwhelming majority) needs no inversion: the engine box
/// already spans the pen advance horizontally and `[baseline − 0.2·size,
/// baseline + size]` vertically, so the baseline is at `y + height / 6`.
///
/// Rotated text is reconstructed from the box, which the engine builds as the
/// axis-aligned hull of the rotated frame: with the frame height known
/// (`1.2 · size`), the advance follows from the hull's width or height, and the
/// origin from the hull centre.
pub(crate) fn quad_of(bounds: &Bounds, size: f64, rotation_deg: f64) -> Quad {
    let upright = rotation_deg.abs() < 0.01 || (rotation_deg.abs() - 180.0).abs() < 0.01;
    if upright {
        // A 180° run is drawn upside down: the baseline sits at the top of the
        // box and the glyphs grow downwards.
        let flipped = (rotation_deg.abs() - 180.0).abs() < 0.01;
        return if flipped {
            Quad {
                origin: (
                    bounds.x + bounds.width,
                    bounds.y + bounds.height * 5.0 / 6.0,
                ),
                dir: (-1.0, 0.0),
                up: (0.0, -1.0),
                advance: bounds.width,
                height: bounds.height,
                descender: bounds.height / 6.0,
            }
        } else {
            Quad {
                origin: (bounds.x, bounds.y + bounds.height / 6.0),
                dir: (1.0, 0.0),
                up: (0.0, 1.0),
                advance: bounds.width,
                height: bounds.height,
                descender: bounds.height / 6.0,
            }
        };
    }
    let theta = rotation_deg.to_radians();
    let (sin, cos) = theta.sin_cos();
    let dir = (cos, sin);
    let up = (-sin, cos);
    let frame_h = 1.2 * size;
    let advance = if cos.abs() > 0.2 {
        (bounds.width - frame_h * sin.abs()) / cos.abs()
    } else {
        (bounds.height - frame_h * cos.abs()) / sin.abs()
    }
    .max(0.0);
    // The hull centre is the frame centre, which sits `0.4 · size` above the
    // baseline (the frame spans −0.2·size … +size).
    let cx = bounds.x + bounds.width / 2.0;
    let cy = bounds.y + bounds.height / 2.0;
    Quad {
        origin: (
            cx - dir.0 * advance / 2.0 - up.0 * 0.4 * size,
            cy - dir.1 * advance / 2.0 - up.1 * 0.4 * size,
        ),
        dir,
        up,
        advance,
        height: frame_h,
        descender: 0.2 * size,
    }
}

/// How the consumer of an export draws a **rotated** text box — measured on
/// LibreOffice 26.8, see the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RotatedText {
    /// Any angle: ODF rotates the frame and its text.
    Any,
    /// DOCX keeps arbitrary-angle ink in the picture and adds a searchable
    /// underlay; quarter turns use a real vertical text box.
    Searchable,
    /// Any angle, except a frame whose rotated box would cross the **left**
    /// page edge: LibreOffice's Writer re-anchors such a frame by the overshoot
    /// (measured), which would move the text off its source position.
    AnyExceptLeftEdge,
}

/// The fragment's baseline angle in the **displayed** frame: clockwise, in
/// degrees, `0` for upright text.
pub(crate) fn displayed_angle_deg(fragment: &Fragment, frame: &Frame) -> f64 {
    let quad = quad_of(&fragment.bounds, fragment.size, fragment.rotation_deg);
    let (dx, dy) = frame.direction(quad.dir.0, quad.dir.1);
    dy.atan2(dx).to_degrees()
}

/// `true` when the displayed angle is a quarter turn LibreOffice's `vert`
/// text direction reproduces exactly.
pub(crate) fn is_quarter_turn(angle_deg: f64) -> bool {
    let a = angle_deg.rem_euclid(360.0);
    (a - 90.0).abs() < 0.05 || (a - 270.0).abs() < 0.05
}

/// The rotated box a writer would emit for a fragment, as
/// `(along, cross, baseline below the top edge)` — a generous upper bound of
/// what `export_fixed_odf::place` computes, enough to know whether the rotated
/// box crosses the left page edge.
fn generous_box(fragment: &Fragment) -> (f64, f64, f64) {
    let quad = quad_of(&fragment.bounds, fragment.size, fragment.rotation_deg);
    let size = fragment.size.max(0.5);
    let cross = 1.5 * size + 2.0;
    let along = quad.advance.max(0.0) + (quad.advance.max(0.0) * 0.30 + 12.0);
    // The frame's top edge sits above the baseline by the line's ascent; the
    // descent is at most a third of the em for any face the engine reports.
    let below = cross - 0.35 * size;
    (along, cross, below)
}

/// The left edge of the rotated box a writer would emit, in the displayed
/// frame — negative when the box crosses the left page edge.
fn rotated_box_left(fragment: &Fragment, frame: &Frame) -> f64 {
    let quad = quad_of(&fragment.bounds, fragment.size, fragment.rotation_deg);
    let (ox, _oy) = frame.point(quad.origin.0, quad.origin.1);
    let (dx, dy) = frame.direction(quad.dir.0, quad.dir.1);
    let ux = dy; // the displayed "up" of the rotated frame, x component
    let (along, cross, below) = generous_box(fragment);
    let tx = ox + ux * below;
    // The four corners of the rotated frame: `along` runs along the baseline
    // direction, `cross` downwards from the top edge (against `u`).
    [(0.0, 0.0), (along, 0.0), (0.0, cross), (along, cross)]
        .iter()
        .map(|(a, c)| tx + dx * a - ux * c)
        .fold(f64::INFINITY, f64::min)
}

/// Whether a fragment must be painted into the picture instead of being placed
/// as a text box — no text box the consumer draws can reproduce it.
fn needs_picture(fragment: &Fragment, frame: &Frame, rotated: RotatedText) -> bool {
    if fragment.skew_x.abs() > 0.01 {
        return true;
    }
    if fragment.scale_x <= 0.0 || fragment.scale_y <= 0.0 {
        return true; // mirrored
    }
    let ratio = fragment.scale_x / fragment.scale_y;
    if !(0.05..=6.0).contains(&ratio) {
        return true;
    }
    let angle = displayed_angle_deg(fragment, frame);
    if angle.abs() < 0.01 {
        return false; // upright
    }
    match rotated {
        RotatedText::Any => false,
        RotatedText::Searchable => !is_quarter_turn(angle),
        RotatedText::AnyExceptLeftEdge => rotated_box_left(fragment, frame) < 0.0,
    }
}

// ── fonts ───────────────────────────────────────────────────────────────────

/// One face embedded in the package.
#[derive(Debug, Clone)]
struct Face {
    /// The name written both in `w:rFonts` and in `fontTable.xml` — unique per
    /// program, so two subsets of the same family never fight over one slot.
    family: String,
    /// The obfuscated part bytes (`word/fonts/fontN.odttf`).
    bytes: Vec<u8>,
    /// The `w:fontKey` GUID the obfuscation used.
    guid: String,
    part: String,
    /// Vertical metrics in **em units** (hhea, falling back to OS/2).
    ascent: f64,
    descent: f64,
    line_gap: f64,
}

/// One font program a fragment's text style will reference: the **plain**
/// (unobfuscated) sfnt, renamed so two subsets of the same family never fight
/// over one slot. ODF embeds it as-is in `Fonts/`; the DOCX writer obfuscates it
/// into `word/fonts/fontN.odttf`.
#[derive(Debug, Clone)]
pub(crate) struct FaceProgram {
    /// The name written in the text style's `style:font-name` (ODF) or
    /// `w:rFonts` (DOCX) — unique per program.
    pub(crate) family: String,
    /// The plain sfnt bytes.
    pub(crate) bytes: Vec<u8>,
    /// `"truetype"` or `"otf"` — the container the program really is.
    pub(crate) format: &'static str,
    /// Vertical metrics in **em units** (hhea, falling back to OS/2).
    pub(crate) ascent: f64,
    pub(crate) descent: f64,
    pub(crate) line_gap: f64,
}

/// Vertical metrics in em units, plus the family name, of an sfnt program.
struct ProgramInfo {
    version: u32,
    tables: Vec<([u8; 4], Vec<u8>)>,
    upem: f64,
    ascent: f64,
    descent: f64,
    line_gap: f64,
    family: Option<String>,
}

fn be16(d: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([d[o], d[o + 1]])
}
fn bei16(d: &[u8], o: usize) -> i16 {
    i16::from_be_bytes([d[o], d[o + 1]])
}
fn be32(d: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}

/// Parse an sfnt's table directory and read the vertical metrics + family name.
fn read_program(data: &[u8]) -> Option<ProgramInfo> {
    if data.len() < 12 {
        return None;
    }
    let version = be32(data, 0);
    if version != 0x0001_0000 && version != 0x4F54_544F && version != 0x7472_7565 {
        return None;
    }
    let n = be16(data, 4) as usize;
    let mut tables = Vec::with_capacity(n);
    for i in 0..n {
        let rec = 12 + i * 16;
        if rec + 16 > data.len() {
            return None;
        }
        let mut tag = [0u8; 4];
        tag.copy_from_slice(&data[rec..rec + 4]);
        let off = be32(data, rec + 8) as usize;
        let len = be32(data, rec + 12) as usize;
        if off + len > data.len() {
            return None;
        }
        tables.push((tag, data[off..off + len].to_vec()));
    }
    let table = |tag: &[u8; 4]| {
        tables
            .iter()
            .find(|(t, _)| t == tag)
            .map(|(_, b)| b.as_slice())
    };

    let upem = table(b"head")
        .filter(|t| t.len() >= 20)
        .map(|t| be16(t, 18) as f64)
        .unwrap_or(1000.0);
    let hhea = table(b"hhea").filter(|t| t.len() >= 10);
    let os2 = table(b"OS/2").filter(|t| t.len() >= 78);
    let (ascent, descent, line_gap) = match (hhea, os2) {
        (Some(h), _) => (
            bei16(h, 4) as f64,
            -(bei16(h, 6) as f64),
            bei16(h, 8) as f64,
        ),
        (None, Some(o)) => (be16(o, 74) as f64, be16(o, 76) as f64, 0.0),
        (None, None) => (0.905 * upem, 0.212 * upem, 0.0),
    };
    let family = table(b"name").and_then(family_from_name_table);
    Some(ProgramInfo {
        version,
        tables,
        upem: if upem > 0.0 { upem } else { 1000.0 },
        ascent: if ascent > 0.0 { ascent } else { 0.905 * upem },
        descent: if descent > 0.0 { descent } else { 0.212 * upem },
        line_gap: line_gap.max(0.0),
        family,
    })
}

/// The family name an sfnt `name` table declares (name id 1, then 16, then the
/// PostScript name with its subset prefix stripped).
fn family_from_name_table(table: &[u8]) -> Option<String> {
    if table.len() < 6 {
        return None;
    }
    let count = be16(table, 2) as usize;
    let str_off = be16(table, 4) as usize;
    let mut by_id: BTreeMap<u16, String> = BTreeMap::new();
    for r in 0..count {
        let ro = 6 + r * 12;
        if ro + 12 > table.len() {
            break;
        }
        let platform = be16(table, ro);
        let name_id = be16(table, ro + 6);
        let length = be16(table, ro + 8) as usize;
        let offset = be16(table, ro + 10) as usize;
        let start = str_off + offset;
        if start + length > table.len() {
            continue;
        }
        let raw = &table[start..start + length];
        let text = if platform == 3 || platform == 0 {
            let units: Vec<u16> = raw
                .chunks_exact(2)
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .collect();
            String::from_utf16_lossy(&units)
        } else {
            String::from_utf8_lossy(raw).into_owned()
        };
        by_id.entry(name_id).or_insert(text);
    }
    let clean = |s: String| {
        // `ABCDEF+Family` → `Family`.
        match s.split_once('+') {
            Some((prefix, rest))
                if prefix.len() == 6 && prefix.chars().all(|c| c.is_ascii_uppercase()) =>
            {
                rest.to_string()
            }
            _ => s,
        }
    };
    for id in [1u16, 16, 4, 6] {
        if let Some(name) = by_id.get(&id) {
            let name = clean(name.trim().to_string());
            if !name.is_empty() {
                return Some(name);
            }
        }
    }
    None
}

/// A minimal `name` table (platform 3, encoding 1, language 0x409) declaring
/// `family` as every name a matcher looks at.
fn build_name_table(family: &str) -> Vec<u8> {
    let post_script: String = family
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    let records: [(u16, &str); 6] = [
        (1, family),
        (2, "Regular"),
        (3, family),
        (4, family),
        (
            6,
            if post_script.is_empty() {
                "GigaPDFFace"
            } else {
                &post_script
            },
        ),
        (16, family),
    ];
    let mut string_data = Vec::new();
    let mut headers = Vec::new();
    for (id, value) in records {
        let utf16: Vec<u16> = value.encode_utf16().collect();
        let offset = string_data.len();
        for unit in &utf16 {
            string_data.extend_from_slice(&unit.to_be_bytes());
        }
        headers.push((id, utf16.len() * 2, offset));
    }
    let mut t = Vec::new();
    t.extend_from_slice(&0u16.to_be_bytes()); // format 0
    t.extend_from_slice(&(headers.len() as u16).to_be_bytes());
    t.extend_from_slice(&((6 + headers.len() * 12) as u16).to_be_bytes());
    for (id, length, offset) in &headers {
        t.extend_from_slice(&3u16.to_be_bytes()); // platform: Windows
        t.extend_from_slice(&1u16.to_be_bytes()); // encoding: Unicode BMP
        t.extend_from_slice(&0x0409u16.to_be_bytes()); // language: en-US
        t.extend_from_slice(&id.to_be_bytes());
        t.extend_from_slice(&(*length as u16).to_be_bytes());
        t.extend_from_slice(&(*offset as u16).to_be_bytes());
    }
    t.extend_from_slice(&string_data);
    t
}

/// Rebuild an sfnt with `family` as its declared name (every other table kept).
fn rebuild_with_family(program: &ProgramInfo, family: &str) -> Vec<u8> {
    let mut tables: Vec<([u8; 4], Vec<u8>)> = program
        .tables
        .iter()
        .filter(|(tag, _)| tag != b"name")
        .cloned()
        .collect();
    tables.push((*b"name", build_name_table(family)));
    tables.sort_by(|a, b| a.0.cmp(&b.0));
    let mut refs: Vec<(&[u8; 4], Vec<u8>)> = tables
        .iter()
        .map(|(tag, bytes)| (tag, bytes.clone()))
        .collect();
    crate::font::cff_to_otf::assemble_sfnt(program.version, &mut refs)
}

// ── page collection ─────────────────────────────────────────────────────────

/// One exported page: its displayed frame, its background picture and its
/// fragments.
pub(crate) struct Page {
    pub(crate) frame: Frame,
    pub(crate) background: Vec<u8>,
    pub(crate) fragments: Vec<Fragment>,
}

/// Build the export model of every page.
pub(crate) fn collect_pages(
    doc: &Document,
    options: &FixedLayoutOptions,
    rotated: RotatedText,
) -> Vec<Page> {
    let mut pages = Vec::new();
    let count = doc.page_count() as u32;
    for page_no in 1..=count {
        let Ok(media) = doc.page_media_box(page_no) else {
            continue;
        };
        let rotation = doc.page_info(page_no).map(|(_, _, r)| r).unwrap_or(0);
        let frame = Frame::new(media, rotation);
        let elements = doc.page_text_elements(page_no);

        // Each run's **drawn** character order, recovered from `page_text_runs`
        // (which does not apply the logical reordering `page_text_elements`
        // does). Top-level runs are renumbered exactly like the element index.
        let mut drawn: BTreeMap<usize, String> = BTreeMap::new();
        let mut top_run = 0usize;
        for run in doc.page_text_runs(page_no).unwrap_or_default() {
            if run.op_position == usize::MAX {
                continue; // inside a form XObject
            }
            drawn.insert(top_run, run.text);
            top_run += 1;
        }

        let mut fragments = Vec::new();
        let mut fragment_runs = Vec::new();
        let mut painted: Vec<Painted> = Vec::new();
        for (run_index, element) in elements.iter().enumerate() {
            if !is_emitted(element) {
                continue;
            }
            // A right-to-left run has no segments (the engine only tiles
            // horizontal left-to-right runs), so its visual order matters.
            let (text, force_ltr) = if element.segments.is_empty() {
                match (options.rtl_text_order, element.direction) {
                    (RtlTextOrder::Visual, Direction::Rtl) => {
                        match drawn.get(&element.index).filter(|raw| {
                            !element.from_annotation
                                && element.index != usize::MAX
                                && same_characters(raw, &element.text)
                        }) {
                            Some(raw) => (visual_order(raw, element.scale_x), true),
                            None => (element.text.clone(), false),
                        }
                    }
                    _ => (element.text.clone(), false),
                }
            } else {
                (String::new(), false)
            };
            let pieces: Vec<(String, Bounds, f64, f64)> = if element.segments.is_empty() {
                vec![(
                    text,
                    Bounds {
                        x: element.x,
                        y: element.y,
                        width: element.width,
                        height: element.height,
                    },
                    0.0,
                    0.0,
                )]
            } else {
                element
                    .segments
                    .iter()
                    .map(|s| (s.text.clone(), s.bounds, s.char_spacing, s.word_spacing))
                    .collect()
            };
            for (text, bounds, _char_spacing, _word_spacing) in pieces {
                if text.trim().is_empty() {
                    continue;
                }
                let fragment = Fragment {
                    text,
                    bounds,
                    force_ltr,
                    size: element.font_size,
                    font_key: (element.font_id.clone(), element.base_font.clone()),
                    fallback_family: element.font_family.clone(),
                    bold: element.bold,
                    italic: element.italic,
                    color: element.color,
                    rotation_deg: element.rotation_deg,
                    scale_x: element.scale_x,
                    scale_y: element.scale_y,
                    skew_x: element.skew_x,
                    direction: element.direction,
                    hidden: matches!(element.rendering_mode, 3 | 7) || element.fill_alpha <= 0.0,
                };
                if needs_picture(&fragment, &frame, rotated)
                    || element.fill_alpha < 0.98
                    || !normal_blend(element)
                {
                    painted.push(Painted {
                        quad: quad_of(&fragment.bounds, fragment.size, fragment.rotation_deg),
                        prefix_ops: None,
                    });
                    let arbitrary = matches!(rotated, RotatedText::Searchable)
                        && !is_quarter_turn(displayed_angle_deg(&fragment, &frame));
                    if arbitrary {
                        let mut underlay = fragment.clone();
                        underlay.hidden = true;
                        fragment_runs.push(run_index);
                        fragments.push(underlay);
                    }
                } else {
                    fragment_runs.push(run_index);
                    fragments.push(fragment);
                }
            }
        }

        apply_occlusion(
            doc,
            page_no,
            media,
            options,
            &fragment_runs,
            &mut fragments,
            &mut painted,
        );
        let background = render_background(doc, page_no, options, &frame, &painted);
        pages.push(Page {
            frame,
            background,
            fragments,
        });
    }
    pages
}

/// Whether two strings carry the same characters (the logical reordering only
/// permutes and mirrors, so a genuine run matches its drawn order).
fn same_characters(a: &str, b: &str) -> bool {
    let mut counts: BTreeMap<char, i32> = BTreeMap::new();
    for c in a.chars() {
        *counts.entry(c).or_insert(0) += 1;
    }
    for c in b.chars() {
        match counts.get_mut(&c) {
            Some(n) if *n > 0 => *n -= 1,
            _ => return false,
        }
    }
    counts.values().all(|n| *n == 0)
}

/// The **drawn** order of a right-to-left run, ready to be laid out
/// left-to-right inside an LRO override.
///
/// `raw` is the run's glyph sequence as the content stream shows it, and
/// `scale_x` the horizontal scale of its text matrix. That scale settles the
/// order geometrically, without the final-letter heuristic the engine uses to
/// guess it: a positive scale advances the pen rightward, so the first glyph
/// shown is the leftmost one and the sequence already *is* the visual order
/// (what every producer that stores right-to-left text visually does). A
/// negative scale draws it mirrored — the producer stored logical order and
/// reversed the pen — so the visual order is the bidi reorder of the
/// bracket-mirrored sequence.
fn visual_order(raw: &str, scale_x: f64) -> String {
    use crate::content::mirror_char;
    if scale_x > 0.0 {
        return raw.to_string();
    }
    let mirrored: String = raw.chars().map(mirror_char).collect();
    let atoms: Vec<String> = mirrored.chars().map(|c| c.to_string()).collect();
    let refs: Vec<&str> = atoms.iter().map(|a| a.as_str()).collect();
    let order = crate::html::bidi::reorder(&refs, 1);
    order.iter().map(|&i| refs[i]).collect()
}

fn normal_blend(element: &TextElementInfo) -> bool {
    matches!(
        element.blend_mode.as_deref(),
        None | Some("Normal") | Some("Compatible")
    )
}

/// Whether a text element becomes an editable text box.
fn is_emitted(element: &TextElementInfo) -> bool {
    !element.text.trim().is_empty() || !element.segments.is_empty()
}

#[derive(Clone, Copy)]
struct Cover {
    pos: usize,
    op_end: usize,
    bounds: Bounds,
    /// A filled vector path is opaque by geometry; images and other paths need
    /// the raster check to avoid treating a hollow stroke as a cover.
    certain: bool,
}

fn apply_occlusion(
    doc: &Document,
    page_no: u32,
    media: [f64; 4],
    options: &FixedLayoutOptions,
    fragment_runs: &[usize],
    fragments: &mut [Fragment],
    painted: &mut Vec<Painted>,
) {
    let Ok(elements) = doc.page_elements_deep(page_no) else {
        return;
    };
    let top_level = doc.page_elements(page_no).unwrap_or_default();
    let filled_paths: BTreeSet<usize> = doc
        .page_vector_paths(page_no)
        .unwrap_or_default()
        .into_iter()
        .filter(|path| path.fill.is_some() && path.fill_alpha >= 0.999)
        .filter_map(|path| {
            top_level
                .iter()
                .find(|element| element.index == path.index)
                .map(|element| element.op_end)
        })
        .collect();
    let mut run_pos = Vec::new();
    let mut covers = Vec::new();
    for (pos, element) in elements.iter().enumerate() {
        match element.kind {
            ElementKind::Text => run_pos.push(pos),
            ElementKind::Image | ElementKind::Path => {
                let opaque = element.fill_alpha.unwrap_or(1.0) >= 0.999
                    && element
                        .blend_mode
                        .as_deref()
                        .map(|mode| mode.eq_ignore_ascii_case("normal"))
                        .unwrap_or(true);
                if let (true, Some(bounds), false) = (opaque, element.bounds, element.nested) {
                    covers.push(Cover {
                        pos,
                        op_end: element.op_end,
                        bounds,
                        certain: element.kind == ElementKind::Path
                            && filled_paths.contains(&element.op_end),
                    });
                }
            }
        }
    }
    if covers.is_empty() {
        return;
    }

    let scale = options.background_scale.max(0.01);
    let mut verified: BTreeMap<usize, Option<(Canvas, Canvas)>> = BTreeMap::new();
    for (index, fragment) in fragments.iter_mut().enumerate() {
        if fragment.hidden {
            continue;
        }
        let Some(&run_pos) = fragment_runs.get(index).and_then(|run| run_pos.get(*run)) else {
            continue;
        };
        for cover in covers.iter().filter(|cover| cover.pos > run_pos) {
            if !overlaps(&fragment.bounds, &cover.bounds) {
                continue;
            }
            if !cover.certain {
                let layers = verified.entry(cover.op_end).or_insert_with(|| {
                    doc.render_page_prefix_layers(page_no, media, scale, cover.op_end)
                        .ok()
                });
                let Some((full, textless)) = layers.as_ref() else {
                    continue;
                };
                let covered = intersection(&fragment.bounds, &cover.bounds);
                if region_visible(full, textless, media, scale, &covered) {
                    continue;
                }
            }
            fragment.hidden = true;
            if !contains(&cover.bounds, &fragment.bounds) {
                painted.push(Painted {
                    quad: quad_of(&fragment.bounds, fragment.size, fragment.rotation_deg),
                    prefix_ops: Some(cover.op_end),
                });
            }
            break;
        }
    }
}

fn contains(outer: &Bounds, inner: &Bounds) -> bool {
    inner.x >= outer.x - 1e-6
        && inner.y >= outer.y - 1e-6
        && inner.x + inner.width <= outer.x + outer.width + 1e-6
        && inner.y + inner.height <= outer.y + outer.height + 1e-6
}

fn overlaps(a: &Bounds, b: &Bounds) -> bool {
    a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height
}

fn intersection(a: &Bounds, b: &Bounds) -> Bounds {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    Bounds {
        x,
        y,
        width: (a.x + a.width).min(b.x + b.width) - x,
        height: (a.y + a.height).min(b.y + b.height) - y,
    }
}

/// Does the full/textless pair differ inside the covered region? Equal pixels
/// prove that the cover really hides the text; a hollow or translucent path
/// leaves a difference and therefore does not send the fragment below it.
fn region_visible(
    full: &Canvas,
    textless: &Canvas,
    media: [f64; 4],
    scale: f64,
    bounds: &Bounds,
) -> bool {
    if full.width != textless.width || full.height != textless.height {
        return true;
    }
    if bounds.width <= 0.0 || bounds.height <= 0.0 {
        return false;
    }
    let px0 = ((bounds.x - media[0]) * scale).floor().max(0.0) as u32;
    let px1 = ((bounds.x + bounds.width - media[0]) * scale)
        .ceil()
        .min(full.width as f64) as u32;
    let py0 = ((media[3] - bounds.y - bounds.height) * scale)
        .floor()
        .max(0.0) as u32;
    let py1 = ((media[3] - bounds.y) * scale)
        .ceil()
        .min(full.height as f64) as u32;
    for y in py0..py1 {
        for x in px0..px1 {
            let i = ((y * full.width + x) * 4) as usize;
            if full.pixels[i..i + 4] != textless.pixels[i..i + 4] {
                return true;
            }
        }
    }
    false
}

/// The page picture: the page without its text, plus the fragments that cannot
/// be text boxes, rotated into the displayed frame.
fn render_background(
    doc: &Document,
    page_no: u32,
    options: &FixedLayoutOptions,
    frame: &Frame,
    painted: &[Painted],
) -> Vec<u8> {
    let scale = options.background_scale.max(0.01);
    let Ok((mut w, mut h, mut pixels)) = doc.render_page_fixed_background(
        page_no,
        scale,
        options.background_keeps_widget_appearances,
    ) else {
        return Vec::new();
    };

    if !painted.is_empty() {
        let mut copy = |item: &Painted, src: &[u8]| {
            let corners = item.quad.corners().map(|(x, y)| {
                let (dx, dy) = (x - frame.left, frame.bottom + frame.h - y);
                (dx * scale, dy * scale)
            });
            copy_quad(&mut pixels, w, h, src, &corners);
        };
        // Fragments that no text box can reproduce keep their pixels from the
        // full page. An occluded fragment instead uses the prefix ending at its
        // cover, so its visible suffix survives without importing later text.
        if painted.iter().any(|item| item.prefix_ops.is_none()) {
            let full_options = PageRenderOptions {
                skip_text: false,
                widget_appearances: options.background_keeps_widget_appearances,
                excluded_elements: Vec::new(),
            };
            if let Ok((fw, fh, full)) = doc.render_page_rgba_options(page_no, scale, &full_options)
            {
                if fw == w && fh == h {
                    for item in painted.iter().filter(|item| item.prefix_ops.is_none()) {
                        copy(item, &full);
                    }
                }
            }
        }
        let media = [
            frame.left,
            frame.bottom,
            frame.left + frame.w,
            frame.bottom + frame.h,
        ];
        let mut prefixes: BTreeMap<usize, Option<Canvas>> = BTreeMap::new();
        for item in painted.iter().filter(|item| item.prefix_ops.is_some()) {
            let op = item.prefix_ops.unwrap();
            let layer = prefixes.entry(op).or_insert_with(|| {
                doc.render_page_prefix_layers(page_no, media, scale, op)
                    .ok()
                    .map(|(full, _)| full)
            });
            if let Some(full) = layer
                .as_ref()
                .filter(|full| full.width == w && full.height == h)
            {
                copy(item, &full.pixels);
            }
        }
    }

    if frame.rotation != 0 {
        let (rw, rh, rotated) = rotate_rgba(&pixels, w, h, frame.rotation);
        w = rw;
        h = rh;
        pixels = rotated;
    }
    crate::raster::Canvas {
        width: w,
        height: h,
        pixels,
    }
    .to_png()
}

/// Copy the pixels of `src` inside the convex quad `corners` (device pixels,
/// y down) into `dst`. The quad is grown by one pixel so anti-aliased edges are
/// not clipped.
fn copy_quad(dst: &mut [u8], dw: u32, dh: u32, src: &[u8], corners: &[(f64, f64); 4]) {
    let cx = corners.iter().map(|c| c.0).sum::<f64>() / 4.0;
    let cy = corners.iter().map(|c| c.1).sum::<f64>() / 4.0;
    let grown: Vec<(f64, f64)> = corners
        .iter()
        .map(|(x, y)| {
            let (dx, dy) = (x - cx, y - cy);
            let len = (dx * dx + dy * dy).sqrt().max(1e-6);
            (x + dx / len, y + dy / len)
        })
        .collect();
    let min_y = grown
        .iter()
        .map(|c| c.1)
        .fold(f64::MAX, f64::min)
        .floor()
        .max(0.0) as i64;
    let max_y = grown
        .iter()
        .map(|c| c.1)
        .fold(f64::MIN, f64::max)
        .ceil()
        .min(dh as f64) as i64;
    for y in min_y..=max_y {
        let yc = y as f64 + 0.5;
        let mut xs: Vec<f64> = Vec::with_capacity(4);
        for i in 0..4 {
            let (x1, y1) = grown[i];
            let (x2, y2) = grown[(i + 1) % 4];
            if (y1 <= yc && y2 > yc) || (y2 <= yc && y1 > yc) {
                let t = (yc - y1) / (y2 - y1);
                xs.push(x1 + t * (x2 - x1));
            }
        }
        if xs.len() < 2 {
            continue;
        }
        xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let xa = xs[0].floor().max(0.0) as usize;
        let xb = (xs[xs.len() - 1].ceil().min(dw as f64) as usize).min(dw as usize);
        for x in xa..xb {
            let index = ((y as usize) * dw as usize + x) * 4;
            if index + 4 <= dst.len() && index + 4 <= src.len() {
                dst[index..index + 4].copy_from_slice(&src[index..index + 4]);
            }
        }
    }
}

/// Rotate an RGBA framebuffer clockwise by `rotation` (0/90/180/270), as a
/// viewer applies `/Rotate`.
fn rotate_rgba(pixels: &[u8], w: u32, h: u32, rotation: i32) -> (u32, u32, Vec<u8>) {
    let (ow, oh) = if rotation % 180 == 90 { (h, w) } else { (w, h) };
    let mut out = vec![0u8; (ow as usize) * (oh as usize) * 4];
    for y in 0..h {
        for x in 0..w {
            let (ox, oy) = match rotation {
                90 => (h - 1 - y, x),
                180 => (w - 1 - x, h - 1 - y),
                270 => (y, w - 1 - x),
                _ => (x, y),
            };
            let src = ((y as usize) * w as usize + x as usize) * 4;
            let dst = ((oy as usize) * ow as usize + ox as usize) * 4;
            out[dst..dst + 4].copy_from_slice(&pixels[src..src + 4]);
        }
    }
    (ow, oh, out)
}

// ── font registry ───────────────────────────────────────────────────────────

/// Every program the emitted fragments use, embedded once and renamed when two
/// subsets would otherwise claim the same family slot. Returns the faces and the
/// `(font id, base font)` → face index map (`None` when nothing embeddable backs
/// the run and the fragment falls back to its family name).
///
/// A run whose font embeds no program (base-14, or a face the PDF does not
/// carry) is backed by the engine's bundled metric-compatible substitute when
/// the family is one of the standard 14 — the same substitution every viewer
/// performs, but pinned inside the package so the metrics are deterministic.
/// Family key → index of the face that serves it, when one does.
type FaceIndex = BTreeMap<(String, String), Option<usize>>;

pub(crate) fn build_face_programs(doc: &Document, pages: &[Page]) -> (Vec<FaceProgram>, FaceIndex) {
    let mut keys: Vec<(String, String)> = Vec::new();
    let mut family_of: BTreeMap<(String, String), String> = BTreeMap::new();
    for page in pages {
        for fragment in &page.fragments {
            if !family_of.contains_key(&fragment.font_key) {
                keys.push(fragment.font_key.clone());
                family_of.insert(fragment.font_key.clone(), fragment.fallback_family.clone());
            }
        }
    }

    // One batched extraction for every embedded program (resolving the physical
    // font table once instead of once per id).
    let requests: Vec<(String, Option<String>)> = keys
        .iter()
        .filter(|(id, _)| !id.is_empty())
        .map(|(id, base)| (id.clone(), Some(base.clone())))
        .collect();
    let extracted = doc.extract_web_fonts_by_ids(&requests);
    let mut extracted_by_id: BTreeMap<String, Option<(Vec<u8>, &'static str)>> = BTreeMap::new();
    for (request, program) in requests.iter().zip(extracted) {
        extracted_by_id.insert(request.0.clone(), program);
    }

    let mut faces: Vec<FaceProgram> = Vec::new();
    let mut used_names: BTreeSet<String> = BTreeSet::new();
    let mut by_key: BTreeMap<(String, String), Option<usize>> = BTreeMap::new();
    let mut bundled_index: BTreeMap<&'static str, usize> = BTreeMap::new();

    for key in &keys {
        let program: Option<(Vec<u8>, &'static str)> = if !key.0.is_empty() {
            extracted_by_id.get(&key.0).cloned().flatten()
        } else {
            let family = family_of.get(key).cloned().unwrap_or_default();
            bundled_program(&key.1).or_else(|| bundled_program(&family))
        };
        let Some((bytes, format)) = program else {
            by_key.insert(key.clone(), None);
            continue;
        };
        if format != "truetype" && format != "otf" {
            by_key.insert(key.clone(), None); // raw CFF / Type 1: not an sfnt
            continue;
        }
        // The same bundled substitute backs many runs — embed it once.
        if key.0.is_empty() {
            if let Some(index) = bundled_index.get(format) {
                by_key.insert(key.clone(), Some(*index));
                continue;
            }
        }
        let Some(info) = read_program(&bytes) else {
            by_key.insert(key.clone(), None);
            continue;
        };
        // Name the face after the PDF's own `/BaseFont` (subset prefix dropped) —
        // a CFF wrapper carries only a synthetic PostScript name in its rebuilt
        // `name` table, and "GigaPDFCFF" would be a useless font name in Word.
        let base_name = base_font_family(&key.1)
            .or_else(|| info.family.clone())
            .unwrap_or_else(|| "GigaPDFFace".to_string());
        let mut family = base_name.clone();
        let mut n = 2;
        while used_names.contains(&family.to_ascii_lowercase()) {
            family = format!("{base_name}-{n}");
            n += 1;
        }
        used_names.insert(family.to_ascii_lowercase());
        let patched = rebuild_with_family(&info, &family);
        let index = faces.len();
        faces.push(FaceProgram {
            family,
            bytes: patched,
            format,
            ascent: info.ascent / info.upem,
            descent: info.descent / info.upem,
            line_gap: info.line_gap / info.upem,
        });
        if key.0.is_empty() {
            bundled_index.insert(format, index);
        }
        by_key.insert(key.clone(), Some(index));
    }
    (faces, by_key)
}

/// The DOCX flavour of [`build_face_programs`]: every program obfuscated the way
/// Word expects it (`word/fonts/fontN.odttf` + the `w:fontKey` GUID).
fn build_faces(doc: &Document, pages: &[Page]) -> (Vec<Face>, FaceIndex) {
    let (programs, by_key) = build_face_programs(doc, pages);
    let faces = programs
        .into_iter()
        .enumerate()
        .map(|(i, program)| {
            let (guid, key_bytes) = crate::convert::export_model::docx_font_key(&program.bytes);
            let bytes =
                crate::convert::office_import::deobfuscate_odttf(&program.bytes, &key_bytes);
            Face {
                family: program.family,
                bytes,
                guid,
                part: format!("fonts/font{}.odttf", i + 1),
                ascent: program.ascent,
                descent: program.descent,
                line_gap: program.line_gap,
            }
        })
        .collect();
    (faces, by_key)
}

/// A PDF `/BaseFont` as a font family name: `ABCDEF+David-Bold` → `David-Bold`.
fn base_font_family(base_font: &str) -> Option<String> {
    let name = base_font.trim();
    if name.is_empty() {
        return None;
    }
    let name = match name.split_once('+') {
        Some((prefix, rest))
            if prefix.len() == 6 && prefix.chars().all(|c| c.is_ascii_uppercase()) =>
        {
            rest
        }
        _ => name,
    };
    (!name.is_empty()).then(|| name.to_string())
}

/// The engine's bundled metric-compatible substitute for a standard-14 family
/// (`Helvetica`/`Arial` → Liberation Sans, `Times` → Liberation Serif,
/// `Courier` → Liberation Mono). `None` for families with no substitute.
fn bundled_program(family: &str) -> Option<(Vec<u8>, &'static str)> {
    use crate::font::bundled::{base14_kind, Base14, FALLBACK_TTF, MONO_TTF, SERIF_TTF};
    let bytes = match base14_kind(family)? {
        Base14::Sans => FALLBACK_TTF,
        Base14::Serif => SERIF_TTF,
        Base14::Mono => MONO_TTF,
        // Symbol / ZapfDingbats have no metric-compatible bundled face.
        _ => return None,
    };
    Some((bytes.to_vec(), "truetype"))
}

// ── DOCX writer ─────────────────────────────────────────────────────────────

fn esc_text(text: &str, out: &mut String) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            // XML 1.0 forbids most control characters outright.
            '\u{09}' | '\u{0A}' | '\u{0D}' => out.push(' '),
            c if (c as u32) < 0x20 || (0x7F..0x9F).contains(&(c as u32)) => {}
            c => out.push(c),
        }
    }
}

fn esc_attr(text: &str, out: &mut String) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
}

fn emu(points: f64) -> i64 {
    (points * EMU_PER_PT).round() as i64
}

fn twips(points: f64) -> i64 {
    (points * TWIPS_PER_PT).round() as i64
}

fn hex_color(color: [f64; 3]) -> String {
    let channel = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!(
        "{:02X}{:02X}{:02X}",
        channel(color[0]),
        channel(color[1]),
        channel(color[2])
    )
}

/// The shape that carries one fragment, in the displayed frame.
struct Shape {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    rot_deg: f64,
    size_pt: f64,
    char_scale: u32,
    spacing_pt: f64,
    /// The text direction a quarter-turn box is written in. Other angles keep
    /// their ink and gain a searchable underlay (see the module docs).
    vertical: Option<Vertical>,
}

/// The two `wps:bodyPr@vert` values that turn a text box's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Vertical {
    /// `vert270`: the text runs bottom-to-top.
    Up,
    /// `vert`: the text runs top-to-bottom.
    Down,
}

impl Vertical {
    fn attr(self) -> &'static str {
        match self {
            Vertical::Up => "vert270",
            Vertical::Down => "vert",
        }
    }
}

/// Place a fragment's text box: the box's bottom edge sits one font descent
/// below the baseline, and the text inside is bottom-anchored, so the first
/// line's baseline lands exactly on the source baseline.
///
/// A quarter turn is written as a **vertical** text box instead of a rotated
/// one: LibreOffice's Writer draws the text of a rotated shape unrotated, but
/// it does turn the text of a `vert`/`vert270` box — and the geometry of such
/// a box is the horizontal one with its axes swapped (measured).
fn shape_for(fragment: &Fragment, frame: &Frame, face: Option<&Face>) -> Shape {
    let searchable_arbitrary = fragment.hidden
        && fragment.rotation_deg.abs() > 0.01
        && !is_quarter_turn(fragment.rotation_deg);
    let quad = if searchable_arbitrary {
        // The underlay is horizontal in the source run's axis-aligned hull, so
        // extractors associate its words with the visible rotated ink's box.
        Quad {
            origin: (
                fragment.bounds.x,
                fragment.bounds.y + fragment.bounds.height / 6.0,
            ),
            dir: (1.0, 0.0),
            up: (0.0, 1.0),
            advance: fragment.bounds.width,
            height: fragment.bounds.height,
            descender: fragment.bounds.height / 6.0,
        }
    } else {
        quad_of(&fragment.bounds, fragment.size, fragment.rotation_deg)
    };
    let (ox, oy) = frame.point(quad.origin.0, quad.origin.1);
    let (dx, dy) = frame.direction(quad.dir.0, quad.dir.1);
    let angle = if searchable_arbitrary {
        0.0
    } else {
        dy.atan2(dx)
    };

    let size_pt = (fragment.size * 2.0).round().max(2.0) / 2.0;
    let (ascent, descent, gap) = match face {
        Some(f) => (f.ascent, f.descent, f.line_gap),
        None => (0.905, 0.212, 0.0),
    };
    let line_height = (ascent + descent + gap) * size_pt;
    let box_h = line_height.max(quad.height).max(1.0) + 1.0;
    let box_w = quad.advance.max(1.0);

    // The rendered size is the rounded half-point; scale the glyphs back so the
    // advance matches the source, then absorb the rounding residual as tracking.
    let char_scale = ((fragment.size / size_pt) * 100.0)
        .round()
        .clamp(1.0, 600.0) as u32;
    let rendered = quad.advance * (size_pt / fragment.size) * (char_scale as f64 / 100.0);
    let chars = fragment.text.chars().count();
    let spacing_pt = if chars > 1 {
        (quad.advance - rendered) / (chars - 1) as f64
    } else {
        0.0
    };

    let degrees = angle.to_degrees();
    if is_quarter_turn(degrees) {
        // A vertical box: the text's along axis is the box's height, its line
        // box the box's width, and the baseline one descent from the line's
        // bottom edge — which is the box's right edge for `vert270` and its
        // left edge for `vert` (measured). The extra length is a wrap guard on
        // the far side: `w:jc="left"` anchors the text at the start, so it
        // never moves the baseline.
        let along = box_w + (box_w * 0.02).max(1.0);
        // A run drawn upwards (the displayed clockwise angle is −90°, i.e. 270°)
        // is a `vert270` box; one drawn downwards (90°) a `vert` box.
        let up = (degrees.rem_euclid(360.0) - 270.0).abs() < 0.05;
        let (x, y) = if up {
            (ox + descent * size_pt - box_h, oy - along)
        } else {
            (ox - descent * size_pt, oy)
        };
        return Shape {
            x,
            y,
            w: box_h,
            h: along,
            rot_deg: 0.0,
            size_pt,
            char_scale,
            spacing_pt,
            vertical: Some(if up { Vertical::Up } else { Vertical::Down }),
        };
    }

    // Displayed "up" axis of the rotated shape (y down).
    let up = (angle.sin(), -angle.cos());
    let center = (
        ox + dx * box_w / 2.0 + up.0 * (box_h / 2.0 - descent * size_pt),
        oy + dy * box_w / 2.0 + up.1 * (box_h / 2.0 - descent * size_pt),
    );

    Shape {
        x: center.0 - box_w / 2.0,
        y: center.1 - box_h / 2.0,
        w: box_w,
        h: box_h,
        rot_deg: degrees,
        size_pt,
        char_scale,
        spacing_pt,
        vertical: None,
    }
}

fn write_text_box(
    out: &mut String,
    id: usize,
    fragment: &Fragment,
    shape: &Shape,
    face: Option<&Face>,
) {
    let rot = ((shape.rot_deg * 60000.0).round() as i64).rem_euclid(21_600_000);
    let (relative_height, behind) = if fragment.hidden { (0, 1) } else { (id, 0) };
    let rtl = fragment.direction == Direction::Rtl && !fragment.force_ltr;
    let family = match face {
        Some(f) => f.family.clone(),
        None => fragment.fallback_family.clone(),
    };
    // A vertical box turns its text through `wps:bodyPr@vert`. Arbitrary angles
    // keep their ink in the picture and use the searchable underlay instead.
    let vert = match shape.vertical {
        Some(direction) => format!(" vert=\"{}\"", direction.attr()),
        None => " vert=\"horz\"".to_string(),
    };
    out.push_str(&format!(
        "<w:r><w:drawing><wp:anchor distT=\"0\" distB=\"0\" distL=\"0\" distR=\"0\" simplePos=\"0\" \
relativeHeight=\"{relative_height}\" behindDoc=\"{behind}\" locked=\"0\" layoutInCell=\"0\" allowOverlap=\"1\">\
<wp:simplePos x=\"0\" y=\"0\"/>\
<wp:positionH relativeFrom=\"page\"><wp:posOffset>{}</wp:posOffset></wp:positionH>\
<wp:positionV relativeFrom=\"page\"><wp:posOffset>{}</wp:posOffset></wp:positionV>\
<wp:extent cx=\"{}\" cy=\"{}\"/><wp:effectExtent l=\"0\" t=\"0\" r=\"0\" b=\"0\"/><wp:wrapNone/>\
<wp:docPr id=\"{id}\" name=\"tx{id}\"/><wp:cNvGraphicFramePr/>\
<a:graphic><a:graphicData uri=\"http://schemas.microsoft.com/office/word/2010/wordprocessingShape\">\
<wps:wsp><wps:cNvSpPr txBox=\"1\"/><wps:spPr><a:xfrm rot=\"{rot}\"><a:off x=\"0\" y=\"0\"/>\
<a:ext cx=\"{}\" cy=\"{}\"/></a:xfrm><a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom>\
<a:noFill/><a:ln><a:noFill/></a:ln></wps:spPr><wps:txbx><w:txbxContent>",
        emu(shape.x),
        emu(shape.y),
        emu(shape.w),
        emu(shape.h),
        emu(shape.w),
        emu(shape.h),
    ));

    // Paragraph: bidi first (schema order), then spacing, then justification.
    out.push_str("<w:p><w:pPr>");
    if rtl {
        out.push_str("<w:bidi/>");
    }
    out.push_str("<w:spacing w:before=\"0\" w:after=\"0\"/>");
    // LibreOffice reads `w:jc` logically inside a bidi paragraph: `right` puts an
    // RTL line's visual left edge on the box's left edge (measured).
    out.push_str(if rtl {
        "<w:jc w:val=\"right\"/>"
    } else {
        "<w:jc w:val=\"left\"/>"
    });
    out.push_str("</w:pPr>");

    out.push_str("<w:r><w:rPr>");
    let mut family_attr = String::new();
    esc_attr(&family, &mut family_attr);
    out.push_str(&format!(
        "<w:rFonts w:ascii=\"{family_attr}\" w:hAnsi=\"{family_attr}\" w:cs=\"{family_attr}\"/>"
    ));
    out.push_str(&format!(
        "<w:sz w:val=\"{}\"/><w:szCs w:val=\"{}\"/>",
        (shape.size_pt * 2.0) as i64,
        (shape.size_pt * 2.0) as i64
    ));
    out.push_str(&format!(
        "<w:color w:val=\"{}\"/>",
        hex_color(fragment.color)
    ));
    if shape.char_scale != 100 {
        out.push_str(&format!("<w:w w:val=\"{}\"/>", shape.char_scale));
    }
    if shape.spacing_pt.abs() > 0.02 {
        out.push_str(&format!(
            "<w:spacing w:val=\"{}\"/>",
            twips(shape.spacing_pt)
        ));
    }
    if face.is_none() {
        if fragment.bold {
            out.push_str("<w:b/>");
        }
        if fragment.italic {
            out.push_str("<w:i/>");
        }
    }
    if rtl {
        out.push_str("<w:rtl/>");
    }
    out.push_str("</w:rPr><w:t xml:space=\"preserve\">");
    if fragment.force_ltr {
        // Left-to-right override: lay the drawn order out exactly as written, so
        // no consumer bidi pass re-orders or mirrors it.
        out.push('\u{202D}');
        esc_text(&fragment.text, out);
        out.push('\u{202C}');
    } else {
        esc_text(&fragment.text, out);
    }
    out.push_str("</w:t></w:r></w:p></w:txbxContent></wps:txbx>");
    out.push_str(&format!(
        "<wps:bodyPr spcFirstLastPara=\"0\" vertOverflow=\"overflow\" horzOverflow=\"overflow\"{vert} \
wrap=\"none\" lIns=\"0\" tIns=\"0\" rIns=\"0\" bIns=\"0\" numCol=\"1\" spcCol=\"0\" rtlCol=\"0\" \
fromWordArt=\"0\" anchor=\"b\" anchorCtr=\"0\" forceAA=\"0\" compatLnSpc=\"1\">\
<a:prstTxWarp prst=\"textNoShape\"><a:avLst/></a:prstTxWarp><a:noAutofit/></wps:bodyPr>\
</wps:wsp></a:graphicData></a:graphic></wp:anchor></w:drawing></w:r>"
    ));
}

fn write_picture(out: &mut String, id: usize, frame: &Frame, rel: &str) {
    out.push_str(&format!(
        "<w:r><w:drawing><wp:anchor distT=\"0\" distB=\"0\" distL=\"0\" distR=\"0\" simplePos=\"0\" \
relativeHeight=\"1\" behindDoc=\"1\" locked=\"0\" layoutInCell=\"0\" allowOverlap=\"1\">\
<wp:simplePos x=\"0\" y=\"0\"/>\
<wp:positionH relativeFrom=\"page\"><wp:posOffset>0</wp:posOffset></wp:positionH>\
<wp:positionV relativeFrom=\"page\"><wp:posOffset>0</wp:posOffset></wp:positionV>\
<wp:extent cx=\"{w}\" cy=\"{h}\"/><wp:effectExtent l=\"0\" t=\"0\" r=\"0\" b=\"0\"/><wp:wrapNone/>\
<wp:docPr id=\"{id}\" name=\"page{id}\"/>\
<wp:cNvGraphicFramePr><a:graphicFrameLocks noChangeAspect=\"1\"/></wp:cNvGraphicFramePr>\
<a:graphic><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/picture\">\
<pic:pic><pic:nvPicPr><pic:cNvPr id=\"{id}\" name=\"page{id}\"/><pic:cNvPicPr/></pic:nvPicPr>\
<pic:blipFill><a:blip r:embed=\"{rel}\"/><a:stretch><a:fillRect/></a:stretch></pic:blipFill>\
<pic:spPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"{w}\" cy=\"{h}\"/></a:xfrm>\
<a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></pic:spPr></pic:pic>\
</a:graphicData></a:graphic></wp:anchor></w:drawing></w:r>",
        w = emu(frame.width),
        h = emu(frame.height),
    ));
}

fn section_properties(frame: &Frame) -> String {
    format!(
        "<w:sectPr><w:type w:val=\"nextPage\"/><w:pgSz w:w=\"{}\" w:h=\"{}\"/>\
<w:pgMar w:top=\"0\" w:right=\"0\" w:bottom=\"0\" w:left=\"0\" w:header=\"0\" w:footer=\"0\" w:gutter=\"0\"/>\
<w:cols w:space=\"0\"/><w:docGrid w:linePitch=\"360\"/></w:sectPr>",
        twips(frame.width),
        twips(frame.height)
    )
}

/// Build the fixed-layout DOCX package.
pub fn docx_from_document(doc: &Document, options: &FixedLayoutOptions) -> Vec<u8> {
    let pages = collect_pages(doc, options, RotatedText::Searchable);
    let (faces, face_of) = build_faces(doc, &pages);

    let mut body = String::new();
    let mut id = 100usize;
    for (index, page) in pages.iter().enumerate() {
        body.push_str("<w:p><w:pPr><w:spacing w:before=\"0\" w:after=\"0\" w:line=\"20\" w:lineRule=\"exact\"/>");
        body.push_str("<w:rPr><w:sz w:val=\"2\"/><w:szCs w:val=\"2\"/></w:rPr>");
        if index + 1 < pages.len() {
            body.push_str(&section_properties(&page.frame));
        }
        body.push_str("</w:pPr>");
        // Writer uses document order for two objects behind the text. Emit every
        // invisible run and searchable underlay before the opaque picture, so it
        // stays invisible after a DOCX → PDF round-trip.
        for fragment in page.fragments.iter().filter(|fragment| fragment.hidden) {
            let face = face_of
                .get(&fragment.font_key)
                .and_then(|i| *i)
                .and_then(|i| faces.get(i));
            let shape = shape_for(fragment, &page.frame, face);
            id += 1;
            write_text_box(&mut body, id, fragment, &shape, face);
        }
        if !page.background.is_empty() {
            write_picture(
                &mut body,
                index + 1,
                &page.frame,
                &format!("rIdImg{}", index + 1),
            );
        }
        for fragment in page.fragments.iter().filter(|fragment| !fragment.hidden) {
            let face = face_of
                .get(&fragment.font_key)
                .and_then(|i| *i)
                .and_then(|i| faces.get(i));
            let shape = shape_for(fragment, &page.frame, face);
            id += 1;
            write_text_box(&mut body, id, fragment, &shape, face);
        }
        body.push_str("</w:p>");
    }
    if let Some(last) = pages.last() {
        body.push_str(&section_properties(&last.frame));
    }

    let mut zip = ZipWriter::new();
    let has_fonts = !faces.is_empty();
    let mut content_types = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
<Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
<Default Extension=\"xml\" ContentType=\"application/xml\"/>\
<Default Extension=\"png\" ContentType=\"image/png\"/>",
    );
    if has_fonts {
        content_types.push_str(
            "<Default Extension=\"odttf\" \
ContentType=\"application/vnd.openxmlformats-officedocument.obfuscatedFont\"/>",
        );
    }
    content_types.push_str(
        "<Override PartName=\"/word/document.xml\" \
ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml\"/>\
<Override PartName=\"/word/styles.xml\" \
ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml\"/>\
<Override PartName=\"/word/settings.xml\" \
ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.settings+xml\"/>",
    );
    if has_fonts {
        content_types.push_str(
            "<Override PartName=\"/word/fontTable.xml\" \
ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.fontTable+xml\"/>",
        );
    }
    content_types.push_str("</Types>");
    zip.add_deflated("[Content_Types].xml", content_types.as_bytes());

    zip.add_deflated(
        "_rels/.rels",
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rId1\" \
Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" \
Target=\"word/document.xml\"/></Relationships>"
            .as_bytes(),
    );

    let mut rels = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rIdStyles\" \
Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles\" Target=\"styles.xml\"/>\
<Relationship Id=\"rIdSettings\" \
Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/settings\" Target=\"settings.xml\"/>",
    );
    if has_fonts {
        rels.push_str(
            "<Relationship Id=\"rIdFontTable\" \
Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/fontTable\" Target=\"fontTable.xml\"/>",
        );
    }
    for index in 0..pages.len() {
        rels.push_str(&format!(
            "<Relationship Id=\"rIdImg{}\" \
Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/image\" \
Target=\"media/image{}.png\"/>",
            index + 1,
            index + 1
        ));
    }
    rels.push_str("</Relationships>");
    zip.add_deflated("word/_rels/document.xml.rels", rels.as_bytes());

    zip.add_deflated(
        "word/document.xml",
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\" \
xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" \
xmlns:wp=\"http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing\" \
xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
xmlns:pic=\"http://schemas.openxmlformats.org/drawingml/2006/picture\" \
xmlns:wps=\"http://schemas.microsoft.com/office/word/2010/wordprocessingShape\" \
xmlns:mc=\"http://schemas.openxmlformats.org/markup-compatibility/2006\" mc:Ignorable=\"wps\">\
<w:body>{body}</w:body></w:document>"
        )
        .as_bytes(),
    );

    zip.add_deflated(
        "word/styles.xml",
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<w:styles xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">\
<w:docDefaults><w:rPrDefault><w:rPr><w:sz w:val=\"20\"/><w:szCs w:val=\"20\"/>\
<w:lang w:val=\"en-US\"/></w:rPr></w:rPrDefault>\
<w:pPrDefault><w:pPr><w:spacing w:after=\"0\" w:line=\"240\" w:lineRule=\"auto\"/></w:pPr></w:pPrDefault>\
</w:docDefaults><w:style w:type=\"paragraph\" w:default=\"1\" w:styleId=\"Normal\">\
<w:name w:val=\"Normal\"/></w:style></w:styles>"
            .as_bytes(),
    );

    zip.add_deflated(
        "word/settings.xml",
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<w:settings xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">\
<w:embedTrueTypeFonts/><w:compat><w:compatSetting w:name=\"compatibilityMode\" \
w:uri=\"http://schemas.microsoft.com/office/word\" w:val=\"15\"/></w:compat></w:settings>"
            .as_bytes(),
    );

    if has_fonts {
        let mut table = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<w:fonts xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\" \
xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">",
        );
        let mut font_rels = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">",
        );
        for (i, face) in faces.iter().enumerate() {
            let mut name = String::new();
            esc_attr(&face.family, &mut name);
            table.push_str(&format!(
                "<w:font w:name=\"{name}\"><w:embedRegular r:id=\"rIdFont{}\" w:fontKey=\"{}\"/></w:font>",
                i + 1,
                face.guid
            ));
            font_rels.push_str(&format!(
                "<Relationship Id=\"rIdFont{}\" \
Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/font\" Target=\"{}\"/>",
                i + 1,
                face.part
            ));
            zip.add_deflated(&format!("word/{}", face.part), &face.bytes);
        }
        table.push_str("</w:fonts>");
        font_rels.push_str("</Relationships>");
        zip.add_deflated("word/fontTable.xml", table.as_bytes());
        zip.add_deflated("word/_rels/fontTable.xml.rels", font_rels.as_bytes());
    }

    for (index, page) in pages.iter().enumerate() {
        if !page.background.is_empty() {
            zip.add_deflated(
                &format!("word/media/image{}.png", index + 1),
                &page.background,
            );
        }
    }
    zip.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds(x: f64, y: f64, width: f64, height: f64) -> Bounds {
        Bounds {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn upright_baseline_sits_at_one_sixth_of_the_box() {
        let q = quad_of(&bounds(50.0, 715.2, 370.776, 28.8), 24.0, 0.0);
        assert!((q.origin.0 - 50.0).abs() < 1e-9);
        assert!(
            (q.origin.1 - 720.0).abs() < 1e-9,
            "baseline at y + height/6"
        );
        assert!((q.advance - 370.776).abs() < 1e-9);
    }

    fn fragment(bounds: Bounds, size: f64, rotation_deg: f64) -> Fragment {
        Fragment {
            text: "T".to_string(),
            bounds,
            size,
            font_key: (String::new(), String::new()),
            fallback_family: String::new(),
            bold: false,
            italic: false,
            color: [0.0, 0.0, 0.0],
            rotation_deg,
            scale_x: 1.0,
            scale_y: 1.0,
            skew_x: 0.0,
            direction: Direction::Ltr,
            force_ltr: false,
            hidden: false,
        }
    }

    #[test]
    fn only_the_two_quarter_turns_are_vertical_boxes() {
        assert!(is_quarter_turn(90.0) && is_quarter_turn(-90.0) && is_quarter_turn(270.0));
        assert!(!is_quarter_turn(0.0) && !is_quarter_turn(180.0) && !is_quarter_turn(45.0));
        assert!(
            !is_quarter_turn(89.5),
            "the rendered turn is exact, so the angle must be too"
        );
    }

    #[test]
    fn a_page_rotation_shows_up_as_a_quarter_turn() {
        let frame = Frame::new([0.0, 0.0, 200.0, 400.0], 90);
        let upright = fragment(bounds(50.0, 100.0, 80.0, 14.4), 12.0, 0.0);
        let angle = displayed_angle_deg(&upright, &frame);
        assert!(
            is_quarter_turn(angle),
            "a /Rotate 90 page turns upright text a quarter turn: {angle}"
        );
        // …and such a fragment is emitted as a vertical text box, not painted.
        assert!(!needs_picture(&upright, &frame, RotatedText::Any));
    }

    #[test]
    fn a_box_crossing_the_left_page_edge_stays_painted() {
        let frame = Frame::new([0.0, 0.0, 612.0, 792.0], 0);
        // A run drawn up and to the left, its pen origin 30 pt from the left edge.
        let tilted = fragment(bounds(0.0, 0.0, 60.0, 60.0), 12.0, 135.0);
        assert!(
            rotated_box_left(&tilted, &frame) < 0.0,
            "the box crosses the left edge"
        );
        assert!(needs_picture(
            &tilted,
            &frame,
            RotatedText::AnyExceptLeftEdge
        ));
        assert!(!needs_picture(&tilted, &frame, RotatedText::Any));
        // The same run in the middle of the page is emitted.
        let centred = fragment(bounds(300.0, 300.0, 60.0, 60.0), 12.0, 135.0);
        assert!(rotated_box_left(&centred, &frame) > 0.0);
        assert!(!needs_picture(
            &centred,
            &frame,
            RotatedText::AnyExceptLeftEdge
        ));
    }

    #[test]
    fn rotated_quad_is_reconstructed_from_the_hull() {
        // A 24 pt run rotated by −45°: the engine reports the hull of the frame.
        let size = 12.074;
        let theta = (-45f64).to_radians();
        let (sin, cos) = theta.sin_cos();
        let advance = 85.3;
        let frame_h = 1.2 * size;
        let origin = (100.0, 200.0);
        // The engine's frame spans [baseline − 0.2·size, baseline + size] along
        // the glyph axis, so the corners sit `desc` below the pen origin.
        let desc = 0.2 * size;
        let corner = |along: f64, up: f64| {
            (
                origin.0 + cos * along - sin * up,
                origin.1 + sin * along + cos * up,
            )
        };
        let corners = [
            corner(0.0, -desc),
            corner(advance, -desc),
            corner(advance, frame_h - desc),
            corner(0.0, frame_h - desc),
        ];
        let xs = corners.iter().map(|c| c.0);
        let ys = corners.iter().map(|c| c.1);
        let x0 = xs.clone().fold(f64::MAX, f64::min);
        let x1 = xs.fold(f64::MIN, f64::max);
        let y0 = ys.clone().fold(f64::MAX, f64::min);
        let y1 = ys.fold(f64::MIN, f64::max);
        let hull = bounds(x0, y0, x1 - x0, y1 - y0);

        let q = quad_of(&hull, size, -45.0);
        assert!(
            (q.advance - advance).abs() < 0.05,
            "advance {} vs {advance}",
            q.advance
        );
        assert!(
            (q.origin.0 - origin.0).abs() < 0.05,
            "origin x {}",
            q.origin.0
        );
        assert!(
            (q.origin.1 - origin.1).abs() < 0.05,
            "origin y {}",
            q.origin.1
        );
    }

    #[test]
    fn displayed_frame_maps_a_rotated_page() {
        let frame = Frame::new([0.0, 0.0, 200.0, 400.0], 90);
        assert_eq!((frame.width, frame.height), (400.0, 200.0));
        // The page's top-left corner lands on the displayed top-right corner.
        let (x, y) = frame.point(0.0, 400.0);
        assert!((x - 400.0).abs() < 1e-9 && y.abs() < 1e-9, "got ({x}, {y})");
        // An upright baseline direction becomes a downward one.
        let (dx, dy) = frame.direction(1.0, 0.0);
        assert!(dx.abs() < 1e-9 && (dy - 1.0).abs() < 1e-9);
    }

    #[test]
    fn rotating_the_framebuffer_is_a_clockwise_quarter_turn() {
        // 2×1 image: [red, green] → rotated 90° clockwise becomes 1×2 [red, green] top-down.
        let pixels = vec![
            255, 0, 0, 255, //
            0, 255, 0, 255,
        ];
        let (w, h, out) = rotate_rgba(&pixels, 2, 1, 90);
        assert_eq!((w, h), (1, 2));
        assert_eq!(
            &out[0..4],
            &[255, 0, 0, 255],
            "top row keeps the left pixel"
        );
        assert_eq!(&out[4..8], &[0, 255, 0, 255]);
    }

    #[test]
    fn family_name_drops_the_subset_prefix() {
        let mut table = Vec::new();
        table.extend_from_slice(&0u16.to_be_bytes());
        table.extend_from_slice(&1u16.to_be_bytes());
        table.extend_from_slice(&18u16.to_be_bytes());
        table.extend_from_slice(&3u16.to_be_bytes());
        table.extend_from_slice(&1u16.to_be_bytes());
        table.extend_from_slice(&0x0409u16.to_be_bytes());
        table.extend_from_slice(&6u16.to_be_bytes());
        let value: Vec<u16> = "ABCDEF+TimesNewRomanPSMT".encode_utf16().collect();
        table.extend_from_slice(&((value.len() * 2) as u16).to_be_bytes());
        table.extend_from_slice(&0u16.to_be_bytes());
        for unit in &value {
            table.extend_from_slice(&unit.to_be_bytes());
        }
        assert_eq!(
            family_from_name_table(&table).as_deref(),
            Some("TimesNewRomanPSMT")
        );
    }

    #[test]
    fn a_rebuilt_name_table_round_trips_through_the_reader() {
        let table = build_name_table("Times New Roman");
        assert_eq!(
            family_from_name_table(&table).as_deref(),
            Some("Times New Roman")
        );
    }

    #[test]
    fn shape_bottom_sits_one_descent_below_the_baseline() {
        let fragment = Fragment {
            text: "Hello".to_string(),
            bounds: bounds(50.0, 715.2, 100.0, 28.8),
            size: 24.0,
            font_key: (String::new(), String::new()),
            fallback_family: "Helvetica".to_string(),
            bold: false,
            italic: false,
            color: [0.0, 0.0, 0.0],
            rotation_deg: 0.0,
            scale_x: 1.0,
            scale_y: 1.0,
            skew_x: 0.0,
            direction: Direction::Ltr,
            force_ltr: false,
            hidden: false,
        };
        let frame = Frame::new([0.0, 0.0, 612.0, 792.0], 0);
        let shape = shape_for(&fragment, &frame, None);
        let baseline = 792.0 - 720.0; // y + height/6 = 720 in page space
        let bottom = shape.y + shape.h;
        assert!(
            (bottom - (baseline + 0.212 * shape.size_pt)).abs() < 1e-6,
            "bottom {bottom}"
        );
        assert!((shape.x - 50.0).abs() < 1e-6);
        assert!((shape.w - 100.0).abs() < 1e-6);
    }
}
