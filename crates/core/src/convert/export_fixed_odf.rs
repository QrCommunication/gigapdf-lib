//! **Fixed-layout OpenDocument export** — the ODF counterpart of
//! [`super::export_fixed`]'s DOCX writer: one page per source page at the source
//! page size, the page rendered without its text as the background picture, and
//! one positioned, editable text box (`draw:frame` + `draw:text-box`) per text
//! fragment at the fragment's exact box.
//!
//! It consumes exactly the same geometric layer as the DOCX writer —
//! [`collect_pages`] (displayed frame, fragments, painted-in-picture quads) and
//! [`build_face_programs`] (the embedded font programs) — so both exports place
//! the same boxes and paint the same fragments into the picture.
//!
//! # What was measured, not assumed
//!
//! Everything below was measured on LibreOffice 26.8 by rendering probe
//! packages and reading back the ink / word boxes (see the crate's ODF probes);
//! the laws are what the exporter implements.
//!
//! * **Baseline** — inside a `draw:text-box`, the first line's baseline sits at
//!   `frame_top + line_height − descent · font_size`, where `descent` is the
//!   *rendered* font's descent and `line_height` is the exact
//!   `fo:line-height` length (verified by ink measurement at 8/10.5/12/24/36 pt
//!   and with two different line heights; a default `100 %` line height follows
//!   the same law with the font's own line height). The exporter therefore
//!   positions the frame's top from the source baseline and never relies on the
//!   box's height.
//! * **Rotation** — `draw:transform="rotate (θ)"` turns the frame **and its
//!   text** by θ radians, counter-clockwise in the page's y-down space, **about
//!   the page origin**: every point `p` of the frame's box (so `svg:x`/`svg:y`
//!   included) lands on `(cos θ·p.x + sin θ·p.y, −sin θ·p.x + cos θ·p.y)`
//!   (measured over a 16-angle sweep, 0/30/45/60/89/90/91/120/135/150/180/200/
//!   240/270/300/330°, to ≤ 0.03 pt). A rotated frame therefore carries the
//!   *pre-image* of its corner in `svg:x`/`svg:y`, and the exporter computes it
//!   by rotating the corner the frame must land on backwards. `translate (…)`
//!   and `matrix (…)` in the same attribute are **ignored** by LibreOffice.
//! * **Rotation at the left page edge (Writer only)** — a rotated frame whose
//!   box would cross `x < 0` is re-anchored by Writer by exactly the overshoot
//!   (measured twice: −112.13 pt and −94.98 pt overshoots became +112.13 and
//!   +94.98 pt shifts). Impress does not. Such a fragment stays painted into
//!   the picture instead, which keeps the page 1:1.
//! * **Insets** — a Writer text frame has none, but Impress applies its
//!   defaults (0.25 cm left/right, 0.125 cm top/bottom). `fo:padding="0pt"`
//!   alone does **not** zero them; only the four `fo:padding-*` attributes do,
//!   so every graphic style sets all four.
//! * **Wrapping** — ODF has no equivalent of DrawingML's `wrap="none"`:
//!   `fo:wrap-option="no-wrap"` and `style:wrap="none"` are both ignored, and
//!   `draw:auto-grow-width="true"` grows the frame **around its centre**,
//!   moving the left edge. The frame is therefore sized to the fragment's
//!   advance **plus a guard**, which is what keeps the paragraph on one line.
//! * **Page size** — Impress silently ignores the master page's page layout
//!   when `styles.xml` carries no `<office:styles>` element (every slide then
//!   renders at the 28 × 15.75 cm default). Every package emits one.
//! * **Per-page sizes** — a document whose pages differ in size gets one master
//!   page per distinct size, but LibreOffice renders the whole document at the
//!   first layout's size.
//! * **Fonts** — ODF embeds **plain** sfnt programs (`Fonts/fontN.ttf`), not
//!   the obfuscated `.odttf` Word wants, and LibreOffice really does lay the
//!   text out with the embedded program — for Western text. Measured on a
//!   Hebrew document: LibreOffice 26.8 **ignores** the embedded program for
//!   complex scripts (Hebrew/Arabic) and falls back to a system font, even when
//!   the embedded face covers every glyph, so a right-to-left fragment is laid
//!   out with metrics the exporter cannot know. The frames of those fragments
//!   therefore carry a wide wrap guard (see [`place`]); the DOCX writer has the
//!   same blind spot.
//! * **Spaces** — LibreOffice drops a paragraph's leading spaces and collapses
//!   any run of two or more spaces to one, which shifts the whole line left
//!   (measured: a line starting with a space lands 3.6 pt short). ODF has a
//!   dedicated element for a space that must survive — `<text:s>`, with
//!   `text:c` carrying the count — so every space run is emitted through it.
//! * **Right-to-left** — a fragment written in drawn order inside a
//!   left-to-right override (`U+202D … U+202C`) renders exactly like the source
//!   drew it (measured: identical glyph boxes to the logical-order rendering of
//!   the same line), so no consumer bidi pass can re-order or mirror it.
//! * **Mixed directions inside a frame** — that override only survives inside a
//!   `draw:text-box` while the text is RTL characters and spaces: the first
//!   character that is neither (a punctuation mark, a digit, a Latin letter)
//!   makes LibreOffice lay out the rest of the paragraph right-to-left, and the
//!   text layer of the exported PDF comes out mirrored — measured on a Hebrew
//!   form, where the DOCX writer (whose text boxes take another layout path)
//!   reaches 100 % of the words matched and this one 27 %. A paragraph *outside*
//!   a frame does not have that defect, but nothing in ODF positions one
//!   absolutely. The exporter therefore emits **one frame per directional
//!   chunk** — RTL-and-space runs, and everything else — each of which
//!   LibreOffice lays out as written, at the advance the embedded program
//!   measures for it.

