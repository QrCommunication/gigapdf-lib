//! 1:1 PDF → PPTX export.
//!
//! [`pptx_from_pdf`] turns a PDF into a presentation that renders the source
//! page pixel for pixel while keeping its text editable:
//!
//! * **one slide per page**, at the page's own size (in the displayed frame —
//!   `/Rotate` applied);
//! * **the page's non-text layer as one background picture** — vectors, images,
//!   shadings, patterns and annotation appearances, painted by the engine's own
//!   rasteriser at 2 px/pt. Nothing that is not text is re-approximated by
//!   shapes, so nothing drifts;
//! * **every visible text run as a DrawingML text box on the run's own box**:
//!   left edge on the pen origin, top edge one em above the baseline, zero
//!   insets, no wrapping, no autofit — a renderer that drops the first baseline
//!   one em below the frame top (LibreOffice) lands every glyph on the source
//!   baseline. Rotation, colour, alpha, stroke-only rendering and RTL direction
//!   ride along;
//! * **exactly once**: a run is emitted when the rasteriser actually paints it.
//!   Annotation text is emitted as text, never baked into the background as
//!   well. Text the rasteriser does **not** paint — an invisible rendering
//!   mode, zero alpha, a layer covered by later opaque content — is kept
//!   *under* the opaque background picture: it stays in the deck (searchable,
//!   copyable, editable) and can never resurface on top of what hides it;
//! * **fragments, not paragraphs**: a run whose glyphs are placed by the PDF
//!   (justified / kerned) keeps one box per positioned fragment, and a line
//!   drawn glyph by glyph at its natural advance is merged back into a single
//!   box — so a 6 000-glyph page stays a few hundred editable lines instead of
//!   6 000 boxes. Where the PDF adjusted the spacing between two merged pieces
//!   (tracking, a kern, a metric the font does not carry), the piece carries
//!   the letter spacing that puts the next one back where the source had it;
//! * **the fonts travel with the deck** (`p:embeddedFontLst` + `.fntdata`
//!   EOT parts, named after the family the runs ask for), so the renderer uses
//!   the source glyphs and metrics instead of a substitute.
//!
//! The trade-off is explicit: shapes and images are pixel-exact *pictures*
//! rather than vector objects, and a renderer's own text-layout quantisation
//! (LibreOffice works in 1/100 mm) still drifts a long line by a fraction of a
//! point per glyph. See the module tests and `crates/core/tests/pptx_fidelity.rs`.

use std::collections::BTreeMap;
use std::rc::Rc;

use crate::content::{Bounds, ElementKind};
use crate::convert::office::{PPTX_LAYOUT, PPTX_MASTER, PPTX_THEME};
use crate::convert::zip::ZipWriter;
use crate::document::TextElementInfo;
use crate::raster::Canvas;
use crate::Document;

/// The engine's em box: `1.0` em above the baseline, `0.2` em below it.
const EM: f64 = 1.2;
/// Descender depth of that box, in em.
const DESC: f64 = 0.2;
/// Fragments closer than this (in em) along the baseline are one flow: the same
/// threshold the content layer splits positioned runs at.
const MERGE_TOL_EM: f64 = 0.02;
/// Absolute floor of that tolerance, so tiny type still merges on rounding.
const MERGE_TOL_PT: f64 = 0.05;
/// Widest gap (in em) a drawn space may bridge when merging a line.
const SPACE_GAP_EM: f64 = 1.0;
/// Device pixels per point of the background raster.
const RASTER_SCALE: f64 = 2.0;
/// Upper bound on a background raster's pixel count (a huge page is rendered
/// coarser rather than allocating hundreds of megabytes).
const RASTER_MAX_PIXELS: f64 = 4.0e6;
/// PowerPoint's largest slide edge (56 in).
const SLIDE_MAX_PT: f64 = 4032.0;
/// EMU per point.
const EMU_PER_PT: f64 = 12700.0;

/// Convert a PDF document to a 1:1 editable PowerPoint presentation.
pub fn pptx_from_pdf(doc: &Document) -> Vec<u8> {
    let pages = doc.page_count() as u32;
    let mut plans: Vec<PagePlan> = (1..=pages).map(|p| PagePlan::of(doc, p)).collect();
    let (deck_w, deck_h) = deck_size(&plans);
    for plan in &mut plans {
        plan.fit(deck_w, deck_h);
    }

    // Pass 1 — per page: the background raster, the visible runs, the fragments
    // they form, and which font programs the deck actually needs.
    let mut slides: Vec<SlideData> = Vec::with_capacity(pages as usize);
    let mut font_use: BTreeMap<String, usize> = BTreeMap::new();
    // One pass over the document's font programs: the merge decisions need
    // their metrics, the package needs their bytes.
    let resources = doc.font_resources();
    let metrics = TtfMetrics::from_resources(&resources);
    for (i, plan) in plans.iter().enumerate() {
        let page = i as u32 + 1;
        let slide = build_slide(doc, page, plan, &metrics, &mut font_use);
        slides.push(slide);
    }
    let faces = resolve_faces(&resources, &font_use);

    // Pass 2 — serialize.
    let mut zip = ZipWriter::new();
    let slide_count = slides.len();
    let mut slide_xmls: Vec<String> = Vec::with_capacity(slide_count);
    for (i, slide) in slides.iter().enumerate() {
        slide_xmls.push(slide_xml(slide, &plans[i], &faces, i + 1));
    }
    let has_fonts = !faces.embedded.is_empty();
    zip.add_deflated(
        "[Content_Types].xml",
        content_types(slide_count, has_fonts).as_bytes(),
    );
    zip.add_deflated("_rels/.rels", package_rels().as_bytes());
    zip.add_deflated("docProps/core.xml", core_props(doc).as_bytes());
    zip.add_deflated("docProps/app.xml", app_props(doc).as_bytes());
    zip.add_deflated(
        "ppt/presentation.xml",
        presentation_xml(slide_count, deck_w, deck_h, &faces).as_bytes(),
    );
    zip.add_deflated(
        "ppt/_rels/presentation.xml.rels",
        presentation_rels(slide_count, faces.embedded.len()).as_bytes(),
    );
    zip.add_deflated("ppt/theme/theme1.xml", PPTX_THEME.as_bytes());
    zip.add_deflated("ppt/slideMasters/slideMaster1.xml", PPTX_MASTER.as_bytes());
    zip.add_deflated(
        "ppt/slideMasters/_rels/slideMaster1.xml.rels",
        SLIDE_MASTER_RELS.as_bytes(),
    );
    zip.add_deflated("ppt/slideLayouts/slideLayout1.xml", PPTX_LAYOUT.as_bytes());
    zip.add_deflated(
        "ppt/slideLayouts/_rels/slideLayout1.xml.rels",
        SLIDE_LAYOUT_RELS.as_bytes(),
    );
    for (i, slide) in slides.iter().enumerate() {
        let n = i + 1;
        zip.add_deflated(
            &format!("ppt/slides/slide{n}.xml"),
            slide_xmls[i].as_bytes(),
        );
        zip.add_deflated(
            &format!("ppt/slides/_rels/slide{n}.xml.rels"),
            slide_rels(n, slide.background.is_some()).as_bytes(),
        );
        if let Some(png) = &slide.background {
            // Already deflated: storing it avoids a pointless second pass.
            zip.add_stored(&format!("ppt/media/bg{n}.png"), png);
        }
    }
    for (i, face) in faces.embedded.iter().enumerate() {
        zip.add_stored(&format!("ppt/fonts/font{}.fntdata", i + 1), &face.bytes);
    }
    zip.finish()
}

// ═══════════════════════════════ page geometry ══════════════════════════════

/// How one source page maps onto its slide.
#[derive(Debug, Clone)]
struct PagePlan {
    /// The page's visible rectangle in user space (`[x0, y0, x1, y1]`, y up).
    rect: [f64; 4],
    /// `/Rotate`, normalized to 0/90/180/270 (the viewer's clockwise turn).
    rotate: i32,
    /// Page size in the displayed frame.
    display_w: f64,
    display_h: f64,
    /// Uniform scale onto the deck size, and the centring offset.
    scale: f64,
    off_x: f64,
    off_y: f64,
}

impl PagePlan {
    fn of(doc: &Document, page: u32) -> PagePlan {
        let rect = page_rect(doc, page);
        let rotate = match doc.page_info(page) {
            Ok((_, _, r)) if matches!(r, 90 | 180 | 270) => r,
            _ => 0,
        };
        let (pw, ph) = (rect[2] - rect[0], rect[3] - rect[1]);
        let (display_w, display_h) = if rotate % 180 == 0 {
            (pw, ph)
        } else {
            (ph, pw)
        };
        PagePlan {
            rect,
            rotate,
            display_w,
            display_h,
            scale: 1.0,
            off_x: 0.0,
            off_y: 0.0,
        }
    }

    /// Fit this page onto the deck box: identical sizes map 1:1, a deviant page
    /// is scaled uniformly and centred (a PPTX has a single `p:sldSz`).
    fn fit(&mut self, deck_w: f64, deck_h: f64) {
        if self.display_w <= 0.0 || self.display_h <= 0.0 {
            self.scale = 1.0;
            return;
        }
        let s = (deck_w / self.display_w).min(deck_h / self.display_h);
        self.scale = if (s - 1.0).abs() < 1e-9 { 1.0 } else { s };
        self.off_x = (deck_w - self.display_w * self.scale) / 2.0;
        self.off_y = (deck_h - self.display_h * self.scale) / 2.0;
    }

    /// Map a page-space point (already relative to `rect`'s origin, y up) into
    /// the displayed frame (y down). The four cases are the clockwise turn a
    /// viewer applies: for 90° the page's left edge becomes the top edge.
    fn map_point(&self, x: f64, y: f64) -> (f64, f64) {
        let (pw, ph) = (self.rect[2] - self.rect[0], self.rect[3] - self.rect[1]);
        match self.rotate {
            90 => (y, x),
            180 => (pw - x, y),
            270 => (ph - y, pw - x),
            _ => (x, ph - y),
        }
    }

    /// A text frame (pen origin + direction + advance + size, page space) as the
    /// slide box it becomes: `(x, y, w, h, rot)` in slide points, `rot` in
    /// clockwise 60000ths of a degree.
    fn to_slide(&self, f: &Frame) -> (f64, f64, f64, f64, i64) {
        let (px, py) = (f.ox - self.rect[0], f.oy - self.rect[1]);
        let (ux, uy) = (f.ux, f.uy);
        let (vx, vy) = (-f.uy, f.ux);
        let o = self.map_point(px, py);
        let u = self.map_point(px + ux, py + uy);
        let v = self.map_point(px + vx, py + vy);
        let (udx, udy) = (u.0 - o.0, u.1 - o.1);
        let (vdx, vdy) = (v.0 - o.0, v.1 - o.1);
        // The frame's top-left is one em "up" from the baseline origin.
        let (tx, ty) = (o.0 + f.fs * vdx, o.1 + f.fs * vdy);
        let rot = (udy.atan2(udx).to_degrees().rem_euclid(360.0) * 60000.0).round() as i64;
        let rot = if rot == 21_600_000 { 0 } else { rot };
        (
            self.off_x + self.scale * tx,
            self.off_y + self.scale * ty,
            self.scale * f.w,
            self.scale * EM * f.fs,
            rot,
        )
    }
}

/// The page's visible rectangle: the `/CropBox` when it differs from the
/// `/MediaBox` (what a viewer shows, and what `pdftotext` measures against).
fn page_rect(doc: &Document, page: u32) -> [f64; 4] {
    let norm = |r: [f64; 4]| {
        [
            r[0].min(r[2]),
            r[1].min(r[3]),
            r[0].max(r[2]),
            r[1].max(r[3]),
        ]
    };
    match doc.page_boxes(page) {
        Ok(boxes) => {
            let crop = norm(boxes.crop);
            if crop[2] - crop[0] > 0.0 && crop[3] - crop[1] > 0.0 {
                crop
            } else {
                norm(boxes.media)
            }
        }
        Err(_) => [0.0, 0.0, 612.0, 792.0],
    }
}

/// The deck's single slide size: the majority page size (ties to the earliest),
/// clamped to PowerPoint's 56-inch limit.
/// `(size key, size in points, occurrences)` — one entry per distinct page size.
type SizeClass = ((i64, i64), (f64, f64), usize);

fn deck_size(plans: &[PagePlan]) -> (f64, f64) {
    let mut classes: Vec<SizeClass> = Vec::new();
    for p in plans {
        let key = (
            (p.display_w * 100.0).round() as i64,
            (p.display_h * 100.0).round() as i64,
        );
        match classes.iter_mut().find(|(k, _, _)| *k == key) {
            Some((_, _, n)) => *n += 1,
            None => classes.push((key, (p.display_w, p.display_h), 1)),
        }
    }
    let (mut w, mut h) = classes
        .iter()
        .max_by_key(|(_, _, n)| *n)
        .map(|(_, size, _)| *size)
        .unwrap_or((960.0, 540.0));
    if w <= 0.0 || h <= 0.0 {
        (w, h) = (960.0, 540.0);
    }
    let over = (w / SLIDE_MAX_PT).max(h / SLIDE_MAX_PT);
    if over > 1.0 {
        w /= over;
        h /= over;
    }
    (w, h)
}

// ═══════════════════════════════ text geometry ══════════════════════════════

/// One text frame in page user space: the pen origin `o`, the unit advance
/// direction `u`, the on-page advance `w` and the effective font size `fs`.
/// The frame's box is `[0, w] × [-0.2 fs, +1.0 fs]` in the `(u, v)` basis with
/// `v = (-u.y, u.x)` — the engine's em box, which is also where a renderer puts
/// the first baseline of a top-anchored, inset-free text box.
#[derive(Debug, Clone, Copy)]
struct Frame {
    ox: f64,
    oy: f64,
    ux: f64,
    uy: f64,
    w: f64,
    fs: f64,
}

impl Frame {
    /// Recover the frame from the axis-aligned box the engine reports (the
    /// bounding box of the rotated em box) plus the run's rotation and skew.
    fn from_bounds(b: &Bounds, fs: f64, rot_deg: f64, skew_deg: f64) -> Frame {
        let th = rot_deg.to_radians();
        let (c, s) = (th.cos(), th.sin());
        let (ac, as_) = (c.abs(), s.abs());
        let em = EM * fs;
        // Width of the rotated rectangle from its better-conditioned axis.
        let w_eff = if ac >= as_ {
            (b.width - em * as_) / ac
        } else {
            (b.height - em * ac) / as_
        };
        // A skew widens the box by the sheared em height.
        let w = (w_eff - em * skew_deg.to_radians().tan().abs()).max(0.0);
        let cx = b.x + b.width / 2.0;
        let cy = b.y + b.height / 2.0;
        let mid = (EM / 2.0 - DESC) * fs; // centre of the em box above the baseline
        Frame {
            ox: cx - (w / 2.0) * c - mid * (-s),
            oy: cy - (w / 2.0) * s - mid * c,
            ux: c,
            uy: s,
            w,
            fs,
        }
    }

    /// Position of the pen origin along the baseline direction.
    fn start(&self) -> f64 {
        self.ox * self.ux + self.oy * self.uy
    }

    /// Signed distance of the baseline from the page origin, across the line.
    fn baseline(&self) -> f64 {
        -self.ox * self.uy + self.oy * self.ux
    }
}

/// Where a piece of text goes on the slide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layer {
    /// The rasteriser paints it: an editable box on top of the background.
    Above,
    /// The rasteriser does not paint it (invisible rendering mode, zero alpha,
    /// covered by later opaque content). The source has the text, so the deck
    /// keeps it — as an editable box **under** the opaque background picture,
    /// where it stays invisible but is still there to search, copy and edit.
    Below,
    /// No geometry to place it at (clipped away, zero size).
    Skip,
}

/// One emittable piece of a run (the run itself, or one of its positioned
/// fragments).
struct Item<'a> {
    run: &'a TextElementInfo,
    text: String,
    bounds: Bounds,
    frame: Frame,
    /// Whitespace only: never painted, but it separates two fragments.
    blank: bool,
    layer: Layer,
    /// Advance along the baseline: the font's own metrics when they are known,
    /// else the engine's pen advance.
    adv: f64,
    /// The renderer will lay this piece out at the PDF's own advance: its font
    /// travels with the deck (or is a Core-14 face a substitute measures
    /// identically) and the font's metrics agree with the pen advance. Only
    /// such pieces may be merged into a shared box.
    flowable: bool,
    /// Identity of the piece's font, for the "same face" merge condition.
    font_key: String,
}

/// Run properties carried into DrawingML.
#[derive(Debug, Clone)]
struct Style {
    typeface: String,
    bold: bool,
    italic: bool,
    size_pt: f64,
    color: String,
    alpha: Option<u32>,
    /// Stroke-only rendering (`Tr` 1/5): no fill, outline instead.
    stroke_only: bool,
    stroke_color: Option<String>,
    rtl: bool,
    font_id: String,
}

/// A text box: pieces in logical order, on one frame.
struct Fragment {
    /// `(text, style, letter spacing in points)` — the spacing is what makes the
    /// piece that follows land where the PDF put it.
    pieces: Vec<(String, Rc<Style>, Option<f64>)>,
    frame: Frame,
    /// The rasteriser does not paint it: emitted under the background.
    hidden: bool,
}

struct SlideData {
    background: Option<Vec<u8>>,
    fragments: Vec<Fragment>,
}

// ═══════════════════════════════ per-page build ═════════════════════════════