use std::collections::BTreeMap;

use super::export_fixed::{
    build_face_programs, collect_pages, quad_of, FaceProgram, FixedLayoutOptions, Fragment, Frame,
    Page, RotatedText,
};
use crate::convert::zip::ZipWriter;
use crate::document::Document;
use crate::text::Direction;

/// The namespace declarations every ODF part carries.
const NS: &str = concat!(
    "xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" ",
    "xmlns:style=\"urn:oasis:names:tc:opendocument:xmlns:style:1.0\" ",
    "xmlns:text=\"urn:oasis:names:tc:opendocument:xmlns:text:1.0\" ",
    "xmlns:table=\"urn:oasis:names:tc:opendocument:xmlns:table:1.0\" ",
    "xmlns:draw=\"urn:oasis:names:tc:opendocument:xmlns:drawing:1.0\" ",
    "xmlns:fo=\"urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0\" ",
    "xmlns:svg=\"urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0\" ",
    "xmlns:presentation=\"urn:oasis:names:tc:opendocument:xmlns:presentation:1.0\" ",
    "xmlns:xlink=\"http://www.w3.org/1999/xlink\" ",
    "xmlns:dc=\"http://purl.org/dc/elements/1.1/\""
);

/// Which ODF container to build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// OpenDocument Text — one page-anchored paragraph per source page.
    Odt,
    /// OpenDocument Presentation — one `draw:page` per source page.
    Odp,
}

impl Kind {
    fn mimetype(self) -> &'static str {
        match self {
            Kind::Odt => "application/vnd.oasis.opendocument.text",
            Kind::Odp => "application/vnd.oasis.opendocument.presentation",
        }
    }
    fn body_element(self) -> &'static str {
        match self {
            Kind::Odt => "office:text",
            Kind::Odp => "office:presentation",
        }
    }
}

/// Build the fixed-layout ODT package.
pub fn odt_from_document(doc: &Document, options: &FixedLayoutOptions) -> Vec<u8> {
    build(doc, options, Kind::Odt)
}

/// Build the fixed-layout ODP package.
pub fn odp_from_document(doc: &Document, options: &FixedLayoutOptions) -> Vec<u8> {
    build(doc, options, Kind::Odp)
}

// ── numbers, colours, escaping ──────────────────────────────────────────────

/// A length in points as ODF writes it: at most three decimals, no trailing
/// zeros. LibreOffice rounds to 1/100 mm anyway (0.028 pt).
fn num(v: f64) -> String {
    let s = format!("{:.3}", v);
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() || s == "-" {
        "0".to_string()
    } else {
        s.to_string()
    }
}

fn hex_color(color: [f64; 3]) -> String {
    let channel = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!(
        "#{:02X}{:02X}{:02X}",
        channel(color[0]),
        channel(color[1]),
        channel(color[2])
    )
}

/// Write one fragment's text into its paragraph.
///
/// A literal space does not survive a paragraph's start in LibreOffice, and a
/// run of two or more collapses to one (measured) — so every space run goes
/// through `<text:s>`, the ODF element for a space that must be kept.
fn push_fragment_text(out: &mut String, text: &str, force_ltr: bool) {
    if force_ltr {
        // Left-to-right override: lay the drawn order out exactly as written, so
        // no consumer bidi pass re-orders or mirrors it.
        out.push('\u{202D}');
    }
    let mut spaces = 0usize;
    for c in text.chars() {
        match c {
            ' ' | '\u{09}' | '\u{0A}' | '\u{0D}' => spaces += 1,
            '&' => {
                flush_spaces(out, &mut spaces);
                out.push_str("&amp;");
            }
            '<' => {
                flush_spaces(out, &mut spaces);
                out.push_str("&lt;");
            }
            '>' => {
                flush_spaces(out, &mut spaces);
                out.push_str("&gt;");
            }
            // XML 1.0 forbids most control characters outright.
            c if (c as u32) < 0x20 || (0x7F..0x9F).contains(&(c as u32)) => {}
            c => {
                flush_spaces(out, &mut spaces);
                out.push(c);
            }
        }
    }
    flush_spaces(out, &mut spaces);
    if force_ltr {
        out.push('\u{202C}');
    }
}