fn build_slide(
    doc: &Document,
    page: u32,
    plan: &PagePlan,
    ttf: &TtfMetrics,
    font_use: &mut BTreeMap<String, usize>,
) -> SlideData {
    let runs = doc.page_text_elements(page);
    let mut items: Vec<Item> = Vec::new();
    for run in &runs {
        let font_key = if run.font_id.is_empty() {
            format!("{}|{}|{}", run.base_font, run.bold, run.italic)
        } else {
            run.font_id.clone()
        };
        let flowable_font = ttf.flowable_font(&run.font_id, &run.base_font);
        let mut push = |text: &str, bounds: Bounds| {
            let frame = Frame::from_bounds(&bounds, run.font_size, run.rotation_deg, run.skew_x);
            let natural = ttf.natural(text, run.font_size, &run.font_id, &run.base_font);
            let adv = natural.unwrap_or(frame.w);
            let tol = (FLOW_TOL_EM * run.font_size).max(MERGE_TOL_PT);
            let flowable = flowable_font
                && natural.is_some_and(|n| (n - frame.w).abs() <= tol)
                && frame.fs > 0.0;
            items.push(Item {
                run,
                text: text.to_string(),
                bounds,
                frame,
                blank: text.trim().is_empty(),
                layer: Layer::Skip,
                adv,
                flowable,
                font_key: font_key.clone(),
            });
        };
        if run.segments.is_empty() {
            push(
                &run.text,
                Bounds {
                    x: run.x,
                    y: run.y,
                    width: run.width,
                    height: run.height,
                },
            );
        } else {
            for seg in &run.segments {
                push(&seg.text, seg.bounds);
            }
        }
    }

    // Visibility. Metadata first (rendering mode, alpha, geometry), then what
    // later opaque content hides.
    for item in items.iter_mut() {
        if item.blank {
            // A drawn space paints nothing, but it separates two pieces and is
            // re-inserted between them when they merge.
            item.layer = Layer::Above;
            continue;
        }
        let placed = item.bounds.width > 0.0 && item.bounds.height > 0.0 && item.frame.fs > 0.0;
        let painted = item.run.rendering_mode != 3
            && item.run.rendering_mode != 7
            && (item.run.fill_alpha > 0.001 || item.run.stroke_color.is_some());
        item.layer = if !placed {
            Layer::Skip
        } else if painted {
            Layer::Above
        } else {
            Layer::Below
        };
    }
    let occlusion = occlusion(doc, page, &items);
    let scale = raster_scale(plan);
    let mut background = None;
    if let Ok(textless) = doc.render_page_textless(page, plan.rect, scale) {
        // Partial overlaps are decided against the two full layers.
        if !occlusion.partial.is_empty() {
            if let Ok(full) = doc.render_page_full(page, plan.rect, scale) {
                for &i in &occlusion.partial {
                    if items[i].layer == Layer::Above
                        && !box_visible(&full, &textless, plan.rect, scale, &items[i])
                    {
                        items[i].layer = Layer::Below;
                    }
                }
            }
        }
        // Fully covered pieces are decided against the paint-order prefix that
        // ends at their cover, so no later text can be mistaken for their ink.
        for (cover, members) in &occlusion.covered {
            let verified = match cover.op_end {
                Some(op) => doc
                    .render_page_prefix_layers(page, plan.rect, scale, op)
                    .ok(),
                None => None,
            };
            for &i in members {
                if items[i].layer != Layer::Above {
                    continue;
                }
                let painted = match &verified {
                    Some((full, textless)) => {
                        box_visible(full, textless, plan.rect, scale, &items[i])
                    }
                    // No prefix to verify against (a cover inside a form
                    // XObject, or the per-page budget is spent): trust the
                    // geometry — the piece is inside an opaque element.
                    None => false,
                };
                if !painted {
                    items[i].layer = Layer::Below;
                }
            }
        }
        background = Some(rotate_canvas(&textless, plan.rotate).to_png());
    }

    let fragments = build_fragments(items, ttf, plan.scale, font_use);
    SlideData {
        background,
        fragments,
    }
}

/// What later opaque content hides, by paint order.
#[derive(Default)]
struct Occlusion {
    /// Pieces fully inside a later opaque element, grouped by that element.
    covered: Vec<(Cover, Vec<usize>)>,
    /// Pieces a later opaque element only overlaps: the two-layer raster decides.
    partial: Vec<usize>,
}

#[derive(Clone, Copy)]
struct Cover {
    /// Last operation of the cover in the page content (top-level covers only).
    op_end: Option<usize>,
    bounds: Bounds,
}

fn occlusion(doc: &Document, page: u32, items: &[Item]) -> Occlusion {
    let mut out = Occlusion::default();
    let Ok(elements) = doc.page_elements_deep(page) else {
        return out;
    };
    // Deep order == paint order; the k-th text element is the k-th run.
    let mut run_pos: Vec<usize> = Vec::new();
    let mut covers: Vec<(usize, Cover)> = Vec::new();
    for (pos, el) in elements.iter().enumerate() {
        match el.kind {
            ElementKind::Text => run_pos.push(pos),
            ElementKind::Image | ElementKind::Path => {
                let opaque = el.fill_alpha.unwrap_or(1.0) >= 0.999
                    && el
                        .blend_mode
                        .as_deref()
                        .map(|m| m.eq_ignore_ascii_case("normal"))
                        .unwrap_or(true);
                if let (true, Some(b)) = (opaque, el.bounds) {
                    covers.push((
                        pos,
                        Cover {
                            op_end: (!el.nested).then_some(el.op_end),
                            bounds: b,
                        },
                    ));
                }
            }
        }
    }
    if covers.is_empty() {
        return out;
    }
    // Items are laid out run by run, in run order.
    let mut item_run: Vec<usize> = Vec::with_capacity(items.len());
    let mut last: Option<*const TextElementInfo> = None;
    let mut run_idx = 0usize;
    for item in items {
        let ptr = item.run as *const TextElementInfo;
        if last != Some(ptr) {
            run_idx += 1;
            last = Some(ptr);
        }
        item_run.push(run_idx - 1);
    }
    for (i, item) in items.iter().enumerate() {
        if item.blank || item.layer == Layer::Skip {
            continue;
        }
        let Some(&rp) = run_pos.get(item_run[i]) else {
            continue;
        };
        let later = covers.iter().filter(|(pos, _)| *pos > rp);
        if let Some((_, cover)) = later
            .clone()
            .find(|(_, c)| contains(&c.bounds, &item.bounds))
        {
            let cover = *cover;
            match out
                .covered
                .iter_mut()
                .find(|(c, _)| c.op_end == cover.op_end)
            {
                Some((_, members)) => members.push(i),
                None => out.covered.push((cover, vec![i])),
            }
        } else if later
            .into_iter()
            .any(|(_, c)| overlaps(&item.bounds, &c.bounds))
        {
            out.partial.push(i);
        }
    }
    // Keep the prefix verification bounded: the first few covers are checked
    // against the raster, any further one is trusted geometrically.
    if out.covered.len() > MAX_VERIFIED_COVERS {
        out.covered.truncate(MAX_VERIFIED_COVERS);
        // Pieces of the dropped covers fall back to the geometric verdict.
        // (Their membership was never recorded, so nothing to undo.)
    }
    out
}

/// At most this many covers per page get a paint-order prefix render.
const MAX_VERIFIED_COVERS: usize = 3;
/// Tolerance (in em) between a piece's font metrics and the PDF's pen advance
/// for the piece to count as natural flow.
const FLOW_TOL_EM: f64 = 0.03;

fn contains(outer: &Bounds, inner: &Bounds) -> bool {
    inner.x >= outer.x - 1e-6
        && inner.y >= outer.y - 1e-6
        && inner.x + inner.width <= outer.x + outer.width + 1e-6
        && inner.y + inner.height <= outer.y + outer.height + 1e-6
}

fn overlaps(a: &Bounds, b: &Bounds) -> bool {
    a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height
}

/// Background resolution: 2 px/pt, coarser for a page whose raster would
/// exceed [`RASTER_MAX_PIXELS`].
fn raster_scale(plan: &PagePlan) -> f64 {
    let (pw, ph) = (plan.rect[2] - plan.rect[0], plan.rect[3] - plan.rect[1]);
    let area = (pw * ph).max(1.0);
    RASTER_SCALE
        .min((RASTER_MAX_PIXELS / area).sqrt())
        .max(0.25)
}

/// Did the full render paint anything the textless one did not, inside the
/// item's box? That is the whole definition of "visible": what a viewer sees.
fn box_visible(full: &Canvas, textless: &Canvas, rect: [f64; 4], scale: f64, item: &Item) -> bool {
    let b = &item.bounds;
    let fs = item.frame.fs;
    // The reported box can be narrower than the glyphs (a font with no metrics
    // is measured at half an em), so probe a little wider.
    let (x0, x1) = (b.x - 0.1 * fs, b.x + b.width.max(0.75 * fs) + 0.1 * fs);
    let (y0, y1) = (b.y - 0.05 * fs, b.y + b.height + 0.05 * fs);
    let px0 = ((x0 - rect[0]) * scale).floor() as i64 - 1;
    let px1 = ((x1 - rect[0]) * scale).ceil() as i64 + 1;
    let py0 = ((rect[3] - y1) * scale).floor() as i64 - 1;
    let py1 = ((rect[3] - y0) * scale).ceil() as i64 + 1;
    let (w, h) = (full.width as i64, full.height as i64);
    let (px0, px1) = (px0.max(0), px1.min(w - 1));
    let (py0, py1) = (py0.max(0), py1.min(h - 1));
    if px0 > px1 || py0 > py1 {
        return false;
    }
    let stride = full.width as usize * 4;
    for y in py0..=py1 {
        let row = y as usize * stride;
        for x in px0..=px1 {
            let i = row + x as usize * 4;
            if full.pixels[i..i + 4] != textless.pixels[i..i + 4] {
                return true;
            }
        }
    }
    false
}

/// Rotate a canvas by the page's `/Rotate` (clockwise), so the picture lands
/// axis-aligned on the slide.
fn rotate_canvas(c: &Canvas, rotate: i32) -> Canvas {
    let (w, h) = (c.width as usize, c.height as usize);
    let (nw, nh) = if rotate % 180 == 0 { (w, h) } else { (h, w) };
    let mut out = vec![0u8; nw * nh * 4];
    for y in 0..h {
        for x in 0..w {
            let (nx, ny) = match rotate {
                90 => (h - 1 - y, x),
                180 => (w - 1 - x, h - 1 - y),
                270 => (y, w - 1 - x),
                _ => (x, y),
            };
            let src = (y * w + x) * 4;
            let dst = (ny * nw + nx) * 4;
            out[dst..dst + 4].copy_from_slice(&c.pixels[src..src + 4]);
        }
    }
    Canvas {
        width: nw as u32,
        height: nh as u32,
        pixels: out,
    }
}

// ═══════════════════════════════ fragments ══════════════════════════════════

/// Group the page's items into lines, then into the text boxes a slide gets.
///
/// A line is a set of items sharing rotation, baseline, size and direction.
/// Inside it, consecutive items become one box when the PDF drew them as one
/// flow — adjacent at the natural advance, or separated by a drawn space — and
/// stay separate boxes when the PDF positioned them apart (justification, a
/// kerned fragment, a column gap), so each box starts exactly where the source
/// put it.
fn build_fragments(
    items: Vec<Item>,
    metrics: &TtfMetrics,
    scale: f64,
    font_use: &mut BTreeMap<String, usize>,
) -> Vec<Fragment> {
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by(|&a, &b| {
        let (fa, fb) = (items[a].frame, items[b].frame);
        rot_bucket(fa)
            .cmp(&rot_bucket(fb))
            .then(
                fa.baseline()
                    .partial_cmp(&fb.baseline())
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
            .then(
                fa.start()
                    .partial_cmp(&fb.start())
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
    });

    let mut styles: Vec<Rc<Style>> = Vec::new();
    let mut fragments: Vec<Fragment> = Vec::new();
    let mut line: Vec<usize> = Vec::new();
    let mut cur = LineKey::default();
    for &i in &order {
        let key = LineKey::of(&items[i]);
        if !line.is_empty() && !key.same_line(&cur) {
            emit_line(
                &mut line,
                &items,
                metrics,
                &mut styles,
                font_use,
                &mut fragments,
                scale,
            );
        }
        if line.is_empty() {
            cur = key;
        }
        line.push(i);
    }
    emit_line(
        &mut line,
        &items,
        metrics,
        &mut styles,
        font_use,
        &mut fragments,
        scale,
    );

    // Reading order: top to bottom, then left to right.
    fragments.sort_by(|a, b| {
        b.frame
            .baseline()
            .partial_cmp(&a.frame.baseline())
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(
                a.frame
                    .start()
                    .partial_cmp(&b.frame.start())
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
    });
    fragments
}

/// What makes two items share a line.
#[derive(Debug, Clone, Copy, Default)]
struct LineKey {
    rot: i64,
    baseline: f64,
    fs: f64,
    rtl: bool,
}

impl LineKey {
    fn of(item: &Item) -> LineKey {
        LineKey {
            rot: rot_bucket(item.frame),
            baseline: item.frame.baseline(),
            fs: item.frame.fs,
            rtl: item.run.direction == crate::text::Direction::Rtl,
        }
    }

    fn same_line(&self, other: &LineKey) -> bool {
        self.rot == other.rot
            && self.rtl == other.rtl
            && (self.baseline - other.baseline).abs() <= 0.2 * self.fs.min(other.fs)
            && (self.fs - other.fs).abs() <= 0.01 * self.fs.max(other.fs)
    }
}

fn rot_bucket(f: Frame) -> i64 {
    (f.ux.atan2(f.uy).to_degrees() * 2.0).round() as i64
}

/// Turn one line (its items in reading order) into fragments.
fn emit_line(
    line: &mut Vec<usize>,
    items: &[Item],
    metrics: &TtfMetrics,
    styles: &mut Vec<Rc<Style>>,
    font_use: &mut BTreeMap<String, usize>,
    fragments: &mut Vec<Fragment>,
    scale: f64,
) {
    if line.is_empty() {
        return;
    }
    let rtl = items[line[0]].run.direction == crate::text::Direction::Rtl;
    if rtl {
        // Logical order runs right to left: the rightmost item comes first.
        line.sort_by(|&a, &b| {
            items[b]
                .frame
                .start()
                .partial_cmp(&items[a].frame.start())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }
    let mut current: Vec<usize> = Vec::new();
    // Glyphs already in the fragment, and whether the last piece was a drawn
    // space (a word boundary).
    let mut glyphs = 0usize;
    let mut at_word_break = false;
    for &i in line.iter() {
        let item = &items[i];
        if item.layer == Layer::Skip {
            continue;
        }
        // A renderer lays text out in its own units (LibreOffice: 1/100 mm), so
        // a long line drifts by a fraction of a point per glyph. Closing the
        // box at a word boundary every few words restarts that drift on an
        // exact position — the next piece's own.
        if at_word_break && !item.blank && glyphs >= CHUNK_GLYPHS {
            push_fragment(
                &mut current,
                items,
                metrics,
                styles,
                font_use,
                fragments,
                scale,
            );
            glyphs = 0;
        }
        let merge = match current.last() {
            None => true,
            Some(&prev) => mergeable(&items[prev], item),
        };
        if merge {
            current.push(i);
        } else {
            push_fragment(
                &mut current,
                items,
                metrics,
                styles,
                font_use,
                fragments,
                scale,
            );
            current.push(i);
            glyphs = 0;
        }
        at_word_break = item.blank;
        glyphs += item.text.chars().count();
    }
    push_fragment(
        &mut current,
        items,
        metrics,
        styles,
        font_use,
        fragments,
        scale,
    );
    line.clear();
}

/// Whether `next` continues the fragment that ends with `prev`: the PDF drew
/// them as one flow. Pieces further apart than this stay separate boxes, each
/// starting exactly where the source put it.
fn mergeable(prev: &Item, next: &Item) -> bool {
    if !prev.flowable
        || !next.flowable
        || prev.layer != next.layer
        || prev.font_key != next.font_key
        || prev.run.rotation_deg != next.run.rotation_deg
    {
        return false;
    }
    let tol = (MERGE_TOL_EM * prev.frame.fs).max(MERGE_TOL_PT);
    let gap = next.frame.start() - (prev.frame.start() + prev.frame.w);
    if prev.blank || next.blank {
        // A drawn space bridges two pieces.
        return gap >= -tol && gap <= SPACE_GAP_EM * prev.frame.fs;
    }
    let same_run = std::ptr::eq(prev.run, next.run);
    if same_run {
        // Two positioned fragments of one run: the gap is the run's own kern.
        gap >= -KERN_TOL_EM * prev.frame.fs && gap <= tol
    } else {
        gap.abs() <= tol
    }
}

/// Glyphs after which a merged line is cut at the next word boundary.
const CHUNK_GLYPHS: usize = 24;
/// Widest kern (in em) between two fragments of one run that still merge into
/// a word. The kern is reproduced by the pieces' letter spacing, so it costs
/// nothing when the renderer does not apply the font's own kerning (subset
/// fonts usually ship none).
const KERN_TOL_EM: f64 = 0.12;

fn push_fragment(
    current: &mut Vec<usize>,
    items: &[Item],
    metrics: &TtfMetrics,
    styles: &mut Vec<Rc<Style>>,
    font_use: &mut BTreeMap<String, usize>,
    fragments: &mut Vec<Fragment>,
    scale: f64,
) {
    if current.is_empty() {
        return;
    }
    // A fragment made of nothing but drawn spaces has no ink and no word: drop it.
    if current.iter().all(|&i| items[i].blank) {
        current.clear();
        return;
    }
    let mut pieces: Vec<(String, Rc<Style>, Option<f64>)> = Vec::new();
    let mut min_start = f64::INFINITY;
    let mut max_end = f64::NEG_INFINITY;
    let mut frame = items[current[0]].frame;
    for (n, &i) in current.iter().enumerate() {
        let item = &items[i];
        // One `Rc<Style>` per distinct look on the page, so pieces that look
        // the same are recognisably the same run.
        let fresh = run_style(item.run, scale);
        let style = match styles.iter().find(|s| s.same_as(&fresh)) {
            Some(style) => Rc::clone(style),
            None => {
                let style = Rc::new(fresh);
                styles.push(Rc::clone(&style));
                style
            }
        };
        if !item.run.font_id.is_empty() {
            *font_use.entry(item.run.font_id.clone()).or_insert(0) += 1;
        }
        let start = item.frame.start();
        if start < min_start {
            min_start = start;
            frame = item.frame;
        }
        max_end = max_end.max(start + item.frame.w);
        // What separates this piece's natural advance from the PDF's pen
        // position after it: its own internal adjustments plus the gap to the
        // next piece. Spread over the piece's characters, that is the letter
        // spacing the renderer must apply for the next piece to start where
        // the source put it.
        let gap_after = current
            .get(n + 1)
            .map(|&j| items[j].frame.start() - (start + item.frame.w))
            .unwrap_or(0.0);
        let chars = item.text.chars().count().max(1) as f64;
        let spacing = (item.frame.w - item.adv + gap_after) / chars;
        // A font that ships its own kerning is expected to reproduce the
        // adjustments itself; pre-applying them would double them.
        let spacing = (spacing.abs() >= SPACING_MIN_PT && !metrics.kerning(&item.run.font_id))
            .then_some(spacing);
        // Consecutive pieces that share a style and a spacing are one run: a
        // line drawn glyph by glyph must not become one `<a:r>` per glyph.
        let same_spacing = |prev: Option<f64>| match (prev, spacing) {
            (None, None) => true,
            (Some(a), Some(b)) => (a - b).abs() < 1e-6,
            _ => false,
        };
        match pieces.last_mut() {
            Some((text, prev_style, prev_spacing))
                if Rc::ptr_eq(prev_style, &style) && same_spacing(*prev_spacing) =>
            {
                text.push_str(&item.text);
            }
            _ => pieces.push((item.text.clone(), Rc::clone(&style), spacing)),
        }
    }
    frame.w = if current.len() == 1 {
        items[current[0]].frame.w
    } else {
        (max_end - min_start).max(0.0)
    };
    let hidden = items[current[0]].layer == Layer::Below;
    fragments.push(Fragment {
        pieces,
        frame,
        hidden,
    });
    current.clear();
}

/// Letter spacing below this (points) is rounding noise and is not emitted.
const SPACING_MIN_PT: f64 = 0.005;

// ═══════════════════════════════ styles ═════════════════════════════════════

/// The run's DrawingML properties. The typeface is the run's resolved family;
/// when the deck embeds the run's own font program, [`run_xml`] substitutes the
/// family that program is registered under.
fn run_style(run: &TextElementInfo, scale: f64) -> Style {
    let typeface = if run.font_family.trim().is_empty() {
        "Arial".to_string()
    } else {
        run.font_family.clone()
    };
    let (bold, italic) = (run.bold, run.italic);
    let stroke_only = matches!(run.rendering_mode, 1 | 5);
    let stroke = run.stroke_color.map(hex);
    Style {
        typeface,
        bold,
        italic,
        size_pt: run.font_size * scale,
        color: hex(run.color),
        alpha: (run.fill_alpha < 0.999)
            .then(|| (run.fill_alpha.clamp(0.0, 1.0) * 100_000.0) as u32),
        stroke_only,
        stroke_color: if stroke_only || matches!(run.rendering_mode, 2 | 6) {
            stroke
        } else {
            None
        },
        rtl: run.direction == crate::text::Direction::Rtl,
        font_id: run.font_id.clone(),
    }
}

impl Style {
    /// Two runs share a style when every property a renderer can see is the
    /// same (the size is compared at 1/1000 pt, below any real difference).
    fn same_as(&self, other: &Style) -> bool {
        self.typeface == other.typeface
            && self.bold == other.bold
            && self.italic == other.italic
            && (self.size_pt - other.size_pt).abs() < 0.0005
            && self.color == other.color
            && self.alpha == other.alpha
            && self.stroke_only == other.stroke_only
            && self.stroke_color == other.stroke_color
            && self.rtl == other.rtl
            && self.font_id == other.font_id
    }
}

fn hex(rgb: [f64; 3]) -> String {
    let ch = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("{:02X}{:02X}{:02X}", ch(rgb[0]), ch(rgb[1]), ch(rgb[2]))
}

// ═══════════════════════════════ fonts ══════════════════════════════════════

/// One embedded font program and the family/style it is registered under.
struct Face {
    family: String,
    bold: bool,
    italic: bool,
    bytes: Vec<u8>,
}

/// The deck's font table: which family every physical font is served under, and
/// the programs to embed.
struct FaceTable {
    /// `font_id` → (family, bold, italic) for every physical font in use.
    by_id: BTreeMap<String, (String, bool, bool)>,
    embedded: Vec<Face>,
}

/// How a physical font is registered in the deck: the family a run asks for,
/// the style slot it occupies inside that family, and the names written into
/// the embedded program so a renderer matches it.
struct FaceIdentity {
    /// The family as the font itself names it (or the `/BaseFont` family when
    /// the program carries no names).
    family: String,
    /// The style written into the program's `name` table.
    style: &'static str,
    /// `usWeightClass` / `macStyle` weight.
    weight: u16,
    italic: bool,
    /// 0 regular, 1 bold, 2 italic, 3 bold italic.
    slot: u8,
}

fn resolve_faces(
    resources: &BTreeMap<String, crate::model::FontResource>,
    font_use: &BTreeMap<String, usize>,
) -> FaceTable {
    let mut by_id: BTreeMap<String, (String, bool, bool)> = BTreeMap::new();
    let mut embedded: Vec<Face> = Vec::new();
    let mut taken: BTreeMap<(String, u8), ()> = BTreeMap::new();
    // Most-used first, so the primary face keeps the plain family name and a
    // second program of the same family/style is the one that gets qualified.
    let mut order: Vec<(&String, &usize)> = font_use.iter().collect();
    order.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    for (id, _) in order {
        let Some(res) = resources.get(id) else {
            continue;
        };
        if res.bytes.is_empty() {
            continue;
        }
        let identity = face_identity(res);
        let mut family = identity.family.clone();
        if taken.contains_key(&(family.to_ascii_lowercase(), identity.slot)) {
            let tag: String = id.chars().take(6).collect();
            family = format!("{family} {tag}");
        }
        taken.insert((family.to_ascii_lowercase(), identity.slot), ());
        let bold = matches!(identity.slot, 1 | 3);
        let italic = matches!(identity.slot, 2 | 3);
        // The program must carry the family the runs ask for, or the renderer
        // substitutes another face — and it must be an EOT container, which is
        // what an Office font part is.
        let named = crate::font::sfnt_names::set_sfnt_names(
            &res.bytes,
            &family,
            identity.style,
            identity.weight,
            identity.italic,
        )
        .unwrap_or_else(|| res.bytes.clone());
        let bytes = crate::font::eot::wrap_sfnt(
            &named,
            &family,
            identity.style,
            identity.weight,
            identity.italic,
        );
        by_id.insert(id.clone(), (family.clone(), bold, italic));
        embedded.push(Face {
            family,
            bold,
            italic,
            bytes,
        });
    }
    FaceTable { by_id, embedded }
}

/// The family and style a font program is registered under: its own `name`
/// table when it has one, else the `/BaseFont`-derived variant.
fn face_identity(res: &crate::model::FontResource) -> FaceIdentity {
    let (id1, id2) = sfnt_names(&res.bytes).unwrap_or_default();
    let family = if !id1.trim().is_empty() {
        id1.trim().to_string()
    } else {
        res.family.trim().to_string()
    };
    let sub = id2.trim().to_ascii_lowercase();
    match sub.as_str() {
        "bold" => FaceIdentity {
            family,
            style: "Bold",
            weight: 700,
            italic: false,
            slot: 1,
        },
        "italic" | "oblique" => FaceIdentity {
            family,
            style: "Italic",
            weight: 400,
            italic: true,
            slot: 2,
        },
        "bold italic" | "bolditalic" | "bold oblique" | "bolditalic-" => FaceIdentity {
            family,
            style: "Bold Italic",
            weight: 700,
            italic: true,
            slot: 3,
        },
        // A weight that is not one of the four standard styles cannot share a
        // family slot with the regular face: it becomes its own family.
        _ if !sub.is_empty()
            && sub != "regular"
            && sub != "book"
            && sub != "roman"
            && sub != "normal" =>
        {
            let italic = sub.contains("italic") || sub.contains("oblique");
            let name = if sub.contains("italic") || sub.contains("oblique") {
                sub.replace("italic", "")
                    .replace("oblique", "")
                    .trim()
                    .to_string()
            } else {
                sub.clone()
            };
            FaceIdentity {
                family: if name.is_empty() {
                    family
                } else {
                    format!("{family} {name}")
                },
                style: if italic { "Italic" } else { "Regular" },
                weight: res.weight.max(1),
                italic,
                slot: if italic { 2 } else { 0 },
            }
        }
        _ => {
            // No usable subfamily name: the `/BaseFont` weight decides. 400/700
            // take the standard slots; anything else is its own family.
            let italic = res.italic;
            match (res.weight, italic) {
                (400, false) => FaceIdentity {
                    family,
                    style: "Regular",
                    weight: 400,
                    italic: false,
                    slot: 0,
                },
                (700, false) => FaceIdentity {
                    family,
                    style: "Bold",
                    weight: 700,
                    italic: false,
                    slot: 1,
                },
                (400, true) => FaceIdentity {
                    family,
                    style: "Italic",
                    weight: 400,
                    italic: true,
                    slot: 2,
                },
                (700, true) => FaceIdentity {
                    family,
                    style: "Bold Italic",
                    weight: 700,
                    italic: true,
                    slot: 3,
                },
                (w, it) => {
                    let name = weight_name(w);
                    FaceIdentity {
                        family: if it {
                            format!("{family} {name} Italic")
                        } else {
                            format!("{family} {name}")
                        },
                        style: if it { "Italic" } else { "Regular" },
                        weight: w.max(1),
                        italic: it,
                        slot: if it { 2 } else { 0 },
                    }
                }
            }
        }
    }
}

/// The conventional style name of a CSS weight.
fn weight_name(weight: u16) -> &'static str {
    match weight {
        0..=150 => "Thin",
        151..=250 => "ExtraLight",
        251..=350 => "Light",
        351..=450 => "Regular",
        451..=550 => "Medium",
        551..=650 => "SemiBold",
        651..=750 => "Bold",
        751..=850 => "ExtraBold",
        _ => "Black",
    }
}

/// Whether an sfnt directory lists the table `tag`.
fn has_table(program: &[u8], tag: &[u8; 4]) -> bool {
    if program.len() < 12 || &program[0..4] == b"ttcf" {
        return false;
    }
    let count = be16(program, 4) as usize;
    (0..count).any(|i| {
        let rec = 12 + i * 16;
        rec + 16 <= program.len() && &program[rec..rec + 4] == tag
    })
}

fn be16(d: &[u8], o: usize) -> u16 {
    if o + 2 > d.len() {
        return 0;
    }
    u16::from_be_bytes([d[o], d[o + 1]])
}

fn be32(d: &[u8], o: usize) -> u32 {
    if o + 4 > d.len() {
        return 0;
    }
    u32::from_be_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}

/// `(name ID 1, name ID 2)` of an sfnt program — the family and subfamily the
/// renderer will match the font by. Windows/Unicode records win over Macintosh
/// ones.
fn sfnt_names(bytes: &[u8]) -> Option<(String, String)> {
    let d = bytes;
    let base = if d.get(0..4)? == b"ttcf" {
        be32(d, 12) as usize
    } else {
        0
    };
    let count = be16(d, base + 4) as usize;
    let mut name_off = None;
    for i in 0..count {
        let rec = base + 12 + i * 16;
        if rec + 16 > d.len() {
            break;
        }
        if &d[rec..rec + 4] == b"name" {
            name_off = Some(be32(d, rec + 8) as usize);
            break;
        }
    }
    let name = name_off?;
    if name + 6 > d.len() {
        return None;
    }
    let records = be16(d, name + 2) as usize;
    let storage = name + be16(d, name + 4) as usize;
    let mut best: [Option<(u8, String)>; 2] = [None, None];
    for i in 0..records {
        let rec = name + 6 + i * 12;
        if rec + 12 > d.len() {
            break;
        }
        let platform = be16(d, rec);
        let name_id = be16(d, rec + 6);
        if name_id != 1 && name_id != 2 {
            continue;
        }
        let len = be16(d, rec + 8) as usize;
        let off = storage + be16(d, rec + 10) as usize;
        if off + len > d.len() {
            continue;
        }
        let raw = &d[off..off + len];
        let text: String = if platform == 3 || platform == 0 {
            let mut s = String::new();
            let mut k = 0;
            while k + 1 < raw.len() {
                if let Some(c) = char::from_u32(u16::from_be_bytes([raw[k], raw[k + 1]]) as u32) {
                    s.push(c);
                }
                k += 2;
            }
            s
        } else {
            raw.iter().map(|&b| b as char).collect()
        };
        let rank = match platform {
            3 => 3,
            0 => 2,
            1 => 1,
            _ => 0,
        };
        let slot = (name_id - 1) as usize;
        if best[slot].as_ref().map(|(r, _)| rank > *r).unwrap_or(true) {
            best[slot] = Some((rank, text));
        }
    }
    let family = best[0].take().map(|(_, s)| s).unwrap_or_default();
    let subfamily = best[1].take().map(|(_, s)| s).unwrap_or_default();
    Some((family, subfamily))
}

/// Natural advances of the document's fonts, for the fragment-merge decision.
struct TtfMetrics {
    faces: BTreeMap<String, FaceMetrics>,
}

struct FaceMetrics {
    font: crate::font::truetype::TrueTypeFont,
    /// The program carries pair-kerning data (`GPOS` / `kern`): a renderer may
    /// apply the font's own kerning, so the export does not pre-apply it.
    kerning: bool,
}

impl TtfMetrics {
    fn from_resources(resources: &BTreeMap<String, crate::model::FontResource>) -> TtfMetrics {
        let mut faces = BTreeMap::new();
        for (id, res) in resources {
            if let Some(font) = crate::font::truetype::TrueTypeFont::parse_metrics(&res.bytes) {
                faces.insert(
                    id.clone(),
                    FaceMetrics {
                        font,
                        kerning: has_table(&res.bytes, b"GPOS") || has_table(&res.bytes, b"kern"),
                    },
                );
            }
        }
        TtfMetrics { faces }
    }

    /// Whether the run's font carries pair-kerning data.
    fn kerning(&self, font_id: &str) -> bool {
        self.faces.get(font_id).map(|f| f.kerning).unwrap_or(false)
    }

    /// Will a renderer lay this run's face out with the font's own metrics?
    /// Either the deck carries the program (and the renderer matches it by
    /// name), or it is a Core-14 face whose metric-compatible substitute
    /// measures identically. Colour-bitmap faces are excluded: renderers
    /// re-encode them and do not honour their advances.
    fn flowable_font(&self, font_id: &str, base_font: &str) -> bool {
        if let Some(face) = self.faces.get(font_id) {
            return face.font.cblc_bytes().is_none() && face.font.sbix_glyphs().is_none();
        }
        crate::font::bundled::base14_kind(base_font).is_some()
    }

    /// The advance of `text` at `fs` from the font's own metrics: the embedded
    /// program's `hmtx`, or the Core-14 AFM for a standard face. `None` when the
    /// font's metrics are unknown (the caller then trusts the engine's pen
    /// advance).
    fn natural(&self, text: &str, fs: f64, font_id: &str, base_font: &str) -> Option<f64> {
        if let Some(face) = self.faces.get(font_id) {
            let mut units = 0.0;
            for ch in text.chars() {
                let gid = face.font.gid_for_unicode(ch as u32)?;
                units += face.font.advance_width(gid);
            }
            return Some(units / face.font.units_per_em() * fs);
        }
        if crate::font::bundled::base14_kind(base_font).is_some() {
            return Some(crate::font::afm::measure_winansi(base_font, text, fs));
        }
        None
    }
}

// ═══════════════════════════════ XML ════════════════════════════════════════

fn emu(points: f64) -> i64 {
    (points * EMU_PER_PT).round() as i64
}

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // Control characters are not representable in a text run; a tab or
            // line break inside a PDF run is a spacing artefact, not a break.
            c if (c as u32) < 0x20 || c == '\u{7F}' => out.push(' '),
            c if (c as u32) == 0xFFFE || (c as u32) == 0xFFFF => {}
            c => out.push(c),
        }
    }
    out
}

fn slide_xml(slide: &SlideData, plan: &PagePlan, faces: &FaceTable, n: usize) -> String {
    let mut tree = String::new();
    let mut id = 2usize;
    // Text the rasteriser does not paint goes first, under the opaque
    // background picture: present in the deck, invisible on the slide. Without
    // a background to hide behind it is dropped rather than shown.
    if slide.background.is_some() {
        for frag in slide.fragments.iter().filter(|f| f.hidden) {
            tree.push_str(&fragment_xml(&mut id, frag, plan, faces));
        }
    }
    if slide.background.is_some() {
        let (w, h) = (plan.display_w * plan.scale, plan.display_h * plan.scale);
        tree.push_str(&format!(
            "<p:pic><p:nvPicPr><p:cNvPr id=\"{id}\" name=\"bg{n}\"/><p:cNvPicPr/><p:nvPr/></p:nvPicPr>\
<p:blipFill><a:blip r:embed=\"rId1\"/><a:stretch><a:fillRect/></a:stretch></p:blipFill>\
<p:spPr><a:xfrm><a:off x=\"{x}\" y=\"{y}\"/><a:ext cx=\"{cx}\" cy=\"{cy}\"/></a:xfrm>\
<a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></p:spPr></p:pic>",
            id = id,
            n = n,
            x = emu(plan.off_x),
            y = emu(plan.off_y),
            cx = emu(w),
            cy = emu(h),
        ));
        id += 1;
    }
    for frag in slide.fragments.iter().filter(|f| !f.hidden) {
        tree.push_str(&fragment_xml(&mut id, frag, plan, faces));
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<p:sld xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" \
xmlns:p=\"http://schemas.openxmlformats.org/presentationml/2006/main\">\
<p:cSld><p:spTree><p:nvGrpSpPr><p:cNvPr id=\"1\" name=\"\"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>\
<p:grpSpPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"0\" cy=\"0\"/>\
<a:chOff x=\"0\" y=\"0\"/><a:chExt cx=\"0\" cy=\"0\"/></a:xfrm></p:grpSpPr>{tree}</p:spTree></p:cSld></p:sld>"
    )
}

/// One text box (`p:sp` with `txBox="1"`): the fragment's frame, zero insets,
/// no wrapping, no autofit, one paragraph of runs.
fn fragment_xml(id: &mut usize, frag: &Fragment, plan: &PagePlan, faces: &FaceTable) -> String {
    let (x, y, w, h, rot) = plan.to_slide(&frag.frame);
    let rtl = frag.pieces.first().map(|(_, s, _)| s.rtl).unwrap_or(false);
    let rot_attr = if rot == 0 {
        String::new()
    } else {
        format!(" rot=\"{rot}\"")
    };
    let mut runs = String::new();
    for (text, style, spacing) in &frag.pieces {
        runs.push_str(&run_xml(text, style, faces, *spacing));
    }
    let ppr = if rtl {
        "<a:pPr rtl=\"1\" algn=\"l\"/>"
    } else {
        ""
    };
    let out = format!(
        "<p:sp><p:nvSpPr><p:cNvPr id=\"{id}\" name=\"t{id}\"/><p:cNvSpPr txBox=\"1\"/><p:nvPr/></p:nvSpPr>\
<p:spPr><a:xfrm{rot_attr}><a:off x=\"{x}\" y=\"{y}\"/><a:ext cx=\"{cx}\" cy=\"{cy}\"/></a:xfrm>\
<a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom><a:noFill/></p:spPr>\
<p:txBody><a:bodyPr wrap=\"none\" lIns=\"0\" tIns=\"0\" rIns=\"0\" bIns=\"0\" anchor=\"t\"><a:noAutofit/></a:bodyPr>\
<a:lstStyle/><a:p>{ppr}{runs}</a:p></p:txBody></p:sp>",
        id = *id,
        x = emu(x),
        y = emu(y),
        cx = emu(w.max(0.5)),
        cy = emu(h.max(0.5)),
    );
    *id += 1;
    out
}

fn run_xml(text: &str, style: &Style, faces: &FaceTable, spacing: Option<f64>) -> String {
    let face = faces.by_id.get(&style.font_id);
    let (typeface, bold, italic) = match face {
        Some((family, b, i)) if !family.is_empty() => (family.clone(), *b, *i),
        _ => (style.typeface.clone(), style.bold, style.italic),
    };
    let mut attrs = format!(
        " lang=\"en-US\" sz=\"{}\"",
        (style.size_pt * 100.0).round() as i64
    );
    if let Some(spacing) = spacing {
        // Letter spacing, in 1/100 pt.
        attrs.push_str(&format!(" spc=\"{}\"", (spacing * 100.0).round() as i64));
    }
    if bold {
        attrs.push_str(" b=\"1\"");
    }
    if italic {
        attrs.push_str(" i=\"1\"");
    }
    let fill = if style.stroke_only {
        "<a:noFill/>".to_string()
    } else {
        let alpha = style
            .alpha
            .map(|a| format!("<a:alpha val=\"{a}\"/>"))
            .unwrap_or_default();
        format!(
            "<a:solidFill><a:srgbClr val=\"{}\">{alpha}</a:srgbClr></a:solidFill>",
            style.color
        )
    };
    // A stroked run keeps a hairline outline; the PDF's line width is not part
    // of the run's reported style, so it is derived from the type size.
    let line = style
        .stroke_color
        .as_ref()
        .map(|c| {
            format!(
                "<a:ln w=\"{}\"><a:solidFill><a:srgbClr val=\"{c}\"/></a:solidFill></a:ln>",
                emu(style.size_pt * 0.04)
            )
        })
        .unwrap_or_default();
    let face_xml = esc(&typeface);
    format!(
        "<a:r><a:rPr{attrs}>{fill}{line}<a:latin typeface=\"{face_xml}\"/>\
<a:ea typeface=\"{face_xml}\"/><a:cs typeface=\"{face_xml}\"/></a:rPr><a:t>{}</a:t></a:r>",
        esc(text)
    )
}

const SLIDE_MASTER_RELS: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout\" \
Target=\"../slideLayouts/slideLayout1.xml\"/>\
<Relationship Id=\"rId2\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme\" \
Target=\"../theme/theme1.xml\"/></Relationships>";

const SLIDE_LAYOUT_RELS: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster\" \
Target=\"../slideMasters/slideMaster1.xml\"/></Relationships>";

fn content_types(slide_count: usize, has_fonts: bool) -> String {
    let font = if has_fonts {
        "<Default Extension=\"fntdata\" ContentType=\"application/x-fontdata\"/>"
    } else {
        ""
    };
    let mut s = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
<Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
<Default Extension=\"xml\" ContentType=\"application/xml\"/>\
<Default Extension=\"png\" ContentType=\"image/png\"/>{font}\
<Override PartName=\"/ppt/presentation.xml\" \
ContentType=\"application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml\"/>\
<Override PartName=\"/ppt/slideMasters/slideMaster1.xml\" \
ContentType=\"application/vnd.openxmlformats-officedocument.presentationml.slideMaster+xml\"/>\
<Override PartName=\"/ppt/slideLayouts/slideLayout1.xml\" \
ContentType=\"application/vnd.openxmlformats-officedocument.presentationml.slideLayout+xml\"/>\
<Override PartName=\"/ppt/theme/theme1.xml\" \
ContentType=\"application/vnd.openxmlformats-officedocument.theme+xml\"/>\
<Override PartName=\"/docProps/core.xml\" \
ContentType=\"application/vnd.openxmlformats-package.core-properties+xml\"/>\
<Override PartName=\"/docProps/app.xml\" \
ContentType=\"application/vnd.openxmlformats-officedocument.extended-properties+xml\"/>"
    );
    for i in 1..=slide_count {
        s.push_str(&format!(
            "<Override PartName=\"/ppt/slides/slide{i}.xml\" \
ContentType=\"application/vnd.openxmlformats-officedocument.presentationml.slide+xml\"/>"
        ));
    }
    s.push_str("</Types>");
    s
}