fn flush_spaces(out: &mut String, spaces: &mut usize) {
    match *spaces {
        0 => {}
        1 => out.push_str("<text:s/>"),
        n => out.push_str(&format!("<text:s text:c=\"{n}\"/>")),
    }
    *spaces = 0;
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

// ── geometry ────────────────────────────────────────────────────────────────

/// One text frame of a fragment, in the displayed page frame (points, origin
/// top-left, y down). A fragment that mixes directions yields several.
#[derive(Debug, Clone)]
struct Placed {
    /// The text this frame carries — the fragment, or one of its chunks.
    text: String,
    /// Write it inside a left-to-right override (drawn order).
    force_ltr: bool,
    /// Lay the paragraph out right-to-left (logical order, no override).
    right_to_left: bool,
    /// Frame left edge — the fragment's pen origin, **in the frame's own
    /// (un-rotated) coordinate system**: the frame's top-left corner once the
    /// rotation is applied.
    x: f64,
    /// Frame top edge, placed so the first line's baseline lands on the source
    /// baseline: `top = baseline − (line_height − descent · size)`.
    y: f64,
    w: f64,
    h: f64,
    /// The frame's rotation in the displayed frame: clockwise degrees, `0` for
    /// upright text. LibreOffice turns the frame *and* its text by
    /// `draw:transform="rotate (…)"`.
    rotation_deg: f64,
    /// Font size in points (the engine's effective size, never rounded: ODF
    /// carries a real length, unlike `w:sz`'s half-points).
    size: f64,
    /// The exact `fo:line-height` of the frame's paragraph.
    line_height: f64,
    /// Horizontal glyph scale (`style:text-scale`), 100 when the run is drawn at
    /// its natural width.
    text_scale: u32,
}

// ── the font's own advance ──────────────────────────────────────────────────

fn be16(d: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([d[o], d[o + 1]])
}

fn be32(d: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}

/// The glyph a Unicode code point maps to, read from the program's `cmap`
/// (format 4 and format 12 subtables).
fn glyph_for(cmap: &[u8], cp: u32) -> Option<u16> {
    let count = be16(cmap, 2) as usize;
    for i in 0..count {
        let rec = 4 + i * 8;
        if rec + 8 > cmap.len() {
            break;
        }
        let off = be32(cmap, rec + 4) as usize;
        if off + 2 > cmap.len() {
            continue;
        }
        let sub = &cmap[off..];
        match be16(sub, 0) {
            4 => {
                if sub.len() < 16 {
                    continue;
                }
                let seg_x2 = be16(sub, 6) as usize;
                let seg = seg_x2 / 2;
                // endCode[], a 2-byte reservedPad, then startCode[], idDelta[]
                // and idRangeOffset[] — the pad is what a naive reader misses.
                let ends_at = 14;
                let starts_at = ends_at + seg_x2 + 2;
                let deltas_at = starts_at + seg_x2;
                let ranges_at = deltas_at + seg_x2;
                if ranges_at + seg_x2 > sub.len() {
                    continue;
                }
                for k in 0..seg {
                    let end = be16(sub, ends_at + k * 2) as u32;
                    if cp > end {
                        continue;
                    }
                    let start = be16(sub, starts_at + k * 2) as u32;
                    if cp < start {
                        break;
                    }
                    let delta = be16(sub, deltas_at + k * 2);
                    let range = be16(sub, ranges_at + k * 2) as usize;
                    if range == 0 {
                        return Some((cp as u16).wrapping_add(delta));
                    }
                    let at = ranges_at + k * 2 + range + (cp - start) as usize * 2;
                    if at + 2 > sub.len() {
                        return None;
                    }
                    let raw = be16(sub, at);
                    return Some(if raw == 0 { 0 } else { raw.wrapping_add(delta) });
                }
            }
            12 => {
                if sub.len() < 16 {
                    continue;
                }
                let groups = be32(sub, 12) as usize;
                for g in 0..groups {
                    let at = 16 + g * 12;
                    if at + 12 > sub.len() {
                        break;
                    }
                    let start = be32(sub, at);
                    let end = be32(sub, at + 4);
                    if cp >= start && cp <= end {
                        return Some((be32(sub, at + 8) + (cp - start)) as u16);
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// The advance of `text` in **em units** of `program`, read from its `cmap`
/// and `hmtx` tables. `None` when the program carries no usable Unicode cmap or
/// one of the characters has no glyph — the caller then keeps the matrix ratio.
/// A character that maps to glyph 0 (`.notdef`) counts as missing: its advance
/// says nothing about the text the consumer will really draw.
fn natural_width_em(program: &[u8], text: &str) -> Option<f64> {
    if program.len() < 12 {
        return None;
    }
    let count = be16(program, 4) as usize;
    let mut head = None;
    let mut hhea = None;
    let mut hmtx = None;
    let mut cmap = None;
    for i in 0..count {
        let rec = 12 + i * 16;
        if rec + 16 > program.len() {
            return None;
        }
        let off = be32(program, rec + 8) as usize;
        let len = be32(program, rec + 12) as usize;
        if off + len > program.len() {
            return None;
        }
        let table = &program[off..off + len];
        match &program[rec..rec + 4] {
            b"head" => head = Some(table),
            b"hhea" => hhea = Some(table),
            b"hmtx" => hmtx = Some(table),
            b"cmap" => cmap = Some(table),
            _ => {}
        }
    }
    let head = head.filter(|t| t.len() >= 20)?;
    let hhea = hhea.filter(|t| t.len() >= 36)?;
    let hmtx = hmtx?;
    let cmap = cmap?;
    let upem = be16(head, 18) as f64;
    if upem <= 0.0 {
        return None;
    }
    let num_h_metrics = (be16(hhea, 34) as usize).max(1);
    let mut total = 0.0;
    for ch in text.chars() {
        let glyph = glyph_for(cmap, ch as u32)? as usize;
        if glyph == 0 {
            return None;
        }
        let index = glyph.min(num_h_metrics - 1) * 4;
        if index + 2 > hmtx.len() {
            return None;
        }
        total += be16(hmtx, index) as f64;
    }
    Some(total / upem)
}

/// Whether a character is laid out as a complex script (Hebrew, Arabic, …).
fn is_complex_script_char(c: char) -> bool {
    matches!(
        c as u32,
        0x0590..=0x05FF
            | 0x0600..=0x06FF
            | 0x0700..=0x074F
            | 0x0750..=0x077F
            | 0x0780..=0x07BF
            | 0x07C0..=0x07FF
            | 0x0800..=0x083F
            | 0x0840..=0x085F
            | 0x08A0..=0x08FF
            | 0xFB1D..=0xFDFF
            | 0xFE70..=0xFEFF
            | 0x10800..=0x10FFF
            | 0x1E800..=0x1EFFF
    )
}

/// Whether a fragment's text is laid out as a complex script — the scripts
/// LibreOffice refuses to draw with an embedded font.
fn is_complex_script(text: &str) -> bool {
    text.chars().any(is_complex_script_char)
}

/// Split a fragment's text into the chunks LibreOffice lays out as written.
///
/// A chunk is a maximal run of RTL characters and spaces, or of everything
/// else. Spaces stay with the RTL side because they do not break the override;
/// any other character does (see the module docs), so it opens a new chunk.
fn directional_chunks(text: &str) -> Vec<(String, bool)> {
    let mut chunks: Vec<(String, bool)> = Vec::new();
    for c in text.chars() {
        let rtl = is_complex_script_char(c) || c.is_whitespace();
        match chunks.last_mut() {
            Some((buf, kind)) if *kind == rtl => buf.push(c),
            _ => chunks.push((c.to_string(), rtl)),
        }
    }
    chunks
}

/// Place one fragment's frames.
///
/// A fragment whose text stays inside one direction yields a single frame; a
/// fragment that mixes RTL text with punctuation, digits or Latin letters
/// yields one frame per directional chunk, because LibreOffice's text-frame
/// layout loses the left-to-right override at the first such character (see the
/// module docs). The chunk offsets come from the embedded program's own
/// advances, scaled by the same factor as the fragment.
fn place(fragment: &Fragment, frame: &Frame, face: Option<&FaceProgram>) -> Vec<Placed> {
    let quad = quad_of(&fragment.bounds, fragment.size, fragment.rotation_deg);
    let (ox, oy) = frame.point(quad.origin.0, quad.origin.1);
    // The fragment's baseline direction and glyph "up" axis in the displayed
    // frame (y down): a rotated frame is the upright one turned by `angle`.
    let (dx, dy) = frame.direction(quad.dir.0, quad.dir.1);
    let (ux, uy) = (dy, -dx);
    let angle = dy.atan2(dx); // clockwise in the y-down displayed frame

    let size = fragment.size.max(0.5);
    let (ascent, descent, gap) = match face {
        Some(f) => (f.ascent, f.descent, f.line_gap),
        None => (0.905, 0.212, 0.0),
    };
    let line_height = ((ascent + descent + gap) * size).max(1.0);

    let advance = quad.advance.max(0.0);

    // The horizontal scale that makes the fragment's own advance fill its box.
    // The engine reports the box (which carries `Tz`, a synthetic `/Widths`
    // array, a condensed text matrix…) but not the factor itself, so it is
    // measured: the natural advance of the text in the embedded program, at the
    // fragment's size, against the advance the source really drew. Only when the
    // program cannot be measured does the matrix ratio stand in. LibreOffice
    // rounds `style:text-scale` to 1 %, so the residual stays under half a
    // percent of the advance.
    let matrix_ratio = if fragment.scale_y.abs() > 1e-9 {
        fragment.scale_x / fragment.scale_y
    } else {
        1.0
    };
    let natural = face
        .and_then(|f| natural_width_em(&f.bytes, &fragment.text))
        .map(|em| em * size);
    // Only a box **wider** than the program's own advance is corrected. A
    // narrower one is what kerning looks like — the producer paired its glyphs
    // and LibreOffice pairs them again when it lays the text out, so scaling
    // there would count the kerning twice (measured: a slide deck went from
    // 99.4 % of the words matched to 75 %).
    let ratio = match natural {
        Some(n) if n > 0.05 && advance > n * 1.01 => advance / n,
        _ => matrix_ratio,
    };
    let text_scale = (ratio * 100.0).round().clamp(50.0, 200.0) as u32;

    // The guard is what keeps the paragraph on one line. Three regimes, all
    // measured:
    // * a run backed by its own program — LibreOffice lays it out with the
    //   source font's advances (verified: a rendered digit run is as wide as
    //   the source run), so a couple of percent is enough;
    // * a run that falls back to a substitute font — its advances are unknown,
    //   and a substitute is routinely 20–30 % wider;
    // * a complex-script run — LibreOffice drops the embedded program entirely
    //   and lays the text out with a system font (measured: 1.6× the source
    //   advance on a Hebrew payslip), so the guard has to be generous or the
    //   fragment wraps and the words land on the wrong lines.
    let complex = is_complex_script(&fragment.text) || fragment.direction == Direction::Rtl;
    let guard = if complex {
        advance + 10.0
    } else if natural.is_some() {
        (advance * 0.02).max(1.0)
    } else {
        // Either no program backs the run, or the program has no glyph for one
        // of its characters: the consumer will substitute, and the width it
        // lands on is unknown.
        advance * 0.30 + 4.0
    };
    // The frame must also hold the text as the consumer will really set it:
    // when the program measures wider than the source advance (kerning pairs
    // the exporter does not apply), a frame sized to the source advance alone
    // would wrap. `natural` is an upper bound — LibreOffice kerns on top of it —
    // so covering it costs nothing but a slightly wider box.
    let w = (advance + guard).max(natural.unwrap_or(0.0) + 1.0).max(1.0);
    let h = line_height.max(quad.height).max(1.0) + 1.0;
    // The frame's top edge sits `below` above the baseline, along the glyph "up"
    // axis; a rotated frame's corner is that point pushed back along the
    // baseline for a right-aligned paragraph.
    let below = line_height - descent * size;

    // A right-to-left paragraph is right-aligned inside its frame, so the
    // frame's right edge — not its left edge — has to land on the fragment's
    // right edge: the wrap guard would otherwise shift the text.
    let right_aligned = fragment.direction == Direction::Rtl && !fragment.force_ltr;
    let along = if right_aligned { -(w - advance) } else { 0.0 };
    let corner = |offset: f64| {
        (
            ox + ux * below + dx * (offset + along),
            oy + uy * below + dy * (offset + along),
        )
    };

    let (x, y) = corner(0.0);
    let rotation_deg = angle.to_degrees();

    let single = Placed {
        text: fragment.text.clone(),
        force_ltr: fragment.force_ltr,
        right_to_left: right_aligned,
        x,
        y,
        w,
        h,
        rotation_deg,
        size,
        line_height,
        text_scale,
    };

    // Splitting only helps a fragment written in drawn order, and only when the
    // program can measure every chunk — otherwise the chunk offsets would be
    // guesses.
    if !fragment.force_ltr {
        return vec![single];
    }
    let chunks = directional_chunks(&fragment.text);
    if chunks.len() < 2 || !chunks.iter().any(|(_, rtl)| *rtl) {
        return vec![single];
    }
    // Chunk offsets: the program's own advances when it can measure them, and
    // otherwise a share of the fragment's advance proportional to the character
    // count — a guess, but a far smaller error than a mirrored text layer.
    let measured: Option<Vec<f64>> = face.and_then(|program| {
        chunks
            .iter()
            .map(|(text, _)| natural_width_em(&program.bytes, text).map(|em| em * size * ratio))
            .collect()
    });
    let total_chars = fragment.text.chars().count().max(1) as f64;
    let widths: Vec<f64> = measured.unwrap_or_else(|| {
        chunks
            .iter()
            .map(|(text, _)| advance * (text.chars().count() as f64 / total_chars))
            .collect()
    });
    let mut offsets = Vec::with_capacity(chunks.len());
    let mut cursor = 0.0;
    for width in &widths {
        offsets.push(cursor);
        cursor += width;
    }
    chunks
        .into_iter()
        .zip(offsets)
        .zip(widths)
        .map(|(((text, rtl), offset), chunk_advance)| {
            let chunk_advance = chunk_advance.max(0.0);
            let chunk_guard = if complex {
                chunk_advance + 10.0
            } else {
                (chunk_advance * 0.02).max(1.0)
            };
            let (x, y) = corner(offset);
            Placed {
                // A chunk of punctuation, digits or Latin letters needs no
                // override: LibreOffice already sets it left-to-right.
                force_ltr: rtl,
                right_to_left: false,
                text,
                x,
                y,
                w: (chunk_advance + chunk_guard).max(1.0),
                h,
                rotation_deg,
                size,
                line_height,
                text_scale,
            }
        })
        .collect()
}

// ── styles ──────────────────────────────────────────────────────────────────

/// Automatic styles, interned so identical declarations are emitted once.
#[derive(Default)]
struct StyleBook {
    auto: String,
    paragraphs: BTreeMap<String, String>,
    next: usize,
}

impl StyleBook {
    /// The name of a paragraph style with exactly `body` as its properties, or
    /// a freshly minted one. `prefix` keeps the page anchors (`Pg…`) apart from
    /// the fragment styles (`P…`) so a consumer can tell them at a glance.
    fn paragraph(&mut self, prefix: &str, body: String) -> String {
        let key = format!("{prefix}|{body}");
        if let Some(name) = self.paragraphs.get(&key) {
            return name.clone();
        }
        let name = format!("{prefix}{}", self.next);
        self.next += 1;
        self.auto.push_str(&format!(
            "<style:style style:name=\"{name}\" style:family=\"paragraph\">{body}</style:style>"
        ));
        self.paragraphs.insert(key, name.clone());
        name
    }
}

/// The properties every frame shares: no fill, no stroke, no insets, no
/// auto-grow. The four `fo:padding-*` attributes are what actually zero
/// Impress's default insets — `fo:padding` alone does not (measured).
const FRAME_PROPERTIES: &str = "draw:fill=\"none\" draw:stroke=\"none\" fo:padding=\"0pt\" \
fo:padding-left=\"0pt\" fo:padding-right=\"0pt\" fo:padding-top=\"0pt\" fo:padding-bottom=\"0pt\" \
draw:auto-grow-width=\"false\" draw:auto-grow-height=\"false\" \
draw:textarea-vertical-align=\"top\" style:wrap=\"none\" \
style:vertical-pos=\"from-top\" style:vertical-rel=\"page\" \
style:horizontal-pos=\"from-left\" style:horizontal-rel=\"page\"";

fn graphic_style(name: &str) -> String {
    format!(
        "<style:style style:name=\"{name}\" style:family=\"graphic\">\
<style:graphic-properties {FRAME_PROPERTIES}/></style:style>"
    )
}

/// The paragraph style of one fragment's text: exact line height, zero margins,
/// the writing mode (left-to-right for every drawn-order fragment, including
/// right-to-left ones written inside an override), and the run's character
/// formatting.
fn fragment_style_body(
    fragment: &Fragment,
    placed: &Placed,
    family: &str,
    face_is_embedded: bool,
) -> String {
    let writing_mode = if placed.right_to_left {
        "rl-tb"
    } else {
        "lr-tb"
    };
    let mut family_attr = String::new();
    esc_attr(family, &mut family_attr);
    // ODF resolves a run's face per script slot: `style:font-name` covers
    // Western text, but Hebrew and Arabic are set with the **complex** family.
    // Without `style:font-family-complex`, LibreOffice silently sets them in its
    // default CTL font (measured: Noto Sans + DejaVu Sans instead of the
    // embedded program, which costs the whole geometry).
    let size_pt = num(placed.size);
    let mut text = format!(
        "style:font-name=\"{family_attr}\" fo:font-size=\"{size_pt}pt\" fo:color=\"{}\" \
style:font-family-asian=\"{family_attr}\" style:font-family-complex=\"{family_attr}\" \
style:font-size-asian=\"{size_pt}pt\" style:font-size-complex=\"{size_pt}pt\"",
        hex_color(fragment.color)
    );
    if placed.text_scale != 100 {
        text.push_str(&format!(" style:text-scale=\"{}%\"", placed.text_scale));
    }
    // An embedded program already *is* the run's real face — declaring the
    // weight on top of it makes LibreOffice synthesise a bold/italic variant,
    // which widens the text until the box wraps (measured).
    if !face_is_embedded {
        if fragment.bold {
            text.push_str(" fo:font-weight=\"bold\"");
        }
        if fragment.italic {
            text.push_str(" fo:font-style=\"italic\"");
        }
    }
    format!(
        "<style:paragraph-properties fo:line-height=\"{}pt\" fo:margin=\"0pt\" \
fo:text-align=\"start\" style:writing-mode=\"{writing_mode}\"/>\
<style:text-properties {text}/>",
        num(placed.line_height)
    )
}

/// The paragraph that anchors a page's frames in an ODT body: a master-page
/// switch (which starts the page) with a hairline line so the empty paragraph
/// can never push the document onto an extra page.
fn page_anchor_style_body(master: &str) -> String {
    format!(
        "<style:paragraph-properties style:master-page-name=\"{master}\" \
fo:break-before=\"page\" fo:line-height=\"1pt\" fo:margin=\"0pt\"/>\
<style:text-properties fo:font-size=\"1pt\"/>"
    )
}

// ── package ─────────────────────────────────────────────────────────────────

/// One master page (and its page layout) per distinct source page size.
struct Master {
    name: String,
    layout: String,
    width: f64,
    height: f64,
}

fn masters_for(pages: &[Page]) -> Vec<Master> {
    let mut masters: Vec<Master> = Vec::new();
    for page in pages.iter() {
        let (w, h) = (page.frame.width, page.frame.height);
        if masters
            .iter()
            .any(|m| (m.width - w).abs() < 0.01 && (m.height - h).abs() < 0.01)
        {
            continue;
        }
        let index = masters.len() + 1;
        // LibreOffice Writer applies a master page's layout only when the
        // document's default page style is reachable: a master page that is not
        // named `Standard` is ignored and every page falls back to A4 (measured).
        // Impress takes the first master page whatever its name.
        masters.push(Master {
            name: if index == 1 {
                "Standard".to_string()
            } else {
                format!("Standard{index}")
            },
            layout: format!("pm{index}"),
            width: w,
            height: h,
        });
    }
    if masters.is_empty() {
        // A document with no readable page geometry still has to be a valid
        // package: fall back to an A4 master page and an empty body.
        masters.push(Master {
            name: "Standard".to_string(),
            layout: "pm1".to_string(),
            width: 595.276,
            height: 841.89,
        });
    }
    masters
}

fn master_of<'m>(masters: &'m [Master], frame: &Frame) -> &'m Master {
    masters
        .iter()
        .find(|m| (m.width - frame.width).abs() < 0.01 && (m.height - frame.height).abs() < 0.01)
        .unwrap_or(&masters[0])
}

fn build(doc: &Document, options: &FixedLayoutOptions, kind: Kind) -> Vec<u8> {
    let pages = collect_pages(
        doc,
        options,
        match kind {
            // Writer re-anchors a rotated frame whose box crosses the left page
            // edge (measured), so such a frame stays painted into the picture.
            Kind::Odt => RotatedText::AnyExceptLeftEdge,
            // Impress applies the rotation as written.
            Kind::Odp => RotatedText::Any,
        },
    );
    let (faces, face_of) = build_face_programs(doc, &pages);
    let masters = masters_for(&pages);

    let mut styles = StyleBook::default();
    let mut body = String::new();
    let mut images: Vec<Vec<u8>> = Vec::new();
    let mut frame_id = 0usize;

    for (index, page) in pages.iter().enumerate() {
        let page_no = index + 1;
        let master = master_of(&masters, &page.frame);
        let mut frames = String::new();

        if !page.background.is_empty() {
            images.push(page.background.clone());
            let href = format!("Pictures/img{}.png", images.len());
            frames.push_str(&frame(
                kind,
                page_no,
                "frBg",
                &format!("page{page_no}"),
                0.0,
                0.0,
                page.frame.width,
                page.frame.height,
                0.0,
                &format!(
                    "<draw:image xlink:href=\"{href}\" xlink:type=\"simple\" \
xlink:show=\"embed\" xlink:actuate=\"onLoad\"/>"
                ),
            ));
        }

        for fragment in page.fragments.iter().filter(|fragment| !fragment.hidden) {
            let face = face_of
                .get(&fragment.font_key)
                .and_then(|i| *i)
                .and_then(|i| faces.get(i));
            let family = match face {
                Some(f) => f.family.clone(),
                None => fragment.fallback_family.clone(),
            };
            for placed in place(fragment, &page.frame, face) {
                let para = styles.paragraph(
                    "P",
                    fragment_style_body(fragment, &placed, &family, face.is_some()),
                );
                let mut text = String::new();
                push_fragment_text(&mut text, &placed.text, placed.force_ltr);
                frame_id += 1;
                frames.push_str(&frame(
                    kind,
                    page_no,
                    "frTx",
                    &format!("tx{frame_id}"),
                    placed.x,
                    placed.y,
                    placed.w,
                    placed.h,
                    placed.rotation_deg,
                    &format!(
                        "<draw:text-box><text:p text:style-name=\"{para}\">{text}</text:p></draw:text-box>"
                    ),
                ));
            }
        }

        match kind {
            Kind::Odt => {
                let anchor = styles.paragraph("Pg", page_anchor_style_body(&master.name));
                body.push_str(&format!(
                    "<text:p text:style-name=\"{anchor}\">{frames}</text:p>"
                ));
            }
            Kind::Odp => {
                body.push_str(&format!(
                    "<draw:page draw:name=\"page{page_no}\" draw:style-name=\"dp1\" \
draw:master-page-name=\"{}\">{frames}</draw:page>",
                    master.name
                ));
            }
        }
    }

    let font_decls = font_face_decls(&pages, &faces, &face_of);
    let mut auto = String::new();
    auto.push_str(&graphic_style("frBg"));
    auto.push_str(&graphic_style("frTx"));
    if kind == Kind::Odp {
        auto.push_str(
            "<style:style style:name=\"dp1\" style:family=\"drawing-page\">\
<style:drawing-page-properties draw:fill=\"none\"/></style:style>",
        );
    }
    auto.push_str(&styles.auto);

    let content = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<office:document-content {NS} office:version=\"1.3\">\
<office:font-face-decls>{font_decls}</office:font-face-decls>\
<office:automatic-styles>{auto}</office:automatic-styles>\
<office:body><{}>{body}</{}></office:body></office:document-content>",
        kind.body_element(),
        kind.body_element()
    );

    let mut layouts = String::new();
    let mut master_pages = String::new();
    for master in &masters {
        let orientation = if master.width > master.height {
            "landscape"
        } else {
            "portrait"
        };
        layouts.push_str(&format!(
            "<style:page-layout style:name=\"{}\"><style:page-layout-properties \
fo:page-width=\"{}pt\" fo:page-height=\"{}pt\" fo:margin=\"0pt\" \
style:print-orientation=\"{orientation}\"/></style:page-layout>",
            master.layout,
            num(master.width),
            num(master.height)
        ));
        master_pages.push_str(&format!(
            "<style:master-page style:name=\"{}\" style:page-layout-name=\"{}\"/>",
            master.name, master.layout
        ));
    }
    // `<office:styles>` is not optional in practice: without it Impress ignores
    // the master page's layout and renders every slide at its default size.
    let styles_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<office:document-styles {NS} office:version=\"1.3\">\
<office:font-face-decls>{font_decls}</office:font-face-decls>\
<office:automatic-styles>{layouts}</office:automatic-styles>\
<office:styles/>\
<office:master-styles>{master_pages}</office:master-styles></office:document-styles>"
    );

    package(kind, content, styles_xml, images, font_parts(&faces))
}

/// One `draw:frame`, anchored to its page in an ODT body and laid out on its
/// slide in an ODP one.
///
/// A rotated frame carries `draw:transform="rotate (θ)"` — LibreOffice turns
/// the frame **and its text** by θ, counter-clockwise in the page's y-down
/// space, about the **page origin** (measured: the shape's own `svg:x`/`svg:y`
/// are the pre-image of that rotation). `x`/`y` are therefore the corner the
/// frame's top-left lands on once rotated, and the pre-image is the inverse
/// rotation of that corner.
#[allow(clippy::too_many_arguments)]
fn frame(
    kind: Kind,
    page_no: usize,
    style: &str,
    name: &str,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    rotation_deg: f64,
    inner: &str,
) -> String {
    let mut attrs = format!("draw:style-name=\"{style}\" draw:name=\"{name}\"");
    if kind == Kind::Odp {
        attrs.push_str(" draw:layer=\"layout\"");
    } else {
        attrs.push_str(&format!(
            " text:anchor-type=\"page\" text:anchor-page-number=\"{page_no}\""
        ));
    }
    let (px, py) = if rotation_deg.abs() < 0.01 {
        (x, y)
    } else {
        let theta = -rotation_deg.to_radians();
        let (sin, cos) = theta.sin_cos();
        attrs.push_str(&format!(" draw:transform=\"rotate ({theta:.6})\""));
        (cos * x - sin * y, sin * x + cos * y)
    };
    format!(
        "<draw:frame {attrs} svg:x=\"{}pt\" svg:y=\"{}pt\" svg:width=\"{}pt\" svg:height=\"{}pt\">\
{inner}</draw:frame>",
        num(px),
        num(py),
        num(w),
        num(h)
    )
}

/// The `<style:font-face>` declarations: one per embedded program (pointing at
/// its `Fonts/` part) and one per fallback family the fragments reference.
fn font_face_decls(
    pages: &[Page],
    faces: &[FaceProgram],
    face_of: &BTreeMap<(String, String), Option<usize>>,
) -> String {
    let mut out = String::new();
    let mut declared: Vec<String> = Vec::new();
    for (i, face) in faces.iter().enumerate() {
        let part = font_part_name(face, i);
        let mut family = String::new();
        esc_attr(&face.family, &mut family);
        declared.push(face.family.to_ascii_lowercase());
        out.push_str(&format!(
            "<style:font-face style:name=\"{family}\" svg:font-family=\"'{family}'\">\
<svg:font-face-src><svg:font-face-uri xlink:href=\"{part}\" xlink:type=\"simple\" \
xlink:show=\"embed\" xlink:actuate=\"onLoad\"/></svg:font-face-src></style:font-face>"
        ));
    }
    // A family with no embeddable program is still declared, so the consumer
    // resolves the name it was given instead of guessing another one.
    for page in pages {
        for fragment in &page.fragments {
            if face_of.get(&fragment.font_key).and_then(|i| *i).is_some() {
                continue;
            }
            let family = fragment.fallback_family.trim();
            if family.is_empty() || declared.iter().any(|d| d == &family.to_ascii_lowercase()) {
                continue;
            }
            declared.push(family.to_ascii_lowercase());
            let mut escaped = String::new();
            esc_attr(family, &mut escaped);
            out.push_str(&format!(
                "<style:font-face style:name=\"{escaped}\" svg:font-family=\"'{escaped}'\"/>"
            ));
        }
    }
    out
}

fn font_part_name(face: &FaceProgram, index: usize) -> String {
    let ext = if face.format == "otf" { "otf" } else { "ttf" };
    format!("Fonts/font{}.{ext}", index + 1)
}

/// `(part name, bytes, media type)` of every embedded program.
fn font_parts(faces: &[FaceProgram]) -> Vec<(String, Vec<u8>)> {
    faces
        .iter()
        .enumerate()
        .map(|(i, face)| (font_part_name(face, i), face.bytes.clone()))
        .collect()
}

fn package(
    kind: Kind,
    content: String,
    styles: String,
    images: Vec<Vec<u8>>,
    fonts: Vec<(String, Vec<u8>)>,
) -> Vec<u8> {
    let mut zip = ZipWriter::new();
    // The mimetype part must be the first entry and stored uncompressed.
    zip.add_stored("mimetype", kind.mimetype().as_bytes());
    zip.add_deflated("content.xml", content.as_bytes());
    zip.add_deflated("styles.xml", styles.as_bytes());

    let mut manifest = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<manifest:manifest xmlns:manifest=\"urn:oasis:names:tc:opendocument:xmlns:manifest:1.0\" \
manifest:version=\"1.3\">\
<manifest:file-entry manifest:full-path=\"/\" manifest:version=\"1.3\" \
manifest:media-type=\"{}\"/>\
<manifest:file-entry manifest:full-path=\"content.xml\" manifest:media-type=\"text/xml\"/>\
<manifest:file-entry manifest:full-path=\"styles.xml\" manifest:media-type=\"text/xml\"/>",
        kind.mimetype()
    );
    for (i, bytes) in images.iter().enumerate() {
        let name = format!("Pictures/img{}.png", i + 1);
        manifest.push_str(&format!(
            "<manifest:file-entry manifest:full-path=\"{name}\" manifest:media-type=\"image/png\"/>"
        ));
        zip.add_deflated(&name, bytes);
    }
    for (name, bytes) in &fonts {
        let media = if name.ends_with(".otf") {
            "application/x-font-otf"
        } else {
            "application/x-font-ttf"
        };
        manifest.push_str(&format!(
            "<manifest:file-entry manifest:full-path=\"{name}\" manifest:media-type=\"{media}\"/>"
        ));
        zip.add_deflated(name, bytes);
    }
    manifest.push_str("</manifest:manifest>");
    zip.add_deflated("META-INF/manifest.xml", manifest.as_bytes());

    zip.finish()
}