fn package_rels() -> String {
    "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" \
Target=\"ppt/presentation.xml\"/>\
<Relationship Id=\"rIdCore\" Type=\"http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties\" \
Target=\"docProps/core.xml\"/>\
<Relationship Id=\"rIdApp\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/extended-properties\" \
Target=\"docProps/app.xml\"/></Relationships>"
        .to_string()
}

fn slide_rels(n: usize, has_background: bool) -> String {
    let image = if has_background {
        format!(
            "<Relationship Id=\"rId1\" \
Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/image\" \
Target=\"../media/bg{n}.png\"/>"
        )
    } else {
        String::new()
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">{image}\
<Relationship Id=\"rId2\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout\" \
Target=\"../slideLayouts/slideLayout1.xml\"/></Relationships>"
    )
}

fn presentation_xml(slide_count: usize, w: f64, h: f64, faces: &FaceTable) -> String {
    let mut ids = String::new();
    for i in 0..slide_count {
        ids.push_str(&format!(
            "<p:sldId id=\"{}\" r:id=\"rId{}\"/>",
            256 + i,
            2 + i
        ));
    }
    let font_attrs = if faces.embedded.is_empty() {
        ""
    } else {
        " embedTrueTypeFonts=\"1\" saveSubsetFonts=\"0\""
    };
    let mut embedded = String::new();
    if !faces.embedded.is_empty() {
        embedded.push_str("<p:embeddedFontLst>");
        // One `p:embeddedFont` per family, with its regular/bold/italic slots.
        let mut families: Vec<(String, [Option<usize>; 4])> = Vec::new();
        for (index, face) in faces.embedded.iter().enumerate() {
            let slot = match (face.bold, face.italic) {
                (false, false) => 0,
                (true, false) => 1,
                (false, true) => 2,
                (true, true) => 3,
            };
            match families
                .iter_mut()
                .find(|(name, _)| name.eq_ignore_ascii_case(&face.family))
            {
                Some((_, slots)) => {
                    if slots[slot].is_none() {
                        slots[slot] = Some(index);
                    }
                }
                None => {
                    let mut slots = [None; 4];
                    slots[slot] = Some(index);
                    families.push((face.family.clone(), slots));
                }
            }
        }
        for (family, slots) in &families {
            embedded.push_str(&format!(
                "<p:embeddedFont><p:font typeface=\"{}\" pitchFamily=\"2\" charset=\"0\"/>",
                esc(family)
            ));
            for (slot, name) in slots
                .iter()
                .zip(["regular", "bold", "italic", "boldItalic"])
            {
                if let Some(index) = slot {
                    embedded.push_str(&format!(
                        "<p:{name} r:id=\"rId{}\"/>",
                        slide_count + 2 + index
                    ));
                }
            }
            embedded.push_str("</p:embeddedFont>");
        }
        embedded.push_str("</p:embeddedFontLst>");
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<p:presentation xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" \
xmlns:p=\"http://schemas.openxmlformats.org/presentationml/2006/main\"{font_attrs}>\
<p:sldMasterIdLst><p:sldMasterId id=\"2147483648\" r:id=\"rId1\"/></p:sldMasterIdLst>\
<p:sldIdLst>{ids}</p:sldIdLst>\
<p:sldSz cx=\"{cx}\" cy=\"{cy}\"/><p:notesSz cx=\"6858000\" cy=\"9144000\"/>{embedded}</p:presentation>",
        cx = emu(w),
        cy = emu(h),
    )
}

fn presentation_rels(slide_count: usize, font_count: usize) -> String {
    let mut s = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster\" \
Target=\"slideMasters/slideMaster1.xml\"/>",
    );
    for i in 0..slide_count {
        s.push_str(&format!(
            "<Relationship Id=\"rId{}\" \
Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide\" \
Target=\"slides/slide{}.xml\"/>",
            2 + i,
            i + 1
        ));
    }
    for i in 0..font_count {
        s.push_str(&format!(
            "<Relationship Id=\"rId{}\" \
Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/font\" \
Target=\"fonts/font{}.fntdata\"/>",
            slide_count + 2 + i,
            i + 1
        ));
    }
    s.push_str("</Relationships>");
    s
}

/// `docProps/core.xml` from the PDF's own `/Info` — title, author, subject,
/// keywords, language and dates.
fn core_props(doc: &Document) -> String {
    let meta = |key: &str| doc.get_metadata(key).filter(|s| !s.is_empty());
    let mut body = String::new();
    let mut put = |tag: &str, value: Option<String>| {
        if let Some(v) = value {
            body.push_str(&format!("<{tag}>{}</{tag}>", esc(&v)));
        }
    };
    put("dc:title", meta("Title"));
    put("dc:creator", meta("Author"));
    put("dc:subject", meta("Subject"));
    put("cp:keywords", meta("Keywords"));
    put("dc:description", meta("Subject"));
    body.push_str("<cp:revision>1</cp:revision>");
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<cp:coreProperties xmlns:cp=\"http://schemas.openxmlformats.org/package/2006/metadata/core-properties\" \
xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
xmlns:dcterms=\"http://purl.org/dc/terms/\" \
xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\">{body}</cp:coreProperties>"
    )
}

fn app_props(doc: &Document) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Properties xmlns=\"http://schemas.openxmlformats.org/officeDocument/2006/extended-properties\">\
<Application>gigapdf</Application><Slides>{}</Slides><PresentationFormat>Custom</PresentationFormat>\
</Properties>",
        doc.page_count()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_recovers_the_pen_origin_of_upright_text() {
        let b = Bounds {
            x: 50.0,
            y: 197.6,
            width: 30.0,
            height: 14.4,
        };
        let f = Frame::from_bounds(&b, 12.0, 0.0, 0.0);
        assert!((f.ox - 50.0).abs() < 1e-9);
        assert!((f.oy - 200.0).abs() < 1e-9, "baseline = y + 0.2 em");
        assert!((f.w - 30.0).abs() < 1e-9);
        assert!((f.ux - 1.0).abs() < 1e-12 && f.uy.abs() < 1e-12);
    }

    #[test]
    fn frame_recovers_a_quarter_turn() {
        // 90° CCW: the em box [0,w]×[-0.2,1.0]em about the origin (100, 200)
        // becomes the box x∈[100-12, 100+2.4], y∈[200, 200+w].
        let fs = 10.0;
        let w = 40.0;
        let b = Bounds {
            x: 100.0 - fs,
            y: 200.0,
            width: 1.2 * fs,
            height: w,
        };
        let f = Frame::from_bounds(&b, fs, 90.0, 0.0);
        assert!((f.ox - 100.0).abs() < 1e-6, "origin x {}", f.ox);
        assert!((f.oy - 200.0).abs() < 1e-6, "origin y {}", f.oy);
        assert!((f.w - w).abs() < 1e-6, "advance {}", f.w);
        assert!(f.uy > 0.999, "direction is +y");
    }

    #[test]
    fn sfnt_names_prefer_windows_records() {
        // Minimal sfnt: one `name` table with a Windows family and a Mac one.
        let mut name = Vec::new();
        let family = "Probe Sans";
        let sub = "Bold";
        let utf16 =
            |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(|u| u.to_be_bytes()).collect() };
        let f_w = utf16(family);
        let s_w = utf16(sub);
        let records: Vec<(u16, u16, u16, u16, Vec<u8>)> = vec![
            (1, 0, 0, 1, family.as_bytes().to_vec()),
            (1, 0, 0, 2, sub.as_bytes().to_vec()),
            (3, 1, 0x409, 1, f_w.clone()),
            (3, 1, 0x409, 2, s_w.clone()),
        ];
        let count = records.len() as u16;
        let storage = 6 + records.len() * 12;
        name.extend_from_slice(&0u16.to_be_bytes()); // format 0
        name.extend_from_slice(&count.to_be_bytes());
        name.extend_from_slice(&(storage as u16).to_be_bytes());
        let mut off = 0u16;
        let mut strings = Vec::new();
        for (platform, encoding, language, id, bytes) in &records {
            name.extend_from_slice(&platform.to_be_bytes());
            name.extend_from_slice(&encoding.to_be_bytes());
            name.extend_from_slice(&language.to_be_bytes());
            name.extend_from_slice(&id.to_be_bytes());
            name.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
            name.extend_from_slice(&off.to_be_bytes());
            off += bytes.len() as u16;
            strings.extend_from_slice(bytes);
        }
        name.extend_from_slice(&strings);
        let mut font = Vec::new();
        // sfnt header: version, table count, search range, entry selector,
        // range shift (12 bytes) — then one 16-byte table record.
        font.extend_from_slice(&[0, 1, 0, 0]);
        font.extend_from_slice(&1u16.to_be_bytes());
        font.extend_from_slice(&[0, 16, 0, 0, 0, 0]);
        font.extend_from_slice(b"name");
        font.extend_from_slice(&[0; 4]);
        // One table record is 16 bytes, so the table data starts at 12 + 16.
        font.extend_from_slice(&28u32.to_be_bytes());
        font.extend_from_slice(&(name.len() as u32).to_be_bytes());
        font.extend_from_slice(&name);
        assert_eq!(
            sfnt_names(&font),
            Some((family.to_string(), sub.to_string()))
        );
    }

    #[test]
    fn deck_size_is_the_majority_page_size() {
        let plans = vec![
            PagePlan {
                rect: [0.0, 0.0, 100.0, 200.0],
                rotate: 0,
                display_w: 100.0,
                display_h: 200.0,
                scale: 1.0,
                off_x: 0.0,
                off_y: 0.0,
            },
            PagePlan {
                rect: [0.0, 0.0, 400.0, 300.0],
                rotate: 0,
                display_w: 400.0,
                display_h: 300.0,
                scale: 1.0,
                off_x: 0.0,
                off_y: 0.0,
            },
            PagePlan {
                rect: [0.0, 0.0, 400.0, 300.0],
                rotate: 0,
                display_w: 400.0,
                display_h: 300.0,
                scale: 1.0,
                off_x: 0.0,
                off_y: 0.0,
            },
        ];
        assert_eq!(deck_size(&plans), (400.0, 300.0));
    }

    #[test]
    fn rotated_page_maps_into_the_displayed_frame() {
        let mut plan = PagePlan::of(
            &Document::open(&crate::convert::reverse::txt_to_pdf("x")).unwrap(),
            1,
        );
        plan.rotate = 90;
        plan.rect = [0.0, 0.0, 400.0, 300.0];
        // A page point 40 from the left, 60 from the bottom, upright text.
        let f = Frame {
            ox: 40.0,
            oy: 60.0,
            ux: 1.0,
            uy: 0.0,
            w: 20.0,
            fs: 12.0,
        };
        let (x, y, w, h, rot) = plan.to_slide(&f);
        // Display: baseline at (60, 40), text running downwards.
        assert!(
            (x - (60.0 + 12.0)).abs() < 1e-9,
            "top is one em to the right"
        );
        assert!((y - 40.0).abs() < 1e-9);
        assert!((w - 20.0).abs() < 1e-9 && (h - 14.4).abs() < 1e-9);
        assert_eq!(rot, 5_400_000, "upright page text reads top-to-bottom");
    }
}
