//! PDF **structural reconstruction** — the re-editability crux (epic #74, Phase 2).
//!
//! A PDF page is a flat bag of positioned glyph runs and painted paths; it has
//! no notion of "paragraph", "heading", "list" or "table". This module turns
//! that flat geometry back into logical [`model`](crate::model) blocks so the
//! document can be *re-edited* (reflowed, restyled, exported) rather than only
//! pixel-pushed.
//!
//! ## Pipeline (one file per stage, each unit-testable)
//!
//! ```text
//! runs ─▶ tag_tree   (if /StructTreeRoot present: trust the author's tags)
//!        │ else ↓
//!        ├▶ lines      group runs sharing a baseline band
//!        ├▶ columns    detect vertical gutters → reading order
//!        ├▶ paragraphs merge lines on leading / indent / alignment
//!        ├▶ headings   promote short large-font paragraphs → Heading
//!        ├▶ lists      bullet / ordinal + hanging indent → List
//!        └▶ tables     ruling-line grid (+ borderless fallback) → Table
//! ```
//!
//! ## Coordinate space
//!
//! Reconstruction runs in **PDF user space** (origin bottom-left, *Y up*) — the
//! native space of [`ContentElement::bounds`](crate::content::ContentElement::bounds)
//! and [`page_vector_paths`](crate::Document::page_vector_paths). Each emitted
//! [`Block::frame`](crate::model::Block::frame) is flipped to the model's
//! **top-down points** (origin top-left) at the very end — matching
//! [`Document::convert_pages`](crate::Document) and every Office exporter — so a
//! host keeps exact placement for fidelity while the block tree stays editable.

pub mod columns;
pub mod headerfooter;
pub mod headings;
pub mod lines;
pub mod lists;
pub mod paragraphs;
pub mod tables;
pub mod tag_tree;

use crate::content::vector::{PathGradient, PathSeg, VectorPath};
use crate::content::{ContentElement, ElementKind};
use crate::convert::style::TextStyle;
use crate::model::{
    geom::Rotation, Block, BlockId, BlockKind, CharStyle, Gradient, GradientStop, ImageRef,
    RadialGradient, Rect, Shape,
};

/// A single extracted text run in **PDF user space** (origin bottom-left). This
/// is the unit every heuristic stage consumes; it bundles the geometry the
/// element walker reports with the font style recovered from the `/BaseFont`.
#[derive(Debug, Clone)]
pub struct ReconRun {
    /// Decoded text (already font-aware / `/ToUnicode`-resolved).
    pub text: String,
    /// Lower-left X of the run's bounding box, points.
    pub x: f64,
    /// Lower-left Y of the run's bounding box, points (Y increases upward).
    pub y: f64,
    /// Bounding-box width, points.
    pub w: f64,
    /// Bounding-box height ≈ glyph cap/ascent extent, points.
    pub h: f64,
    /// Effective glyph size in points (`Tf` size × CTM vertical scale).
    pub size: f64,
    /// Recovered display family + generic class + bold/italic + colour.
    pub style: TextStyle,
    /// Baseline rotation in degrees (0 for upright text).
    pub rotation: f64,
    /// Originating page text-run index, for round-tripping to the exact operator.
    pub source_index: Option<usize>,
    /// Originating position in the page's unified text/image/path element order.
    /// Unlike `source_index`, this is paint metadata, never an editing key.
    pub paint_index: Option<u32>,
    /// Whether a thin horizontal ruling line sits under the run's baseline — a
    /// drawn underline (PDF has no font underline flag). Set by
    /// [`mark_underlines`] before line grouping so it flows into every stage.
    pub underline: bool,
    /// Whether a thin horizontal ruling line crosses the run at mid-glyph — a
    /// drawn strikethrough (PDF has no font strike flag either). Set by
    /// [`mark_strikes`] before line grouping so it flows into every stage.
    pub strike: bool,
}

impl ReconRun {
    /// The run's vertical centre (used to band runs into lines).
    pub fn center_y(&self) -> f64 {
        self.y + self.h / 2.0
    }

    /// The run's top edge (PDF user space, larger Y = higher on the page).
    pub fn top(&self) -> f64 {
        self.y + self.h
    }

    /// The run's right edge.
    pub fn right(&self) -> f64 {
        self.x + self.w
    }
}

/// Whether two horizontally-adjacent runs (on the same baseline band) join into
/// one word **without** a synthesized space, given the previous run's right edge,
/// the current run's left edge, and a representative line height.
///
/// A dense form interleaves several embedded fonts **per word** (a Type1 face for
/// some glyphs, a CID face for others), so a single logical word arrives as
/// several runs (`"ENFANT"` + `"S"`). Joining every adjacent run with a space
/// shreds words (`"ENFANT S MINEUR S"`); never spacing fuses real words
/// (`"DESENFANTS"`). The decision is therefore **gap-based**, mirroring the
/// already-correct line builder in [`crate::content::group_lines`]:
///
///  - a tiny gap in a band around zero is normal intra-word kerning (a few
///    hundredths of an em) or a glyph drawn from another font butting the
///    previous one → join;
///  - a clear positive gap is a real inter-word space → don't join;
///  - a large negative gap means the run wrapped back to the left margin (a new
///    visual line inside the same baseline-row cluster) → still a boundary, don't
///    join (else a wrapped opener fuses onto the previous line's tail).
///
/// ## Threshold — expressed in **font size**, not box height
///
/// `height` is the run's bounding-**box** height, which this engine derives as
/// exactly `1.2 ×` the effective font size (`text_bounds` spans `−0.2·fs` under
/// the baseline to `+1.0·fs` above — see `crate::content`). A real space glyph
/// advances ~`0.25–0.28 em` (Times 0.25, Helvetica 0.278), while intra-word
/// kerning / split-word butts sit at `~0.02–0.05 em`. The join cut-off is set at
/// **`0.12 em` = `0.10 × height`**: above those kerning gaps, but below the
/// `0.138 em` boundaries between independently positioned double-digit months.
/// The original cut-off (`0.25 × height` = `0.30 em`) sat *above* a real space,
/// so word-positioned PDFs (each word its own `Td`/`TJ` placement — including
/// this engine's own Office→PDF output) fused into `"GaucheTabMilieuTabDroite"`.
///
/// `prev_right`/`cur_x` are PDF user-space X (points); `height` is a positive
/// representative font extent (the larger of the two runs' box heights). The
/// space glyph's *actual* width is not knowable here (this is a pure-geometry
/// helper; the font program is long gone), so the em-derived constant stands in.
pub(crate) fn runs_join(prev_right: f64, cur_x: f64, height: f64) -> bool {
    let h = height.max(1.0);
    let gap = cur_x - prev_right;
    // 0.10 × box height (= 0.12 em at the engine's fixed 1.2 box/em ratio).
    gap <= h * 0.10 && gap >= -h * 0.5
}

/// Median of a slice, robust to a few outliers in a way the mean is not. Empty
/// → `fallback`. Mutates (sorts) the input for an in-place selection.
pub(crate) fn median(values: &mut [f64], fallback: f64) -> f64 {
    if values.is_empty() {
        return fallback;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(core::cmp::Ordering::Equal));
    let mid = values.len() / 2;
    if values.len().is_multiple_of(2) {
        (values[mid - 1] + values[mid]) / 2.0
    } else {
        values[mid]
    }
}

/// The body (most common) font size across runs — the calibration baseline for
/// heading promotion and leading estimates. Returns `fallback` when empty.
pub(crate) fn body_font_size(runs: &[ReconRun], fallback: f64) -> f64 {
    // Character-weighted median: the body size is the size most of the TEXT is
    // set in, not the size most of the SHOW OPERATORS use. A letterhead/footer
    // sliced into many small 8pt runs used to out-vote the 10-11pt prose on a
    // per-run median, dragging `body` down — and then heading promotion
    // (`size >= body×1.15`) stamped the whole body text as headings.
    let mut sizes: Vec<f64> = Vec::new();
    for r in runs {
        let weight = r.text.trim().chars().count();
        for _ in 0..weight {
            sizes.push(r.size.max(1.0));
        }
    }
    median(&mut sizes, fallback)
}

/// Build the [`ReconRun`] list for a page from its **text** content elements and
/// the per-font styles. Non-text elements are dropped; whitespace-only runs are
/// folded into the adjacent run so they still separate words. Bounds are
/// required (a run with no computable box can't be placed).
///
/// Works for both the top-level element list and the **deep** one (text reached
/// through form XObjects): a `nested` element is included for layout/display but
/// gets `source_index = None`, because it doesn't address a top-level editable
/// content-stream operator (the form is shared across every placement).
///
/// **Index space** (the editor seam): a top-level run's `source_index` is its
/// ordinal **among the page's top-level text runs** — the exact index
/// [`Document::page_text_elements`](crate::Document::page_text_elements) reports
/// and [`Document::replace_text_run`](crate::Document::replace_text_run)
/// accepts. The counter therefore mirrors `page_text_elements` **verbatim**:
/// every top-level `Text` element advances it — including whitespace-only and
/// bounds-less runs that reconstruction then drops from the blocks — because
/// those are real show operators that count in the editing index space. It is
/// **not** [`ContentElement::index`] (the unified text+image+path index): every
/// interposed image or shape would shift that by one and make a block's indices
/// resolve arbitrary runs.
pub fn runs_from_elements(
    elements: &[ContentElement],
    font_styles: &std::collections::BTreeMap<String, TextStyle>,
) -> Vec<ReconRun> {
    // Ordinal of the next top-level text run — counted exactly like
    // `page_text_elements` (nested runs never advance it).
    let mut top_run = 0usize;
    let mut out: Vec<ReconRun> = Vec::new();
    for e in elements.iter().filter(|e| e.kind == ElementKind::Text) {
        // Form-XObject (nested) text is display-only — not editable by a
        // top-level run index, so it carries no source index.
        let source_index = if e.nested {
            None
        } else {
            let idx = top_run;
            top_run += 1;
            Some(idx)
        };
        let Some(b) = e.bounds else { continue };
        // A zero-area element with an explicit clip is fully invisible. Keep
        // it addressable in page_elements_deep, but never resurrect its text in
        // converted/reflowed content. Zero-width/height visible rules without a
        // clip remain eligible for reconstruction.
        if e.clip_bounds.is_some() && b.width == 0.0 && b.height == 0.0 {
            continue;
        }
        if e.label.trim().is_empty() {
            if !e.label.is_empty() {
                if let Some(previous) = out.last_mut() {
                    let height = b.height.max(previous.h).max(1.0);
                    let same_band =
                        (b.y + b.height / 2.0 - previous.center_y()).abs() <= height * 0.6;
                    let adjacent = b.x >= previous.x && b.x - previous.right() <= height * 0.5;
                    if same_band && adjacent {
                        previous.text.push_str(&e.label);
                    }
                }
            }
            continue;
        }
        let style = element_text_style(e, font_styles);
        out.push(ReconRun {
            text: e.label.clone(),
            x: b.x,
            y: b.y,
            w: b.width,
            h: b.height,
            size: e.font_size.unwrap_or(b.height).max(1.0),
            style,
            rotation: e.rotation_deg.unwrap_or(0.0),
            source_index,
            paint_index: Some(e.index as u32),
            // Set later by `mark_underlines` / `mark_strikes` from the page's
            // ruling lines.
            underline: false,
            strike: false,
        });
    }
    deduplicate_runs(out)
}

/// Remove decorative duplicate runs produced by layered text effects (shadow,
/// glow, outline copies at a different font size). Pitch decks and presentation
/// PDFs frequently paint the same string twice — once at body size and once
/// larger or smaller as a visual effect — and without deduplication both copies
/// survive into the editable model as separate paragraphs.
///
/// Two runs are considered duplicates when:
///   1. their bounding boxes overlap by more than 80 % of the smaller box area;
///   2. their decoded text is identical (after trimming);
///   3. their font sizes differ (same-size overlaps are legitimate reflows).
///
/// When a duplicate pair is found, the run whose size is closest to the page's
/// character-weighted median body size wins; the other is discarded. This keeps
/// the body copy and drops the decorative shadow/glow layer. Runs that carry no
/// `source_index` (nested form-XObject text) participate in deduplication but
/// never displace a top-level editable run.
pub(crate) fn deduplicate_runs(runs: Vec<ReconRun>) -> Vec<ReconRun> {
    if runs.len() <= 1 {
        return runs;
    }
    let body = body_font_size(&runs, 12.0);
    let mut candidates: Vec<Vec<usize>> = vec![Vec::new(); runs.len()];
    for (i, j) in duplicate_candidate_pairs(&runs) {
        candidates[i].push(j);
    }
    // Indices of runs to drop.
    let mut drop = vec![false; runs.len()];
    for i in 0..runs.len() {
        if drop[i] {
            continue;
        }
        for &j in &candidates[i] {
            if drop[j] {
                continue;
            }
            // Keep the run closer to the body size; drop the other. On a tie,
            // prefer the smaller font (shadow/glow copies are typically larger)
            // and then the top-level editable run (the one with a source_index).
            let di = (runs[i].size - body).abs();
            let dj = (runs[j].size - body).abs();
            let keep_i = if let (Some(a), Some(b)) = (runs[i].paint_index, runs[j].paint_index) {
                // Distinct source paint positions identify successive content
                // layers: the later version supersedes the one it covers.
                a > b
            } else if (di - dj).abs() < f64::EPSILON {
                if (runs[i].size - runs[j].size).abs() < f64::EPSILON {
                    runs[i].source_index.is_some() && runs[j].source_index.is_none()
                } else {
                    runs[i].size <= runs[j].size
                }
            } else {
                di <= dj
            };
            if keep_i {
                drop[j] = true;
            } else {
                drop[i] = true;
                break; // i is gone; stop comparing it.
            }
        }
    }
    runs.into_iter()
        .enumerate()
        .filter_map(|(i, r)| if drop[i] { None } else { Some(r) })
        .collect()
}

/// Whether two runs are positional+textual duplicates produced by a layered
/// text effect. See [`deduplicate_runs`] for the contract.
fn is_duplicate_run(a: &ReconRun, b: &ReconRun) -> bool {
    let ta = a.text.trim();
    let tb = b.text.trim();
    if ta.is_empty() || tb.is_empty() || ta != tb {
        return false;
    }
    // Same-size runs at the same position are legitimate (reflowed text, split
    // operators); only flag pairs whose sizes actually differ.
    if (a.size - b.size).abs() < 0.5 {
        return false;
    }
    let overlap = rect_overlap_area([a.x, a.y, a.w, a.h], [b.x, b.y, b.w, b.h]);
    let smaller = (a.w * a.h).min(b.w * b.h);
    if smaller <= 0.0 {
        return false;
    }
    overlap / smaller > 0.80
}

fn duplicate_candidate_pairs(runs: &[ReconRun]) -> Vec<(usize, usize)> {
    const CELL: f64 = 64.0;
    let mut buckets: std::collections::BTreeMap<(String, i64, i64), Vec<usize>> =
        std::collections::BTreeMap::new();
    let mut unbinned = Vec::new();
    for (index, run) in runs.iter().enumerate() {
        let text = run.text.trim();
        if text.is_empty() {
            continue;
        }
        let min_x = run.x.floor();
        let min_y = run.y.floor();
        let max_x = (run.x + run.w).floor();
        let max_y = (run.y + run.h).floor();
        if ![min_x, min_y, max_x, max_y].iter().all(|v| v.is_finite())
            || max_x - min_x > CELL * 8.0
            || max_y - min_y > CELL * 8.0
        {
            unbinned.push(index);
            continue;
        }
        let (x0, y0) = ((min_x / CELL) as i64, (min_y / CELL) as i64);
        let (x1, y1) = ((max_x / CELL) as i64, (max_y / CELL) as i64);
        for x in x0..=x1 {
            for y in y0..=y1 {
                buckets
                    .entry((text.to_string(), x, y))
                    .or_default()
                    .push(index);
            }
        }
    }

    let mut candidates: std::collections::BTreeMap<usize, std::collections::BTreeSet<usize>> =
        std::collections::BTreeMap::new();
    let mut add_pair = |a: usize, b: usize, runs: &[ReconRun]| {
        let (i, j) = if a < b { (a, b) } else { (b, a) };
        if i != j && is_duplicate_run(&runs[i], &runs[j]) {
            candidates.entry(i).or_default().insert(j);
        }
    };
    for bucket in buckets.values() {
        for (position, &i) in bucket.iter().enumerate() {
            for &j in &bucket[position + 1..] {
                add_pair(i, j, runs);
            }
        }
    }
    for &i in &unbinned {
        for j in 0..runs.len() {
            add_pair(i, j, runs);
        }
    }
    candidates
        .into_iter()
        .flat_map(|(i, js)| js.into_iter().map(move |j| (i, j)))
        .collect()
}

/// Axis-aligned rectangle overlap area (PDF user space).
fn rect_overlap_area(a: [f64; 4], b: [f64; 4]) -> f64 {
    let [ax, ay, aw, ah] = a;
    let [bx, by, bw, bh] = b;
    let x_overlap = (ax + aw).min(bx + bw) - ax.max(bx);
    let y_overlap = (ay + ah).min(by + bh) - ay.max(by);
    if x_overlap <= 0.0 || y_overlap <= 0.0 {
        0.0
    } else {
        x_overlap * y_overlap
    }
}

/// Resolve a text [`ContentElement`]'s recovered [`TextStyle`] — family,
/// generic class, bold/italic and fill colour.
///
/// Prefers the style resolved at extraction against the run's OWN scope (page
/// or form XObject): form-XObject text must be styled with the form's fonts,
/// not the page's. Rebuilds the full `TextStyle` from the raw `/BaseFont` (for
/// the generic class) overlaid with the resolved family + refined bold/italic,
/// and falls back to the page-scope table only when the run carried no resolved
/// style. Shared by [`runs_from_elements`] (heuristic path) and the tag-tree
/// walker (tagged path) so both reconstruct **the same** style for a given run.
pub(crate) fn element_text_style(
    e: &ContentElement,
    font_styles: &std::collections::BTreeMap<String, TextStyle>,
) -> TextStyle {
    let mut style = e
        .font_style
        .as_ref()
        .map(|fs| {
            let mut ts = crate::convert::style::parse_base_font(&fs.base_font);
            ts.family = fs.family.clone();
            ts.bold = fs.bold;
            ts.italic = fs.italic;
            ts
        })
        .or_else(|| e.font.as_deref().and_then(|f| font_styles.get(f)).cloned())
        .unwrap_or_default();
    style.color = e.color;
    style
}

/// A monotonically increasing [`BlockId`] source. One instance per
/// `reconstruct_model` call keeps ids unique and stable within a document.
#[derive(Debug, Default)]
pub struct IdGen(u64);

impl IdGen {
    /// Mint the next sequential [`BlockId`].
    pub fn mint(&mut self) -> BlockId {
        let id = BlockId(self.0);
        self.0 += 1;
        id
    }
}

/// Convert a recovered [`TextStyle`] into the model's [`CharStyle`] at `size_pt`.
/// `underline` is carried separately because the PDF font model has no underline
/// flag — it is recovered from drawn ruling lines (see [`mark_underlines`]).
pub(crate) fn char_style(style: &TextStyle, size_pt: f64) -> CharStyle {
    CharStyle {
        family: style.family.clone(),
        generic: style.generic,
        size_pt,
        bold: style.bold,
        font_weight: style.font_weight,
        italic: style.italic,
        underline: false,
        strike: false,
        color: style.style_color(),
        background: None,
        vertical_align: crate::model::VAlign::Baseline,
        ..Default::default()
    }
}

/// [`char_style`] for a concrete [`ReconRun`], carrying its recovered
/// `underline` and `strike` flags through. Every reconstruction stage that
/// materialises an [`InlineRun`](crate::model::InlineRun) from a run uses this so
/// a drawn underline or strikethrough reaches the editable model.
pub(crate) fn run_char_style(run: &ReconRun) -> CharStyle {
    CharStyle {
        underline: run.underline,
        strike: run.strike,
        ..char_style(&run.style, run.size)
    }
}

/// Snap a baseline angle (degrees, counter-clockwise — the convention
/// [`ReconRun::rotation`] carries from the text/CTM matrix) to a model
/// [`Rotation`]. The angle is normalised to `(-180, 180]`; values within
/// [`ROT_SNAP_EPS`] of a cardinal direction collapse to the exact first-class
/// variant (so a clean `/Rotate`-style matrix stays exact), and `270°` is
/// reported as the `-90°` the matrix actually yields. Everything else becomes
/// [`Rotation::Deg`] with the normalised angle.
///
/// Near-upright text (within the epsilon of `0°`) maps to [`Rotation::D0`], so a
/// block of ordinary horizontal runs is byte-identical to before this stage
/// existed.
pub(crate) fn rotation_from_baseline_deg(deg: f64) -> Rotation {
    if !deg.is_finite() {
        return Rotation::D0;
    }
    // Normalise to (-180, 180].
    let mut a = deg % 360.0;
    if a > 180.0 {
        a -= 360.0;
    } else if a <= -180.0 {
        a += 360.0;
    }
    let near = |target: f64| (a - target).abs() <= ROT_SNAP_EPS;
    if near(0.0) {
        Rotation::D0
    } else if near(90.0) {
        Rotation::D90
    } else if near(180.0) || near(-180.0) {
        Rotation::D180
    } else if near(-90.0) {
        // A 270° CCW baseline arrives from `atan2` as -90°; both name the same
        // direction. Report the cardinal variant the exporters understand.
        Rotation::D270
    } else {
        Rotation::Deg(a)
    }
}

/// Tolerance (degrees) for snapping a baseline angle to a cardinal direction in
/// [`rotation_from_baseline_deg`]. A clean rotation matrix yields exactly
/// `0/90/180/-90`; this small band also catches the tiny float error a scaled or
/// skewed CTM introduces, without swallowing a genuine free-form angle.
const ROT_SNAP_EPS: f64 = 0.5;

/// The dominant [`Rotation`] of a slice of runs — the orientation a block built
/// from them should carry. Blank runs (no glyphs, no meaningful orientation) are
/// ignored; the **median** baseline angle of the rest is snapped via
/// [`rotation_from_baseline_deg`].
///
/// The median makes the decision robust to a stray differently-oriented run, and
/// the snap means a block whose runs are all (near-)upright reports
/// [`Rotation::D0`] — keeping the overwhelmingly common horizontal case
/// byte-identical. An empty / all-blank slice is upright.
pub(crate) fn runs_rotation(runs: &[ReconRun]) -> Rotation {
    let mut angles: Vec<f64> = runs
        .iter()
        .filter(|r| !r.text.trim().is_empty())
        .map(|r| r.rotation)
        .collect();
    if angles.is_empty() {
        return Rotation::D0;
    }
    rotation_from_baseline_deg(median(&mut angles, 0.0))
}

/// Helper on [`TextStyle`]: the run colour as the model's `Option<[f64;3]>`
/// (black / unset stays `None`). Kept here so the model layer needn't depend on
/// the conversion style helpers.
trait StyleColor {
    fn style_color(&self) -> Option<[f64; 3]>;
}
impl StyleColor for TextStyle {
    fn style_color(&self) -> Option<[f64; 3]> {
        self.color
    }
}

/// Flip a PDF-user-space box (origin bottom-left, `y` is the *lower* edge) to a
/// model top-down [`Rect`] (origin top-left), given the page top-left corner
/// (`x0`, the MediaBox left) and the page height. Mirrors `convert_pages`.
pub(crate) fn frame_top_down(
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    x0: f64,
    y0: f64,
    page_h: f64,
) -> Rect {
    Rect::new(x - x0, page_h - (y - y0) - h, w, h)
}

/// Lower a user-space [`PathGradient`] to a model [`Gradient`]: stops carry
/// over verbatim; the axis endpoints get the same top-down transform as the
/// shape's segments and are then expressed as fractions of the segments'
/// bounding box (y-down — the exact convention [`Gradient::axis`] and the SVG
/// exporter's `pt()` mapping share), so the gradient lands where the path is
/// drawn. `angle_deg` stays populated as the DrawingML-style fallback for
/// axis-unaware consumers. A degenerate (zero-area) bbox keeps the stops with
/// an angle-only axis.
fn shape_gradient(
    pg: &PathGradient,
    segments: &[PathSeg],
    x0: f64,
    y0: f64,
    page_h: f64,
) -> Gradient {
    let stops = pg
        .stops
        .iter()
        .map(|&(pos, color)| GradientStop {
            pos,
            color,
            alpha: 1.0,
        })
        .collect();
    let to_seg = |x: f64, y: f64| (x - x0, page_h - (y - y0));
    let (ax0, ay0) = to_seg(pg.x0, pg.y0);
    let (ax1, ay1) = to_seg(pg.x1, pg.y1);
    let mut bounds: Option<(f64, f64, f64, f64)> = None;
    let mut add = |x: f64, y: f64| match &mut bounds {
        Some((min_x, min_y, max_x, max_y)) => {
            *min_x = min_x.min(x);
            *min_y = min_y.min(y);
            *max_x = max_x.max(x);
            *max_y = max_y.max(y);
        }
        None => bounds = Some((x, y, x, y)),
    };
    for seg in segments {
        match *seg {
            PathSeg::Move(x, y) | PathSeg::Line(x, y) => add(x, y),
            PathSeg::Cubic(x1, y1, x2, y2, x3, y3) => {
                add(x1, y1);
                add(x2, y2);
                add(x3, y3);
            }
            PathSeg::Close => {}
        }
    }
    if let Some(radial) = &pg.radial {
        if let Some((min_x, min_y, max_x, max_y)) = bounds {
            let (w, h) = (max_x - min_x, max_y - min_y);
            if w > 0.0 && h > 0.0 {
                let normalize = |x: f64, y: f64| {
                    let (sx, sy) = to_seg(x, y);
                    [(sx - min_x) / w, (sy - min_y) / h]
                };
                return Gradient {
                    stops,
                    angle_deg: 0.0,
                    axis: None,
                    radial: Some(RadialGradient {
                        center: normalize(radial.center[0], radial.center[1]),
                        focus: normalize(radial.focus[0], radial.focus[1]),
                        inner_radius: radial.inner_radius / ((w * w + h * h) / 2.0).sqrt(),
                        radius: radial.radius / ((w * w + h * h) / 2.0).sqrt(),
                        extend: radial.extend,
                    }),
                };
            }
        }
    }
    let (axis, angle_deg) = match bounds {
        Some((min_x, min_y, max_x, max_y)) if max_x > min_x && max_y > min_y => {
            let (w, h) = (max_x - min_x, max_y - min_y);
            // `pt()` of the SVG exporter maps (x, y) → (x - min, max_y - y):
            // fractions in that space keep gradient and path aligned whatever
            // the segment coordinate convention.
            let fx0 = (ax0 - min_x) / w;
            let fy0 = (max_y - ay0) / h;
            let fx1 = (ax1 - min_x) / w;
            let fy1 = (max_y - ay1) / h;
            let angle = (fy1 - fy0).atan2(fx1 - fx0).to_degrees().rem_euclid(360.0);
            (Some([fx0, fy0, fx1, fy1]), angle)
        }
        _ => {
            // No usable bbox: angle-only fallback (segment space is y-down, so
            // the axis direction reads directly).
            let angle = (ay1 - ay0).atan2(ax1 - ax0).to_degrees().rem_euclid(360.0);
            (None, angle)
        }
    };
    Gradient {
        stops,
        angle_deg,
        axis,
        radial: None,
    }
}

/// Whether a painted path is an **axis-aligned straight ruling line** — a thin
/// rectangle or a single horizontal/vertical `Line`. These are the table grid
/// candidates; curves, diagonals and big filled boxes are not.
pub(crate) fn ruling_orientation(vp: &VectorPath) -> Option<Ruling> {
    let b = vp.bounds?;
    // No curves allowed in a ruling line.
    if vp.segments.iter().any(|s| matches!(s, PathSeg::Cubic(..))) {
        return None;
    }
    let thin = 2.5_f64.max(vp.stroke_width * 1.5);
    if b.width <= thin && b.height >= thin * 2.0 {
        Some(Ruling::Vertical {
            x: b.x + b.width / 2.0,
            y0: b.y,
            y1: b.y + b.height,
        })
    } else if b.height <= thin && b.width >= thin * 2.0 {
        Some(Ruling::Horizontal {
            y: b.y + b.height / 2.0,
            x0: b.x,
            x1: b.x + b.width,
        })
    } else {
        None
    }
}

/// An axis-aligned ruling line (PDF user space), classified for table grids.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Ruling {
    Horizontal { y: f64, x0: f64, x1: f64 },
    Vertical { x: f64, y0: f64, y1: f64 },
}

/// Set [`ReconRun::underline`] for runs that have a thin **horizontal** ruling
/// line drawn just under their baseline, and return the set of path indices that
/// were consumed as underlines (so the caller does not also emit them as
/// [`Shape`] blocks — which would draw the underline twice).
///
/// PDF carries no font underline flag; an underline is a separately-painted thin
/// rectangle/line below the glyphs. A run's box bottom (`y`) sits **below** its
/// baseline by the font descent, while an underline sits just **under** the
/// baseline — so the rule can be a hair above the box bottom. A path counts as a
/// run's underline when it is a horizontal ruling whose `y` lands in the band
/// `[box_bottom − 0.30·h, box_bottom + 0.22·h]` (under the baseline, not as high
/// as a strikethrough at ~0.4–0.5·h) and overlaps at least 55 % of the run's
/// width. A single drawn rule may underline several adjacent runs (a whole
/// phrase), so it is not removed after the first match — but it is recorded once
/// as consumed.
pub(crate) fn mark_underlines(runs: &mut [ReconRun], vpaths: &[VectorPath]) -> Vec<usize> {
    // Candidate horizontal rules: (y, x0, x1, path index).
    let rules: Vec<(f64, f64, f64, usize)> = vpaths
        .iter()
        .filter_map(|vp| match ruling_orientation(vp) {
            Some(Ruling::Horizontal { y, x0, x1 }) => Some((y, x0, x1, vp.index)),
            _ => None,
        })
        .collect();
    if rules.is_empty() {
        return Vec::new();
    }

    let mut consumed = std::collections::BTreeSet::new();
    for run in runs.iter_mut() {
        if run.text.trim().is_empty() || run.w <= 0.0 {
            continue;
        }
        // Band around the run box bottom (`y`): a little below, up to ~0.22·h
        // above (the baseline sits above the box bottom by the descent; an
        // underline rides just under the baseline). Stays clear of a
        // strikethrough, which sits near mid-glyph (~0.4–0.5·h above the bottom).
        let bottom = run.y;
        let lo = bottom - run.h * 0.30;
        let hi = bottom + run.h * 0.22;
        let run_x0 = run.x;
        let run_x1 = run.x + run.w;
        for &(ry, rx0, rx1, idx) in &rules {
            if ry < lo || ry > hi {
                continue;
            }
            let overlap = (run_x1.min(rx1) - run_x0.max(rx0)).max(0.0);
            if overlap >= run.w * 0.55 {
                run.underline = true;
                consumed.insert(idx);
                break;
            }
        }
    }
    consumed.into_iter().collect()
}

/// Set [`ReconRun::strike`] for runs crossed by a thin **horizontal** ruling line
/// at **mid-glyph**, and return the path indices consumed as strikethroughs (so
/// the caller does not also emit them as [`Shape`] blocks, nor read them as table
/// grid edges — the same hygiene [`mark_underlines`] applies).
///
/// This is the underline detector applied one band higher. An underline rides
/// just under the baseline (`[box_bottom − 0.30·h, box_bottom + 0.22·h]`); a
/// strikethrough sits across the centre of the glyph body, well above the
/// baseline — so the rule's `y` must land in `[box_bottom + 0.35·h, box_bottom +
/// 0.58·h]`. The `0.35·h` floor leaves a clear gap above the underline band's
/// `0.22·h` ceiling, so a single rule is never read as both. As with underlines,
/// a path must overlap ≥ 55 % of the run's width, and one drawn rule may strike
/// several adjacent runs (a whole phrase) yet is recorded once as consumed.
pub(crate) fn mark_strikes(runs: &mut [ReconRun], vpaths: &[VectorPath]) -> Vec<usize> {
    // Candidate horizontal rules: (y, x0, x1, path index).
    let rules: Vec<(f64, f64, f64, usize)> = vpaths
        .iter()
        .filter_map(|vp| match ruling_orientation(vp) {
            Some(Ruling::Horizontal { y, x0, x1 }) => Some((y, x0, x1, vp.index)),
            _ => None,
        })
        .collect();
    if rules.is_empty() {
        return Vec::new();
    }

    let mut consumed = std::collections::BTreeSet::new();
    for run in runs.iter_mut() {
        if run.text.trim().is_empty() || run.w <= 0.0 {
            continue;
        }
        // Mid-glyph band, measured up from the run box bottom (`y`). Clear of the
        // underline band (which tops out at +0.22·h) so no rule is double-claimed.
        let bottom = run.y;
        let lo = bottom + run.h * 0.35;
        let hi = bottom + run.h * 0.58;
        let run_x0 = run.x;
        let run_x1 = run.x + run.w;
        for &(ry, rx0, rx1, idx) in &rules {
            if ry < lo || ry > hi {
                continue;
            }
            let overlap = (run_x1.min(rx1) - run_x0.max(rx0)).max(0.0);
            if overlap >= run.w * 0.55 {
                run.strike = true;
                consumed.insert(idx);
                break;
            }
        }
    }
    consumed.into_iter().collect()
}

/// Classify one painted path as a paragraph-decoration candidate (fix: CERFA
/// encadrés) — an axis-aligned rectangle, or a thin ruling line (one border
/// side). Anything else (curves, free-form polygons) is `None`: it can only be
/// an ordinary [`Shape`]. Paint with an effective alpha under 0.5 is treated as
/// unpainted (a glass highlight is not a frame).
fn page_decor_of(vp: &VectorPath) -> Option<paragraphs::DecorShape> {
    use paragraphs::DecorShape;
    let b = vp.bounds?;
    if vp.segments.iter().any(|s| matches!(s, PathSeg::Cubic(..))) {
        return None;
    }
    let fill = vp.fill.filter(|_| vp.fill_alpha >= 0.5);
    let stroke = vp.stroke.filter(|_| vp.stroke_alpha >= 0.5);
    // Thin bars/lines are border-side candidates, whatever paints them (a
    // "line" is often a hair-thin filled rect).
    match ruling_orientation(vp) {
        Some(Ruling::Horizontal { y, x0, x1 }) => {
            let color = stroke.or(fill)?;
            let width = if stroke.is_some() {
                vp.stroke_width.max(0.5)
            } else {
                b.height.max(0.5)
            };
            return Some(DecorShape::HRule {
                y,
                x0,
                x1,
                color,
                width,
            });
        }
        Some(Ruling::Vertical { x, y0, y1 }) => {
            let color = stroke.or(fill)?;
            let width = if stroke.is_some() {
                vp.stroke_width.max(0.5)
            } else {
                b.width.max(0.5)
            };
            return Some(DecorShape::VRule {
                x,
                y0,
                y1,
                color,
                width,
            });
        }
        None => {}
    }
    // An axis-aligned rectangle: every path point sits on a corner of the
    // bounds (a rect path has no other points), and the box has real extent in
    // both dimensions (thin bars were handled above).
    if fill.is_none() && stroke.is_none() {
        return None;
    }
    let (x0, y0, x1, y1) = (b.x, b.y, b.x + b.width, b.y + b.height);
    let eps = 0.75_f64;
    let on_corner = |px: f64, py: f64| {
        ((px - x0).abs() <= eps || (px - x1).abs() <= eps)
            && ((py - y0).abs() <= eps || (py - y1).abs() <= eps)
    };
    let mut corners = 0usize;
    for seg in &vp.segments {
        match *seg {
            PathSeg::Move(px, py) | PathSeg::Line(px, py) => {
                if !on_corner(px, py) {
                    return None;
                }
                corners += 1;
            }
            PathSeg::Close => {}
            PathSeg::Cubic(..) => return None,
        }
    }
    (corners >= 4 && b.width > 2.5 && b.height > 2.5).then_some(DecorShape::Box {
        x0,
        y0,
        x1,
        y1,
        fill,
        stroke,
        stroke_width: vp.stroke_width,
    })
}

/// Assemble all logical blocks for one page from its text runs, painted paths
/// and images. The reading order is column-major (left band first, top→bottom
/// within a band); each block keeps `frame = Some(rect)` for fidelity. Non-rule
/// shapes pass through as [`Shape`] blocks and images as [`Image`] blocks.
///
/// `geom` is `(x0, y0, page_w, page_h)`: the MediaBox origin and the page size
/// in points. `links` are the page's hyperlinks (PDF user space), used to wrap
/// covered prose runs in [`Inline::Link`](crate::model::Inline::Link).
/// `tag_blocks`, when `Some`, is the already-built block list from a
/// `/StructTreeRoot` walk and is used verbatim (the author tagged the document).
#[allow(clippy::too_many_arguments)]
pub fn reconstruct_page(
    mut text_runs: Vec<ReconRun>,
    vpaths: &[VectorPath],
    image_refs: &[PlacedImageRef],
    geom: (f64, f64, f64, f64),
    ids: &mut IdGen,
    links: &[ParaLink],
    tag_blocks: Option<Vec<Block>>,
) -> Vec<Block> {
    let (x0, y0, _page_w, page_h) = geom;
    if let Some(blocks) = tag_blocks {
        return blocks;
    }

    // An opaque image painted later completely hides an earlier run it covers.
    // Drop only that occluded text, before lines merge old and final layers;
    // otherwise the merged block would inherit the older paint key and the
    // image would also cover the final text during keyed HTML export.
    text_runs.retain(|run| {
        !image_refs.iter().any(|image| {
            let painted_later = match (image.paint_index, run.paint_index) {
                (Some(image_index), Some(run_index)) => image_index > run_index,
                _ => false,
            };
            painted_later
                && image.opaque
                && image.x <= run.x + 0.05
                && image.y <= run.y + 0.05
                && image.x + image.w >= run.right() - 0.05
                && image.y + image.h >= run.top() - 0.05
        })
    });

    // 0. Recover drawn text decorations: flag runs sitting above a thin horizontal
    //    rule (underline) or crossed by one at mid-glyph (strikethrough), and
    //    collect those rules' path indices. They must neither be re-emitted as
    //    shapes (double-drawing the decoration) nor read as table grid edges
    //    (phantom rows/columns), so both sets feed the one `consumed_rule_paths`.
    let mut consumed_rule_paths: std::collections::BTreeSet<usize> =
        mark_underlines(&mut text_runs, vpaths)
            .into_iter()
            .collect();
    consumed_rule_paths.extend(mark_strikes(&mut text_runs, vpaths));

    // 1. Lines, then 2. reading-order columns over those lines. The same column
    //    layout also ranks non-line placeables (shapes, images) so they slot into
    //    the reading order by region/column/Y instead of trailing all the text.
    let lines = lines::group_into_lines(&text_runs);
    let (reading_lines, line_origins) = lines::split_horizontal_segments(&lines);
    let body = body_font_size(&text_runs, 12.0);
    // Cluster the distinct heading-candidate sizes present on the page once, so
    // heading promotion maps the document's real size hierarchy to stable,
    // monotonic levels (H1, H2, …) instead of fixed global ratio buckets.
    let heading_levels = headings::HeadingLevels::from_lines(&reading_lines, body);
    let layout = columns::column_layout(&reading_lines);
    let order = layout.order_lines(&reading_lines);

    let mut blocks: Vec<Block> = Vec::new();
    let mut emitted_table_starts = std::collections::BTreeSet::new();

    // Ruling-line tables first, so the lines they cover are not also emitted as
    // prose. A table consumes the line indices that fall inside its grid.
    let table_plan = tables::plan_tables(&lines, vpaths, &consumed_rule_paths);

    // Paragraph border/background candidates (drawn encadrés): every rect/rule
    // path not owned by a table grid nor consumed as an underline/strike rule.
    // A candidate a paragraph actually claims lands in `claimed_decor` and is
    // dropped from the standalone-shape pass below — the decoration is carried
    // by the paragraph's style, never drawn twice.
    let decors: Vec<paragraphs::PageDecor> = vpaths
        .iter()
        .filter(|vp| !table_plan.uses_path(vp.index) && !consumed_rule_paths.contains(&vp.index))
        .filter_map(|vp| {
            Some(paragraphs::PageDecor {
                index: vp.index,
                shape: page_decor_of(vp)?,
            })
        })
        .collect();
    let mut claimed_decor: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();

    for &reading_idx in &order {
        let source_idx = line_origins[reading_idx];
        if let Some(tbl) = table_plan.take_if_starts_at(source_idx) {
            if emitted_table_starts.insert(source_idx) {
                // Build the Table block from its covered lines.
                if let Some(block) = tables::build_table(&tbl, &lines, ids, |x, y, w, h| {
                    frame_top_down(x, y, w, h, x0, y0, page_h)
                }) {
                    blocks.push(block);
                }
            }
            continue;
        }
        if table_plan.is_consumed(source_idx) {
            continue;
        }
        // Not in a table → paragraph / heading / list, decided over the
        // contiguous run of unconsumed lines this one begins. To keep the
        // walk simple we collect groups lazily in `flush_text` below.
        blocks.push(make_pending(reading_idx));
    }

    let mut paint_breaks: Vec<u32> = image_refs
        .iter()
        .filter_map(|image| image.paint_index)
        .collect();
    paint_breaks.sort_unstable();
    paint_breaks.dedup();

    // Resolve the pending text-line placeholders into paragraphs/headings/lists.
    // The page's MediaBox left (`x0`) anchors recovered left-indents; `links`
    // flow down so covered prose runs become `Inline::Link`.
    let blocks = resolve_text_blocks(
        blocks,
        &reading_lines,
        body,
        &heading_levels,
        x0,
        links,
        &decors,
        &mut claimed_decor,
        &paint_breaks,
        ids,
        |x, y, w, h| frame_top_down(x, y, w, h, x0, y0, page_h),
    );

    let mut out = blocks;

    // Non-ruling shapes pass through (filled boxes, diagonals, curves…), and any
    // ruling line not consumed by a table also survives as a shape so nothing is
    // silently dropped. Two artifact families are excluded:
    //  * a path that paints NOTHING (no fill, no stroke — the typical `re W n`
    //    clip rectangle a converter leaves around the page) is invisible by
    //    definition and must not become a block;
    //  * an UNSTROKED WHITE fill covering (nearly) the whole page is the
    //    base coat our own Office→PDF renderer paints, not content. Restrict
    //    this filter to white: a dark/coloured full-page fill is the actual
    //    design background and must survive reconstruction.
    let (_, _, page_w_geom, _) = geom;
    let page_background = |vp: &VectorPath| -> bool {
        vp.stroke.is_none()
            && vp.fill_gradient.is_none()
            && vp
                .fill
                .is_some_and(|rgb| rgb.iter().all(|c| *c >= 1.0 - 1e-6))
            && vp
                .bounds
                .is_some_and(|b| b.width >= page_w_geom * 0.9 && b.height >= page_h * 0.9)
    };
    for vp in vpaths {
        let fill_visible = vp.fill.is_some() && vp.fill_alpha > 0.0;
        let stroke_visible = vp.stroke.is_some() && vp.stroke_alpha > 0.0;
        if (!fill_visible && !stroke_visible)
            || page_background(vp)
            || table_plan.uses_path(vp.index)
            || consumed_rule_paths.contains(&vp.index)
            || claimed_decor.contains(&vp.index)
        {
            continue;
        }
        let Some(b) = vp.bounds else { continue };
        let segments: Vec<PathSeg> = vp
            .segments
            .iter()
            .map(|seg| match *seg {
                PathSeg::Move(x, y) => PathSeg::Move(x - x0, page_h - (y - y0)),
                PathSeg::Line(x, y) => PathSeg::Line(x - x0, page_h - (y - y0)),
                PathSeg::Cubic(a, bb, c, d, e, f) => PathSeg::Cubic(
                    a - x0,
                    page_h - (bb - y0),
                    c - x0,
                    page_h - (d - y0),
                    e - x0,
                    page_h - (f - y0),
                ),
                PathSeg::Close => PathSeg::Close,
            })
            .collect();
        out.push(Block {
            id: ids.mint(),
            frame: Some(frame_top_down(b.x, b.y, b.width, b.height, x0, y0, page_h)),
            rotation: Rotation::D0,
            paint_order: Some(vp.index as u32),
            kind: BlockKind::Shape(Shape {
                fill_gradient: vp
                    .fill_gradient
                    .as_ref()
                    .map(|pg| shape_gradient(pg, &segments, x0, y0, page_h)),
                segments,
                fill: vp.fill,
                stroke: vp.stroke,
                stroke_width: vp.stroke_width,
                dash: vp.dash.clone(),
                dash_phase: (vp.dash_phase != 0.0).then_some(vp.dash_phase),
                line_cap: (vp.line_cap != "butt").then(|| vp.line_cap.clone()),
                line_join: (vp.line_join != "miter").then(|| vp.line_join.clone()),
                miter_limit: (vp.miter_limit != 10.0).then_some(vp.miter_limit),
                fill_alpha: (vp.fill_alpha != 1.0).then_some(vp.fill_alpha),
                stroke_alpha: (vp.stroke_alpha != 1.0).then_some(vp.stroke_alpha),
                ..Default::default()
            }),
        });
    }

    // Images pass through as Image blocks (resource key handed by the caller).
    // Before each image is emitted, a short caption paragraph sitting directly
    // above or below it — same width, opening with a "Figure"/"Table"/… cue — is
    // lifted into the image's `alt` and removed from the prose, so a figure and
    // its legend reunite as one editable unit (the model has no separate caption
    // field). Conservative: no association without a clear cue.
    for img in image_refs {
        let frame = frame_top_down(img.x, img.y, img.w, img.h, x0, y0, page_h);
        let alt = take_caption_for(&mut out, &frame);
        out.push(Block {
            id: ids.mint(),
            frame: Some(frame),
            rotation: Rotation::D0,
            paint_order: img.paint_index,
            kind: BlockKind::Image(ImageRef {
                resource: img.resource,
                alt,
                ..Default::default()
            }),
        });
    }

    // Interleave shapes/images into the reading order. Text and table blocks are
    // already in reading order, so their ranks are monotonic; a *stable* sort by
    // the column-aware rank keeps them in place while slotting each shape/image at
    // its region/column/Y. Single-column pages keep their text order (band is
    // always 0) and simply gain top→bottom placement of figures.
    interleave_by_reading_order(&mut out, &layout, x0, y0, page_h);
    // A retained full-page fill is a paint background, not reading-order
    // content. Keep it behind every text/image even when a full-bleed image's
    // fractional overscan gives that image a slightly earlier geometric rank.
    out.sort_by_key(|block| {
        let is_page_fill = matches!(&block.kind, BlockKind::Shape(shape)
            if shape.stroke.is_none()
                && (shape.fill.is_some() || shape.fill_gradient.is_some()))
            && block
                .frame
                .is_some_and(|f| f.w >= page_w_geom * 0.9 && f.h >= page_h * 0.9);
        !is_page_fill
    });

    out
}

/// Stable-sort `blocks` (model **top-down** frames) into the page's reading order
/// using `layout`. Each block's PDF-user-space `(centre_x, top)` is recovered
/// from its top-down frame to query [`ColumnLayout::rank`]; a frameless block
/// (none in practice post-resolution) sorts last so nothing is dropped.
fn interleave_by_reading_order(
    blocks: &mut [Block],
    layout: &columns::ColumnLayout,
    x0: f64,
    y0: f64,
    page_h: f64,
) {
    // Top-down frame → PDF-user-space rank key. `frame_top_down` maps a PDF box
    // (lower-left `y`, height `h`) to top-down `y' = page_h - (y - y0) - h`; invert
    // for the PDF top edge `y + h = page_h - y' + y0`, and `centre_x = x' + x0 +
    // w/2`.
    let key = |b: &Block| match b.frame {
        Some(f) => {
            let center_x = f.x + x0 + f.w / 2.0;
            let top = page_h - f.y + y0;
            (0u8, layout.rank(center_x, top))
        }
        // Frameless: trail (group `1` sorts after every framed block).
        None => (1u8, layout.rank(f64::INFINITY, f64::NEG_INFINITY)),
    };
    blocks.sort_by_key(key);
}

/// Find a caption paragraph for an image at `image_frame` (model **top-down**
/// points), remove it from `blocks`, and return its text. A candidate must be a
/// plain [`Paragraph`], lie immediately above or below the image (vertical gap
/// ≤ `CAPTION_MAX_GAP_PT`), span roughly the image's width
/// (`CAPTION_WIDTH_TOL`), and open with a caption cue
/// (`Figure`/`Fig.`/`Table`/`Tableau`/`Image`/`Illustration`). Returns `None`
/// when nothing qualifies — no figure ever loses an unrelated paragraph.
fn take_caption_for(blocks: &mut Vec<Block>, image_frame: &Rect) -> Option<String> {
    let img_top = image_frame.y;
    let img_bottom = image_frame.y + image_frame.h;
    let img_cx = image_frame.x + image_frame.w / 2.0;

    let mut best: Option<(usize, f64)> = None; // (index, vertical gap)
    for (i, b) in blocks.iter().enumerate() {
        let BlockKind::Paragraph(para) = &b.kind else {
            continue;
        };
        let Some(frame) = b.frame else { continue };
        let text = paragraph_text(para);
        if !is_caption_text(&text) {
            continue;
        }
        // Width must be comparable to the image (a caption hugs its figure, not a
        // full-measure body paragraph that merely happens to start with "Table").
        if image_frame.w <= 0.0 {
            continue;
        }
        let width_ratio = frame.w / image_frame.w;
        if !(CAPTION_WIDTH_TOL.0..=CAPTION_WIDTH_TOL.1).contains(&width_ratio) {
            continue;
        }
        // Horizontal overlap with the image (centre within the image span) guards
        // against a same-width caption belonging to a neighbouring column.
        if img_cx < frame.x - 1.0 || img_cx > frame.x + frame.w + 1.0 {
            continue;
        }
        let para_top = frame.y;
        let para_bottom = frame.y + frame.h;
        // Gap to the nearest edge: caption directly below (para_top under image
        // bottom) or directly above (para_bottom over image top).
        let gap = if para_top >= img_bottom - 1.0 {
            para_top - img_bottom
        } else if para_bottom <= img_top + 1.0 {
            img_top - para_bottom
        } else {
            continue; // overlaps the image vertically → not a caption band
        };
        if gap > CAPTION_MAX_GAP_PT {
            continue;
        }
        if best.is_none_or(|(_, g)| gap < g) {
            best = Some((i, gap));
        }
    }

    let (idx, _) = best?;
    let block = blocks.remove(idx);
    let BlockKind::Paragraph(para) = block.kind else {
        return None;
    };
    Some(paragraph_text(&para))
}

/// Maximum vertical gap (points) between an image edge and its caption.
const CAPTION_MAX_GAP_PT: f64 = 24.0;

/// Allowed caption-to-image width ratio band: a caption may be a touch narrower
/// or wider than the image it labels, but not a full-measure body paragraph.
const CAPTION_WIDTH_TOL: (f64, f64) = (0.5, 1.5);

/// Whether `text` opens with a figure/table caption cue (case-insensitive,
/// leading whitespace ignored). Matches `Figure`, `Fig.`, `Table`, `Tableau`,
/// `Image`, `Illustration` — the conservative set of unambiguous legend leads.
fn is_caption_text(text: &str) -> bool {
    let t = text.trim_start();
    if t.is_empty() {
        return false;
    }
    const CUES: [&str; 6] = [
        "figure",
        "fig.",
        "table",
        "tableau",
        "image",
        "illustration",
    ];
    let lower = t.to_ascii_lowercase();
    CUES.iter().any(|cue| {
        lower.strip_prefix(cue).is_some_and(|rest| {
            // A real cue is followed by a separator or number, not more letters
            // ("imagery"/"tabletop" must not match).
            rest.chars().next().is_none_or(|c| !c.is_ascii_alphabetic())
        })
    })
}

/// The display title of a [`Heading`](crate::model::Heading): its paragraph's
/// flattened text. Used by [`reconstruct_model`](crate::Document::reconstruct_model)'s
/// heading-based outline fallback.
pub fn heading_title(heading: &crate::model::Heading) -> String {
    paragraph_text(&heading.para)
}

/// Flatten a paragraph's inline runs (text + link text) into a single string,
/// joining successive runs and rendering line breaks as spaces.
fn paragraph_text(para: &crate::model::Paragraph) -> String {
    use crate::model::Inline;
    let mut s = String::new();
    for inline in &para.runs {
        match inline {
            Inline::Run(run) => s.push_str(&run.text),
            Inline::LineBreak => s.push(' '),
            Inline::Link { children, .. } => {
                for c in children {
                    if let Inline::Run(run) = c {
                        s.push_str(&run.text);
                    }
                }
            }
            Inline::Image(_) => {}
            Inline::CommentRef { .. } => {}
            // A note anchor carries no text (the body lives in
            // `Document::footnotes`), so it contributes nothing to a title.
            Inline::FootnoteRef { .. } => {}
        }
    }
    s.trim().to_string()
}

/// One flat outline entry to fold into a tree: a label, its nesting `level`
/// (`0` = top), and a zero-based destination page. The source's reading-order
/// sequence + `level` fully determines the parent/child shape.
#[derive(Debug, Clone)]
pub struct FlatOutline {
    pub title: String,
    pub level: usize,
    pub page: usize,
}

/// Fold a pre-order, `level`-tagged flat outline into the model's nested
/// [`OutlineNode`](crate::model::OutlineNode) tree.
///
/// This is the shared assembler for both outline sources in
/// [`reconstruct_model`](crate::Document::reconstruct_model): the PDF's own
/// `/Outlines` (preferred) and, as a fallback, detected document headings. A
/// node attaches under the nearest preceding node of a strictly lower level; a
/// level that jumps ahead (e.g. a stray `h3` with no `h2`) attaches at the
/// deepest currently-open level rather than being dropped, so no entry is lost.
pub fn fold_outline(flat: &[FlatOutline]) -> Vec<crate::model::OutlineNode> {
    use crate::model::OutlineNode;

    let mut roots: Vec<OutlineNode> = Vec::new();
    // Path of indices from each root down to the current insertion point, one
    // entry per open level. `stack[k]` locates the level-`k` ancestor.
    let mut stack: Vec<usize> = Vec::new();

    for item in flat {
        let node = OutlineNode {
            title: item.title.clone(),
            page: item.page,
            children: Vec::new(),
        };
        // Trim the open path so the new node hangs under a strictly shallower
        // ancestor (clamped: a deeper jump than the path can't open extra levels).
        let depth = item.level.min(stack.len());
        stack.truncate(depth);

        // Walk to the children list the node belongs in, following the path.
        let siblings = walk_to_children(&mut roots, &stack);
        siblings.push(node);
        stack.push(siblings.len() - 1);
    }
    roots
}

/// Follow `path` (a chain of child indices from the roots) to the children list
/// a new node should join. `path` is always well-formed by construction in
/// [`fold_outline`] (each index was the freshly-pushed last child of its level),
/// so every `idx` indexes a node that exists.
fn walk_to_children<'a>(
    roots: &'a mut Vec<crate::model::OutlineNode>,
    path: &[usize],
) -> &'a mut Vec<crate::model::OutlineNode> {
    let mut level = roots;
    for &idx in path {
        // `idx` is guaranteed in-range (it indexes a node pushed earlier at this
        // level); descend into its children. The unconditional reassignment keeps
        // the borrow checker happy where a conditional `break` would not.
        level = &mut level[idx].children;
    }
    level
}

/// A placed image, in PDF user space, keyed by its resource hash in the
/// document's [`ResourceTable`](crate::model::ResourceTable).
#[derive(Debug, Clone, Copy)]
pub struct PlacedImageRef {
    pub resource: u64,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    /// Unified content-stream element index of the image draw.
    pub paint_index: Option<u32>,
    /// Whether the image is fully opaque, including its constant graphics alpha.
    pub opaque: bool,
}

/// A page hyperlink mapped into the editable model: the destination plus the
/// clickable rectangle `[x0, y0, x1, y1]` in **PDF user space** (origin
/// bottom-left, same space as [`ReconRun`]). Built by the caller from
/// [`Document::page_links`](crate::Document::page_links) and matched against run
/// boxes during reconstruction so each covered run becomes an
/// [`Inline::Link`](crate::model::Inline::Link).
#[derive(Debug, Clone)]
pub struct ParaLink {
    pub target: crate::model::LinkTarget,
    pub rect: [f64; 4],
}

// ── pending text-line placeholder plumbing ──────────────────────────────────
//
// `reconstruct_page` walks the reading order once, deciding table vs text per
// line. For text lines it pushes a placeholder Block carrying just the line
// index; a second pass groups *contiguous* placeholders and lowers each group
// through paragraphs→headings→lists. Encoding the index in the BlockId of an
// otherwise-empty Paragraph keeps the first pass allocation-free and order-true.

fn make_pending(line_idx: usize) -> Block {
    Block {
        id: BlockId(PENDING_TAG | line_idx as u64),
        ..Block::default()
    }
}

/// High bit marks a placeholder; the low bits carry the source line index.
const PENDING_TAG: u64 = 1 << 63;

fn pending_line(block: &Block) -> Option<usize> {
    let raw = block.id.0;
    (raw & PENDING_TAG != 0).then_some((raw & !PENDING_TAG) as usize)
}

/// Split lines into successive paint layers delimited by image draw indices.
/// A line can mix old and final text; each resulting line keeps only the runs
/// from one layer and recomputes their union bounds.
fn split_lines_by_paint_layer(
    group: &[&lines::ReconLine],
    paint_breaks: &[u32],
) -> Vec<Vec<lines::ReconLine>> {
    use std::collections::BTreeMap;
    let mut layers: BTreeMap<usize, Vec<lines::ReconLine>> = BTreeMap::new();
    for line in group {
        let mut by_layer: BTreeMap<usize, Vec<ReconRun>> = BTreeMap::new();
        for run in &line.runs {
            let paint_index = run.paint_index.unwrap_or(0);
            let layer = paint_breaks.partition_point(|&index| index < paint_index);
            by_layer.entry(layer).or_default().push(run.clone());
        }
        for (layer, runs) in by_layer {
            let x = runs.iter().map(|run| run.x).fold(f64::INFINITY, f64::min);
            let y = runs.iter().map(|run| run.y).fold(f64::INFINITY, f64::min);
            let right = runs
                .iter()
                .map(ReconRun::right)
                .fold(f64::NEG_INFINITY, f64::max);
            let top = runs
                .iter()
                .map(ReconRun::top)
                .fold(f64::NEG_INFINITY, f64::max);
            layers.entry(layer).or_default().push(lines::ReconLine {
                runs,
                x,
                y,
                w: right - x,
                h: top - y,
            });
        }
    }
    layers.into_values().collect()
}

/// Replace runs of pending placeholders with real paragraph/heading/list blocks,
/// preserving the interleaving with already-built (table/shape) blocks.
/// `page_left` is the MediaBox left (PDF user space) and `links` the page's
/// hyperlinks; both flow into each prose paragraph's [`paragraphs::ParaContext`].
/// `decors` are the page's border/background candidates; the indices of the
/// paths a paragraph claims are accumulated into `claimed_decor` so the caller
/// drops them from the standalone-shape pass.
#[allow(clippy::too_many_arguments)]
fn resolve_text_blocks(
    blocks: Vec<Block>,
    lines: &[lines::ReconLine],
    body: f64,
    heading_levels: &headings::HeadingLevels,
    page_left: f64,
    links: &[ParaLink],
    decors: &[paragraphs::PageDecor],
    claimed_decor: &mut std::collections::BTreeSet<usize>,
    paint_breaks: &[u32],
    ids: &mut IdGen,
    to_frame: impl Fn(f64, f64, f64, f64) -> Rect + Copy,
) -> Vec<Block> {
    let mut out: Vec<Block> = Vec::with_capacity(blocks.len());
    let mut pending: Vec<usize> = Vec::new();

    // Document/page leading: the robust median step across all the page's lines,
    // used as the per-group fallback when a group is too short to measure its own
    // (a single-line group). See [`paragraphs::document_leading`] (gap #75 #9).
    let all_lines: Vec<&lines::ReconLine> = lines.iter().collect();
    let doc_leading = paragraphs::document_leading(&all_lines, body);
    // The PAGE's text zone (min/max line edge across every text line): the
    // reference frame for the page-position alignment fallback — an isolated
    // one-liner (title/date/signature) forms its own group, so only the
    // page-wide zone can reveal that it is centred or right-hugging.
    let content_left = all_lines
        .iter()
        .map(|l| l.left())
        .fold(f64::INFINITY, f64::min);
    let content_right = all_lines
        .iter()
        .map(|l| l.right())
        .fold(f64::NEG_INFINITY, f64::max);

    let flush = |pending: &mut Vec<usize>,
                 out: &mut Vec<Block>,
                 claimed: &mut std::collections::BTreeSet<usize>,
                 ids: &mut IdGen| {
        if pending.is_empty() {
            return;
        }
        let group: Vec<&lines::ReconLine> = pending.iter().map(|&i| &lines[i]).collect();
        for layered in split_lines_by_paint_layer(&group, paint_breaks) {
            let layer_lines: Vec<&lines::ReconLine> = layered.iter().collect();
            let text_blocks = lower_text_group(
                &layer_lines,
                body,
                heading_levels,
                page_left,
                (content_left, content_right),
                links,
                decors,
                claimed,
                doc_leading,
                ids,
                to_frame,
            );
            out.extend(text_blocks);
        }
        pending.clear();
    };

    for block in blocks {
        if let Some(line_idx) = pending_line(&block) {
            pending.push(line_idx);
        } else {
            flush(&mut pending, &mut out, claimed_decor, ids);
            out.push(block);
        }
    }
    flush(&mut pending, &mut out, claimed_decor, ids);
    out
}

/// A text block's paint key is the earliest paint index across its runs.
fn lines_paint_order(lines: &[&lines::ReconLine]) -> Option<u32> {
    lines
        .iter()
        .flat_map(|line| line.runs.iter())
        .filter_map(|run| run.paint_index)
        .min()
}

/// Lower a contiguous group of text lines (already in reading order) to blocks:
/// paragraphs (with recovered spacing/indents, border/background decorations
/// and link-wrapped runs), with headings and lists promoted out of them.
#[allow(clippy::too_many_arguments)]
fn lower_text_group(
    group: &[&lines::ReconLine],
    body: f64,
    heading_levels: &headings::HeadingLevels,
    page_left: f64,
    // `(content_left, content_right)` — the PAGE's text zone, threaded into
    // every ParaContext for the page-position alignment fallback.
    content_zone: (f64, f64),
    links: &[ParaLink],
    decors: &[paragraphs::PageDecor],
    claimed_decor: &mut std::collections::BTreeSet<usize>,
    doc_leading: f64,
    ids: &mut IdGen,
    to_frame: impl Fn(f64, f64, f64, f64) -> Rect + Copy,
) -> Vec<Block> {
    // First carve out lists (consecutive bullet/ordinal lines), then turn the
    // remaining line spans into paragraphs and promote headings.
    let segments = lists::split_lists(group);
    let mut out = Vec::new();
    for seg in segments {
        match seg {
            lists::Segment::List(lines) => {
                if let Some(mut block) = lists::build_list(&lines, body, ids, to_frame) {
                    block.paint_order = lines_paint_order(&lines);
                    out.push(block);
                }
            }
            lists::Segment::Prose(lines) => {
                // Group-wide geometry calibrates each paragraph's recovered
                // spacing: one leading and one body-left for the whole prose run.
                let leading = paragraphs::group_leading(&lines, body, doc_leading);
                let group_left = paragraphs::group_left(&lines);
                // The group's right margin closes the body measure for the
                // wrap-vs-deliberate line-break classification (soft_breaks).
                let group_right = paragraphs::group_right(&lines);
                let mut prev_bottom: Option<f64> = None;
                // The REAL page-wide leading flows into the split so a short
                // group (2 lines) is judged against what the page actually
                // uses, never against its own single — possibly huge — step.
                let paras = paragraphs::split_paragraphs(&lines, body, doc_leading);
                for (i, para_lines) in paras.iter().enumerate() {
                    let ctx = paragraphs::ParaContext {
                        body,
                        leading,
                        group_left,
                        group_right,
                        page_left,
                        content_left: content_zone.0,
                        content_right: content_zone.1,
                        prev_bottom,
                        // The following paragraph's top drives space_after —
                        // the mirror of `prev_bottom`/space_before.
                        next_top: paras.get(i + 1).map(|p| paragraphs::paragraph_top(p)),
                        links,
                    };
                    let mut block =
                        paragraphs::build_paragraph_styled(para_lines, &ctx, ids, to_frame);
                    // Drawn encadré: a filled/stroked box hugging this
                    // paragraph becomes its background/borders; the claimed
                    // paths are consumed (never re-emitted as Shape blocks).
                    let deco = paragraphs::paragraph_decorations(para_lines, decors, body);
                    if deco.background.is_some() || deco.borders.is_some() {
                        if let BlockKind::Paragraph(p) = &mut block.kind {
                            if deco.background.is_some() {
                                p.style.background = deco.background;
                            }
                            if let Some(borders) = deco.borders {
                                p.style.borders = borders;
                            }
                            claimed_decor.extend(deco.claimed);
                        }
                    }
                    // Remember this paragraph's bottom for the next one's gap.
                    prev_bottom = Some(paragraphs::paragraph_bottom(para_lines));
                    let mut block = headings::promote(block, body, heading_levels);
                    block.paint_order = lines_paint_order(para_lines);
                    out.push(block);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(text: &str, x: f64, y: f64, size: f64) -> ReconRun {
        ReconRun {
            paint_index: None,
            text: text.to_string(),
            x,
            y,
            w: text.len() as f64 * size * 0.5,
            h: size,
            size,
            style: TextStyle::default(),
            rotation: 0.0,
            source_index: None,
            underline: false,
            strike: false,
        }
    }

    #[test]
    fn median_is_robust_to_outliers() {
        let mut v = vec![10.0, 10.0, 10.0, 200.0];
        assert_eq!(median(&mut v, 0.0), 10.0);
        let mut empty: Vec<f64> = Vec::new();
        assert_eq!(median(&mut empty, 7.0), 7.0);
    }

    // ── runs_join: inter-word space synthesis threshold (font-size based) ────
    //
    // The engine's text bounds are exactly 1.2 × the effective font size
    // (`text_bounds`: −0.2·fs … +1.0·fs), so a run of size 10 pt carries
    // `h = 12`. The tests below are phrased in font-size (em) units — the
    // quantity the threshold is really about.

    #[test]
    fn a_real_space_gap_is_a_word_boundary() {
        // fs = 10 → box h = 12. A space glyph advances ~0.25–0.28 em; a
        // word-positioned PDF (each word its own placement) leaves exactly that
        // gap between runs. gap = 0.28 × fs = 2.8 must NOT join → a space is
        // synthesized between the words.
        assert!(
            !runs_join(100.0, 102.8, 12.0),
            "0.28 em gap is a real inter-word space"
        );
        // The narrowest common space (Times, 0.25 em) is a boundary too.
        assert!(
            !runs_join(100.0, 102.5, 12.0),
            "0.25 em gap is a real inter-word space"
        );
    }

    #[test]
    fn kerning_and_split_word_butts_join_without_a_space() {
        // fs = 10 → box h = 12. Intra-word kerning / a multi-font split word
        // ("ENFANT"+"S") butts at ~0.02–0.05 em. gap = 0.03 × fs = 0.3 → join.
        assert!(runs_join(100.0, 100.3, 12.0), "0.03 em kerning gap joins");
        // Negative kerning (glyph overhang, "AV"-style pairs) also joins.
        assert!(runs_join(100.0, 99.5, 12.0), "negative kerning gap joins");
        // Exactly butting runs join.
        assert!(runs_join(100.0, 100.0, 12.0), "gap 0 joins");
    }

    #[test]
    fn a_wrapped_run_far_left_is_a_boundary() {
        // A large negative gap = the run wrapped back to the left margin (a new
        // visual line inside one baseline-row cluster) → boundary, not a join.
        assert!(!runs_join(300.0, 100.0, 12.0), "wrap-around never joins");
    }

    #[test]
    fn explicit_whitespace_element_separates_adjacent_words() {
        let element = |index, text: &str, x, width| ContentElement {
            index,
            kind: ElementKind::Text,
            label: text.to_string(),
            op_start: index,
            op_end: index,
            bounds: Some(crate::content::Bounds {
                x,
                y: 752.30042,
                width,
                height: 12.71808,
            }),
            font: None,
            font_style: None,
            color: None,
            font_size: Some(10.5984),
            rotation_deg: None,
            fill_alpha: None,
            nested: false,
            from_annotation: false,
            blend_mode: None,
            stroke_color: None,
            rendering_mode: 0,
            scale_x: 1.0,
            scale_y: 1.0,
            skew_x: 0.0,
            skew_y: 0.0,
            segments: Vec::new(),
            clip_bounds: None,
        };
        let elements = vec![
            element(4, "COLE OR AVIV", 240.00528, 76.27456512),
            element(5, " ", 316.03728, 2.6496),
            element(6, "ATORAH", 318.11088, 44.58958848),
        ];
        let runs = runs_from_elements(&elements, &Default::default());
        let lines = lines::group_into_lines(&runs);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text(), "COLE OR AVIV ATORAH");
    }

    #[test]
    fn positioned_double_digit_months_keep_their_word_boundaries() {
        // Bulletin de paie: at 6 pt, the independently positioned runs 10, 11
        // and 12 are separated by 0.828 pt = 0.138 em. That visible boundary is
        // wider than split-word kerning and must not collapse to `101112`.
        let h = 7.2;
        assert!(!runs_join(457.422, 458.25, h));
        assert!(!runs_join(464.922, 465.75, h));
        assert!(runs_join(100.0, 100.3, 12.0));
    }

    /// `run` carrying a baseline rotation (degrees CCW), for the #28 helpers.
    fn run_rot(text: &str, rotation: f64) -> ReconRun {
        ReconRun {
            rotation,
            ..run(text, 0.0, 0.0, 12.0)
        }
    }

    #[test]
    fn baseline_deg_snaps_cardinals_and_keeps_free_form() {
        assert_eq!(rotation_from_baseline_deg(0.0), Rotation::D0);
        assert_eq!(rotation_from_baseline_deg(90.0), Rotation::D90);
        assert_eq!(rotation_from_baseline_deg(180.0), Rotation::D180);
        // 270° CCW == -90° from `atan2`; both name `D270`.
        assert_eq!(rotation_from_baseline_deg(-90.0), Rotation::D270);
        assert_eq!(rotation_from_baseline_deg(270.0), Rotation::D270);
        // Near-cardinal (scaled/skewed CTM float error) still snaps exact.
        assert_eq!(rotation_from_baseline_deg(90.3), Rotation::D90);
        assert_eq!(rotation_from_baseline_deg(-179.8), Rotation::D180);
        // Free-form angle survives, normalised into (-180, 180].
        assert_eq!(rotation_from_baseline_deg(30.0), Rotation::Deg(30.0));
        assert_eq!(rotation_from_baseline_deg(450.0), Rotation::D90);
        match rotation_from_baseline_deg(200.0) {
            Rotation::Deg(d) => assert!((d - -160.0).abs() < 1e-9, "got {d}"),
            other => panic!("expected Deg(-160), got {other:?}"),
        }
        // Non-finite is treated as upright (defensive).
        assert_eq!(rotation_from_baseline_deg(f64::NAN), Rotation::D0);
    }

    #[test]
    fn runs_rotation_is_d0_for_upright_or_empty() {
        assert_eq!(runs_rotation(&[]), Rotation::D0);
        let runs = vec![run_rot("a", 0.0), run_rot("b", 0.0)];
        assert_eq!(runs_rotation(&runs), Rotation::D0);
    }

    #[test]
    fn runs_rotation_takes_the_dominant_angle_ignoring_blanks() {
        // Blank runs carry no orientation and must not sway the result: three
        // 90° glyph runs + a blank → `D90`.
        let runs = vec![
            run_rot("X", 90.0),
            run_rot("   ", 0.0),
            run_rot("Y", 90.0),
            run_rot("Z", 90.0),
        ];
        assert_eq!(runs_rotation(&runs), Rotation::D90);
    }

    #[test]
    fn runs_rotation_median_resists_a_stray_run() {
        // Four rotated runs + one upright stray → median stays 90° → `D90`.
        let runs = vec![
            run_rot("a", 90.0),
            run_rot("b", 90.0),
            run_rot("c", 90.0),
            run_rot("d", 90.0),
            run_rot("stray", 0.0),
        ];
        assert_eq!(runs_rotation(&runs), Rotation::D90);
    }

    #[test]
    fn body_size_picks_the_common_size() {
        let runs = vec![
            run("title", 72.0, 700.0, 24.0),
            run("body one", 72.0, 680.0, 12.0),
            run("body two", 72.0, 660.0, 12.0),
            run("body three", 72.0, 640.0, 12.0),
        ];
        assert_eq!(body_font_size(&runs, 10.0), 12.0);
    }

    #[test]
    fn empty_page_reconstructs_to_no_blocks() {
        let mut ids = IdGen::default();
        let blocks = reconstruct_page(
            Vec::new(),
            &[],
            &[],
            (0.0, 0.0, 600.0, 800.0),
            &mut ids,
            &[],
            None,
        );
        assert!(blocks.is_empty());
    }

    #[test]
    fn card_counter_does_not_join_the_role_and_description() {
        let mut avatar = run("JB", 60.515, 387.455, 21.04);
        avatar.w = 26.279;
        avatar.h = 25.248;
        let mut role = run("CEO & CTO", 115.705, 390.158, 11.22);
        role.w = 61.441;
        role.h = 13.464;
        let mut counter = run("years exp.", 406.018, 389.531, 9.82);
        counter.w = 45.28;
        counter.h = 11.784;
        let mut description = run(
            "Solo-built entire codebase - 5 projects, API endpoints, multi-cloud ",
            115.705,
            369.963,
            9.82,
        );
        description.w = 286.351;
        description.h = 11.784;
        let mut right_heading = run("Why This Team", 508.707, 374.416, 14.02);
        right_heading.w = 102.332;
        right_heading.h = 16.824;

        let blocks = reconstruct_page(
            vec![avatar, role, counter, description, right_heading],
            &[],
            &[],
            (0.0, 0.0, 960.0, 540.0),
            &mut IdGen::default(),
            &[],
            None,
        );
        let texts: Vec<String> = blocks
            .iter()
            .map(|block| match &block.kind {
                BlockKind::Paragraph(p) => paragraph_text(p),
                BlockKind::Heading(h) => paragraph_text(&h.para),
                _ => String::new(),
            })
            .collect();
        assert!(
            texts
                .iter()
                .all(|text| !(text.contains("Solo-built") && text.contains("years exp."))),
            "the separate right-hand counter must not join the description: {texts:?}"
        );
    }

    #[test]
    fn right_column_body_does_not_merge_with_left_labels() {
        let placed = |text: &str, x: f64, y: f64, w: f64| {
            let mut run = run(text, x, y, 12.0);
            run.w = w;
            run.h = 14.4;
            run
        };
        let runs = vec![
            placed(
                "Guidance Consumer social expertise as we optimize mechanics",
                78.75,
                114.18,
                362.551,
            ),
            placed(
                "Built, live, and serving real users.",
                506.25,
                105.48,
                186.948,
            ),
            placed("Validation", 78.75, 92.28, 58.656),
            placed(
                " Credibility signal for follow-on rounds and ",
                137.479,
                92.28,
                244.128,
            ),
            placed("partnerships", 381.803, 92.28, 71.376),
            placed(
                "We're asking you to fund proof, not construction.",
                506.25,
                86.58,
                286.656,
            ),
        ];
        let blocks = reconstruct_page(
            runs,
            &[],
            &[],
            (0.0, 0.0, 960.0, 540.0),
            &mut IdGen::default(),
            &[],
            None,
        );
        let texts: Vec<String> = blocks
            .iter()
            .map(|block| match &block.kind {
                BlockKind::Paragraph(p) => paragraph_text(p),
                BlockKind::Heading(h) => paragraph_text(&h.para),
                _ => String::new(),
            })
            .collect();
        assert!(
            texts
                .iter()
                .all(|text| !(text.contains("Built, live") && text.contains("Validation"))),
            "left and right columns must remain distinct paragraphs: {texts:?}"
        );
    }

    #[test]
    fn aligned_columns_do_not_merge_into_the_same_paragraph() {
        let mut runs = Vec::new();
        for i in 0..10 {
            let y = 700.0 - i as f64 * 14.0;
            runs.push(run(
                &format!("Left row {i} lorem ipsum dolor sit amet"),
                50.0,
                y,
                12.0,
            ));
            runs.push(run(
                &format!("Right row {i} adipiscing elit sed do eiusmod"),
                500.0,
                y,
                12.0,
            ));
        }
        let blocks = reconstruct_page(
            runs,
            &[],
            &[],
            (0.0, 0.0, 600.0, 800.0),
            &mut IdGen::default(),
            &[],
            None,
        );
        let texts: Vec<String> = blocks
            .iter()
            .filter_map(|block| match &block.kind {
                BlockKind::Paragraph(p) => Some(paragraph_text(p)),
                _ => None,
            })
            .collect();
        assert!(
            texts.len() >= 2,
            "two columns produce distinct text blocks: {blocks:?}"
        );
        assert!(
            texts
                .iter()
                .all(|text| !(text.contains("Left row") && text.contains("Right row"))),
            "left and right columns must never share a paragraph: {texts:?}"
        );
    }

    #[test]
    fn tag_blocks_are_used_verbatim() {
        let mut ids = IdGen::default();
        let tagged = vec![Block::default()];
        let blocks = reconstruct_page(
            vec![run("ignored", 0.0, 0.0, 12.0)],
            &[],
            &[],
            (0.0, 0.0, 600.0, 800.0),
            &mut ids,
            &[],
            Some(tagged.clone()),
        );
        assert_eq!(blocks.len(), 1);
    }

    #[test]
    fn frame_flip_is_top_down() {
        // A run with lower-left at y=700 on an 800-pt page, height 12, sits 88pt
        // from the top (800 - 700 - 12).
        let r = frame_top_down(72.0, 700.0, 100.0, 12.0, 0.0, 0.0, 800.0);
        assert!((r.x - 72.0).abs() < 1e-9);
        assert!((r.y - 88.0).abs() < 1e-9);
        assert!((r.w - 100.0).abs() < 1e-9 && (r.h - 12.0).abs() < 1e-9);
    }

    // ── end-to-end: build a real PDF via the lib's own API, then reconstruct ──

    use crate::convert::build::{PdfBuilder, StdFont};
    use crate::model::BlockKind as BK;

    /// Open a builder's bytes as a `Document`.
    fn open(pdf: Vec<u8>) -> crate::Document {
        crate::Document::open(&pdf).expect("valid PDF")
    }

    /// Every top-level block of the first page of a reconstructed document.
    fn page0_blocks(doc: &crate::model::Document) -> &[Block] {
        doc.sections
            .first()
            .and_then(|s| s.pages.first())
            .map(|p| p.blocks.as_slice())
            .unwrap_or(&[])
    }

    fn count_kind(blocks: &[Block], pred: impl Fn(&BK) -> bool) -> usize {
        blocks.iter().filter(|b| pred(&b.kind)).count()
    }

    #[test]
    fn two_body_paragraphs_reconstruct_to_two_paragraph_blocks() {
        let mut b = PdfBuilder::new();
        let page = b.add_page(612.0, 792.0);
        let body = StdFont::Helvetica;
        // Paragraph 1: two tight lines near the top.
        b.text(
            page,
            72.0,
            100.0,
            12.0,
            "The first paragraph opens here",
            body,
            [0.0; 3],
        );
        b.text(
            page,
            72.0,
            116.0,
            12.0,
            "and continues on a second line.",
            body,
            [0.0; 3],
        );
        // A blank-line gap, then paragraph 2.
        b.text(
            page,
            72.0,
            160.0,
            12.0,
            "The second paragraph starts fresh",
            body,
            [0.0; 3],
        );
        b.text(
            page,
            72.0,
            176.0,
            12.0,
            "with its own pair of lines too.",
            body,
            [0.0; 3],
        );

        let doc = open(b.finish()).reconstruct_model();
        let blocks = page0_blocks(&doc);
        let paras = count_kind(blocks, |k| matches!(k, BK::Paragraph(_)));
        assert_eq!(
            paras, 2,
            "two body paragraphs → two Paragraph blocks, got {blocks:?}"
        );
        // No spurious headings/lists/tables in plain prose.
        assert_eq!(count_kind(blocks, |k| matches!(k, BK::Heading(_))), 0);
        assert_eq!(count_kind(blocks, |k| matches!(k, BK::List(_))), 0);
        assert_eq!(count_kind(blocks, |k| matches!(k, BK::Table(_))), 0);
    }

    #[test]
    fn a_bulleted_list_reconstructs_to_a_list_with_stripped_markers() {
        let mut b = PdfBuilder::new();
        let page = b.add_page(612.0, 792.0);
        let f = StdFont::Helvetica;
        b.text(page, 72.0, 100.0, 12.0, "- Apples", f, [0.0; 3]);
        b.text(page, 72.0, 116.0, 12.0, "- Bananas", f, [0.0; 3]);
        b.text(page, 72.0, 132.0, 12.0, "- Cherries", f, [0.0; 3]);

        let doc = open(b.finish()).reconstruct_model();
        let blocks = page0_blocks(&doc);
        let lists: Vec<&crate::model::List> = blocks
            .iter()
            .filter_map(|b| match &b.kind {
                BK::List(l) => Some(l),
                _ => None,
            })
            .collect();
        assert_eq!(
            lists.len(),
            1,
            "the three bullets form one List, got {blocks:?}"
        );
        let list = lists[0];
        assert_eq!(list.items.len(), 3, "three list items");
        // First item text has its bullet stripped.
        let first = match &list.items[0].blocks[0].kind {
            BK::Paragraph(p) => match p.runs.first() {
                Some(crate::model::Inline::Run(r)) => r.text.clone(),
                _ => String::new(),
            },
            _ => String::new(),
        };
        assert_eq!(first, "Apples", "marker stripped from item text");
    }

    #[test]
    fn a_bordered_table_reconstructs_to_a_table_with_rows_and_cells() {
        let mut b = PdfBuilder::new();
        let page = b.add_page(612.0, 792.0);
        let f = StdFont::Helvetica;
        // A 2×2 grid drawn as thin ruling lines (top-down builder coords): rows
        // at y=100,124,148; columns at x=72,200,328. Each is a thin filled bar.
        let black = Some([0.0, 0.0, 0.0]);
        for &y in &[100.0, 124.0, 148.0] {
            b.rect(page, 72.0, y, 256.0, 0.6, None, black); // horizontal rule
        }
        for &x in &[72.0, 200.0, 328.0] {
            b.rect(page, x, 100.0, 0.6, 48.0, None, black); // vertical rule
        }
        // Cell text inside each of the four cells.
        b.text(page, 80.0, 106.0, 11.0, "Name", f, [0.0; 3]);
        b.text(page, 208.0, 106.0, 11.0, "Age", f, [0.0; 3]);
        b.text(page, 80.0, 130.0, 11.0, "Alice", f, [0.0; 3]);
        b.text(page, 208.0, 130.0, 11.0, "30", f, [0.0; 3]);

        let doc = open(b.finish()).reconstruct_model();
        let blocks = page0_blocks(&doc);
        let tables: Vec<&crate::model::Table> = blocks
            .iter()
            .filter_map(|b| match &b.kind {
                BK::Table(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(
            tables.len(),
            1,
            "the ruled grid → one Table, got {blocks:?}"
        );
        let t = tables[0];
        assert_eq!(t.rows.len(), 2, "two rows");
        assert!(
            t.rows.iter().all(|r| r.cells.len() == 2),
            "two columns per row"
        );
        assert!(t.border.width > 0.0, "ruled table has a widened border");
    }

    #[test]
    fn a_large_font_line_reconstructs_to_a_heading() {
        let mut b = PdfBuilder::new();
        let page = b.add_page(612.0, 792.0);
        let body = StdFont::Helvetica;
        // A large title (24pt) above several 12pt body lines: the body median is
        // 12, so the 24pt line (2.0×) promotes to a level-1 Heading.
        b.text(page, 72.0, 80.0, 24.0, "Document Title", body, [0.0; 3]);
        b.text(
            page,
            72.0,
            130.0,
            12.0,
            "First body line of the document.",
            body,
            [0.0; 3],
        );
        b.text(
            page,
            72.0,
            146.0,
            12.0,
            "Second body line follows along.",
            body,
            [0.0; 3],
        );
        b.text(
            page,
            72.0,
            162.0,
            12.0,
            "Third body line wraps it up here.",
            body,
            [0.0; 3],
        );

        let doc = open(b.finish()).reconstruct_model();
        let blocks = page0_blocks(&doc);
        let heading_levels: Vec<u8> = blocks
            .iter()
            .filter_map(|b| match &b.kind {
                BK::Heading(h) => Some(h.level),
                _ => None,
            })
            .collect();
        assert_eq!(
            heading_levels.len(),
            1,
            "exactly one heading, got {blocks:?}"
        );
        assert_eq!(heading_levels[0], 1, "24pt over 12pt body → level 1");
        // The body lines remain paragraph(s), not headings.
        assert!(count_kind(blocks, |k| matches!(k, BK::Paragraph(_))) >= 1);
    }

    #[test]
    fn an_empty_page_pdf_reconstructs_without_panicking() {
        let mut b = PdfBuilder::new();
        b.add_page(612.0, 792.0);
        let doc = open(b.finish()).reconstruct_model();
        // One section, one page, no blocks.
        assert_eq!(doc.sections.len(), 1);
        assert_eq!(doc.sections[0].pages.len(), 1);
        assert!(page0_blocks(&doc).is_empty());
    }

    // ── underline recovery (drawn rule under a run) ──────────────────────────

    /// A thin horizontal rule directly under a run's baseline flags it underlined
    /// and is consumed (so it isn't also re-emitted as a shape).
    #[test]
    fn mark_underlines_flags_a_run_above_a_thin_horizontal_rule() {
        use crate::content::vector::{PathSeg, VectorPath};
        use crate::content::Bounds;
        // A run at lower-left (72,700), 100 wide, 12 tall (baseline ≈ y=700).
        let mut runs = vec![run("underlined", 72.0, 700.0, 12.0)];
        runs[0].w = 100.0;
        // A 0.6pt-tall rule just under the baseline, spanning the run width.
        let rule = VectorPath {
            fill_gradient: None,
            stroke_pattern: false,
            index: 5,
            bounds: Some(Bounds {
                x: 72.0,
                y: 698.4,
                width: 100.0,
                height: 0.6,
            }),
            segments: vec![PathSeg::Move(72.0, 698.7), PathSeg::Line(172.0, 698.7)],
            fill: None,
            stroke: Some([0.0, 0.0, 0.0]),
            stroke_width: 0.6,
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            dash: Vec::new(),
            dash_phase: 0.0,
            blend_mode: None,
            soft_masked: false,
            fill_rule: "nonzero".to_string(),
            line_cap: "butt".to_string(),
            line_join: "miter".to_string(),
            miter_limit: 10.0,
        };
        let consumed = mark_underlines(&mut runs, &[rule]);
        assert!(runs[0].underline, "run over a thin rule is underlined");
        assert_eq!(
            consumed,
            vec![5],
            "the rule path is consumed, not drawn twice"
        );
    }

    /// A rule far from any baseline (or not overlapping) leaves runs un-underlined.
    #[test]
    fn mark_underlines_ignores_unrelated_rules() {
        use crate::content::vector::{PathSeg, VectorPath};
        use crate::content::Bounds;
        let mut runs = vec![run("plain", 72.0, 700.0, 12.0)];
        runs[0].w = 100.0;
        // A rule 200pt below the run — not an underline of it.
        let rule = VectorPath {
            fill_gradient: None,
            stroke_pattern: false,
            index: 1,
            bounds: Some(Bounds {
                x: 72.0,
                y: 500.0,
                width: 100.0,
                height: 0.6,
            }),
            segments: vec![PathSeg::Move(72.0, 500.0), PathSeg::Line(172.0, 500.0)],
            fill: None,
            stroke: Some([0.0, 0.0, 0.0]),
            stroke_width: 0.6,
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            dash: Vec::new(),
            dash_phase: 0.0,
            blend_mode: None,
            soft_masked: false,
            fill_rule: "nonzero".to_string(),
            line_cap: "butt".to_string(),
            line_join: "miter".to_string(),
            miter_limit: 10.0,
        };
        let consumed = mark_underlines(&mut runs, &[rule]);
        assert!(!runs[0].underline);
        assert!(consumed.is_empty());
    }

    // ── strikethrough recovery (drawn rule across mid-glyph) ─────────────────

    /// A thin horizontal rule crossing a run at mid-glyph flags it struck through
    /// and is consumed (so it isn't also re-emitted as a shape).
    #[test]
    fn mark_strikes_flags_a_run_crossed_at_mid_glyph() {
        use crate::content::vector::{PathSeg, VectorPath};
        use crate::content::Bounds;
        // A run at lower-left (72,700), 100 wide, 12 tall.
        let mut runs = vec![run("struck", 72.0, 700.0, 12.0)];
        runs[0].w = 100.0;
        // A 0.6pt-tall rule at ~0.45·h above the box bottom (y ≈ 700 + 5.4).
        let rule = VectorPath {
            fill_gradient: None,
            stroke_pattern: false,
            index: 7,
            bounds: Some(Bounds {
                x: 72.0,
                y: 705.1,
                width: 100.0,
                height: 0.6,
            }),
            segments: vec![PathSeg::Move(72.0, 705.4), PathSeg::Line(172.0, 705.4)],
            fill: None,
            stroke: Some([0.0, 0.0, 0.0]),
            stroke_width: 0.6,
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            dash: Vec::new(),
            dash_phase: 0.0,
            blend_mode: None,
            soft_masked: false,
            fill_rule: "nonzero".to_string(),
            line_cap: "butt".to_string(),
            line_join: "miter".to_string(),
            miter_limit: 10.0,
        };
        let consumed = mark_strikes(&mut runs, &[rule]);
        assert!(runs[0].strike, "run crossed at mid-glyph is struck through");
        assert!(
            !runs[0].underline,
            "a strike rule must not also flag underline"
        );
        assert_eq!(
            consumed,
            vec![7],
            "the rule path is consumed, not drawn twice"
        );
    }

    /// The underline and strikethrough bands do not overlap: an underline rule
    /// (just under the baseline) is never read as a strike, and a strike rule
    /// (mid-glyph) is never read as an underline. Same rule geometry, two passes.
    #[test]
    fn underline_and_strike_bands_are_disjoint() {
        use crate::content::vector::{PathSeg, VectorPath};
        use crate::content::Bounds;
        let thin = |index: usize, y: f64| VectorPath {
            fill_gradient: None,
            stroke_pattern: false,
            index,
            bounds: Some(Bounds {
                x: 72.0,
                y: y - 0.3,
                width: 100.0,
                height: 0.6,
            }),
            segments: vec![PathSeg::Move(72.0, y), PathSeg::Line(172.0, y)],
            fill: None,
            stroke: Some([0.0, 0.0, 0.0]),
            stroke_width: 0.6,
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            dash: Vec::new(),
            dash_phase: 0.0,
            blend_mode: None,
            soft_masked: false,
            fill_rule: "nonzero".to_string(),
            line_cap: "butt".to_string(),
            line_join: "miter".to_string(),
            miter_limit: 10.0,
        };
        // Underline rule just under the baseline (≈ box bottom): strike must ignore it.
        let mut r1 = vec![run("x", 72.0, 700.0, 12.0)];
        r1[0].w = 100.0;
        let under = thin(1, 700.1);
        assert!(
            mark_strikes(&mut r1, &[under]).is_empty(),
            "strike ignores the underline band"
        );
        assert!(!r1[0].strike);

        // Strike rule at mid-glyph: underline must ignore it.
        let mut r2 = vec![run("x", 72.0, 700.0, 12.0)];
        r2[0].w = 100.0;
        let strike = thin(2, 705.4);
        assert!(
            mark_underlines(&mut r2, &[strike]).is_empty(),
            "underline ignores the strike band"
        );
        assert!(!r2[0].underline);
    }

    /// A struck-through run reaches the editable model: `pageBlocks` surfaces a
    /// paragraph whose inline run carries `style.strike = true`. Mirrors the
    /// underline e2e test, but the bar is drawn one band higher (mid-glyph) so it
    /// is recovered as a strikethrough, not an underline.
    #[test]
    fn page_blocks_expose_a_struck_through_run() {
        let mut b = PdfBuilder::new();
        let page = b.add_page(612.0, 792.0);
        let black = [0.0, 0.0, 0.0];
        let body = StdFont::Helvetica;

        // Three tightly-spaced 12pt body lines; the third is struck through by a
        // thin rule drawn across its mid-glyph (≈ baseline − 0.35·size, i.e. a few
        // points *above* the underline position of the same line).
        b.text(
            page,
            72.0,
            140.0,
            12.0,
            "Plain opening line of body text.",
            body,
            black,
        );
        b.text(
            page,
            72.0,
            156.0,
            12.0,
            "A second body line continues on.",
            body,
            black,
        );
        b.text(
            page,
            72.0,
            172.0,
            12.0,
            "Struck-through closing line now.",
            body,
            black,
        );
        // Underline of this line would sit at top-down ≈ 182.2 (just under the
        // baseline ≈ 181.6); the strike rides mid-glyph, ≈ 4–5pt higher.
        b.rect(page, 72.0, 177.0, 150.0, 0.6, None, Some(black));

        let doc = open(b.finish());
        let blocks = doc.page_blocks(1);
        assert!(
            !blocks.is_empty(),
            "page_blocks returns the reconstructed blocks"
        );

        let any_strike = blocks.iter().any(|bl| match &bl.kind {
            BK::Paragraph(p) => para_has_strike(p),
            BK::Heading(h) => para_has_strike(&h.para),
            _ => false,
        });
        assert!(
            any_strike,
            "the rule across the line flags a struck-through run"
        );
    }

    /// Whether any run in a paragraph is flagged struck through.
    fn para_has_strike(p: &crate::model::Paragraph) -> bool {
        p.runs.iter().any(|inl| match inl {
            crate::model::Inline::Run(r) => r.style.strike,
            _ => false,
        })
    }

    // ── end-to-end: `page_blocks` exposes the recognised structure (typed) ───

    /// The SDK's `pageBlocks` (→ `Document::page_blocks`) must surface the
    /// reconstruction so a thin editor can render it 1:1: a **bold heading** with
    /// a level, body runs carrying **bold**, a **drawn underline** flagged on its
    /// run, and a **ruled table** with rows of cells.
    #[test]
    fn page_blocks_expose_bold_heading_underline_and_table() {
        let mut b = PdfBuilder::new();
        let page = b.add_page(612.0, 792.0);
        let black = [0.0, 0.0, 0.0];
        let body = StdFont::Helvetica;
        let bold = StdFont::HelveticaBold;

        // A bold 24pt title (→ heading level 1 over a 12pt body). It is isolated
        // by a wide gap above three tightly-spaced body lines, so the leading
        // estimate reflects the body and the title breaks off as its own block.
        b.text(page, 72.0, 70.0, 24.0, "Quarterly Report", bold, black);
        // Body paragraph: three 12pt lines at a regular 16pt leading. The third is
        // underlined by a thin rule drawn just under its baseline.
        b.text(
            page,
            72.0,
            140.0,
            12.0,
            "Plain opening line of body text.",
            body,
            black,
        );
        b.text(
            page,
            72.0,
            156.0,
            12.0,
            "A second body line continues on.",
            body,
            black,
        );
        b.text(
            page,
            72.0,
            172.0,
            12.0,
            "Underlined closing line here now.",
            body,
            black,
        );
        // Underline rule under the third line: builder baseline ≈ top + size*0.8,
        // i.e. top-down 172 + 9.6 ≈ 181.6; draw a 0.6pt bar a hair below.
        b.rect(page, 72.0, 182.2, 150.0, 0.6, None, Some(black));

        // A 2×2 ruled table lower on the page.
        for &y in &[300.0, 324.0, 348.0] {
            b.rect(page, 72.0, y, 256.0, 0.6, None, Some(black));
        }
        for &x in &[72.0, 200.0, 328.0] {
            b.rect(page, x, 300.0, 0.6, 48.0, None, Some(black));
        }
        b.text(page, 80.0, 306.0, 11.0, "Name", body, black);
        b.text(page, 208.0, 306.0, 11.0, "Total", body, black);
        b.text(page, 80.0, 330.0, 11.0, "Alice", body, black);
        b.text(page, 208.0, 330.0, 11.0, "42", body, black);

        let doc = open(b.finish());
        let blocks = doc.page_blocks(1);
        assert!(
            !blocks.is_empty(),
            "page_blocks returns the reconstructed blocks"
        );

        // 1) A heading with a recovered level.
        let heading = blocks
            .iter()
            .find_map(|b| match &b.kind {
                BK::Heading(h) => Some(h),
                _ => None,
            })
            .expect("the large bold title is exposed as a Heading");
        assert!(
            heading.level >= 1 && heading.level <= 6,
            "heading carries a level"
        );
        // Its run is bold (recovered from the BaseFont name).
        let head_bold = first_run_style(&heading.para)
            .map(|s| s.bold)
            .unwrap_or(false);
        assert!(head_bold, "the heading run is flagged bold");

        // 2) Some paragraph run is flagged underlined (the drawn rule).
        let any_underline = blocks.iter().any(|b| match &b.kind {
            BK::Paragraph(p) => para_has_underline(p),
            BK::Heading(h) => para_has_underline(&h.para),
            _ => false,
        });
        assert!(
            any_underline,
            "the rule under the second line flags an underlined run"
        );

        // 3) A table with rows of cells whose content is reachable.
        let table = blocks
            .iter()
            .find_map(|b| match &b.kind {
                BK::Table(t) => Some(t),
                _ => None,
            })
            .expect("the ruled grid is exposed as a Table");
        assert_eq!(table.rows.len(), 2, "two body rows");
        assert!(
            table.rows.iter().all(|r| r.cells.len() == 2),
            "two cells per row"
        );
        // Cells carry editable block content (a paragraph with a run).
        let cell_text = cell_first_text(&table.rows[0].cells[0]);
        assert!(!cell_text.is_empty(), "a cell exposes its text run");
    }

    /// First run's [`CharStyle`] of a paragraph, if any.
    fn first_run_style(p: &crate::model::Paragraph) -> Option<&crate::model::CharStyle> {
        p.runs.iter().find_map(|i| match i {
            crate::model::Inline::Run(r) => Some(&r.style),
            _ => None,
        })
    }

    /// Whether any run in a paragraph is flagged underlined.
    fn para_has_underline(p: &crate::model::Paragraph) -> bool {
        p.runs.iter().any(|i| match i {
            crate::model::Inline::Run(r) => r.style.underline,
            _ => false,
        })
    }

    /// The text of a table cell's first paragraph run.
    fn cell_first_text(c: &crate::model::Cell) -> String {
        c.blocks
            .iter()
            .find_map(|b| match &b.kind {
                BK::Paragraph(p) => p.runs.iter().find_map(|i| match i {
                    crate::model::Inline::Run(r) => Some(r.text.clone()),
                    _ => None,
                }),
                _ => None,
            })
            .unwrap_or_default()
    }

    // ── #1 hyperlink recovery (e2e through `page_blocks`) ─────────────────────

    /// A URI link annotation over a run's box surfaces in `pageBlocks` as an
    /// `Inline::Link` carrying the URL, wrapping the covered run. Mirrors the
    /// other `page_blocks_expose_*` e2e tests: build a real PDF, attach the link
    /// in PDF user space (the runs' own coordinate space), reconstruct.
    #[test]
    fn page_blocks_expose_a_hyperlinked_run() {
        let mut b = PdfBuilder::new();
        let page = b.add_page(612.0, 792.0);
        let body = StdFont::Helvetica;
        // A single body line near the top. Top-down y=140, size 12 → in PDF user
        // space the glyph box spans roughly y ∈ [640, 652], x from 72.
        b.text(
            page,
            72.0,
            140.0,
            12.0,
            "Visit our documentation site",
            body,
            [0.0; 3],
        );

        let mut doc = open(b.finish());
        // Link rect over the run (PDF user space, generous band around the box).
        doc.add_uri_link(1, [70.0, 637.0, 320.0, 655.0], "https://example.com/docs")
            .expect("add link");

        let blocks = doc.page_blocks(1);
        assert!(!blocks.is_empty(), "page_blocks returns the blocks");

        // Find an Inline::Link anywhere in the page's paragraphs/headings.
        let mut found: Option<(crate::model::LinkTarget, String)> = None;
        for bl in &blocks {
            let para = match &bl.kind {
                BK::Paragraph(p) => Some(p),
                BK::Heading(h) => Some(&h.para),
                _ => None,
            };
            let Some(p) = para else { continue };
            for inl in &p.runs {
                if let crate::model::Inline::Link { href, children } = inl {
                    let text = children
                        .iter()
                        .find_map(|c| match c {
                            crate::model::Inline::Run(r) => Some(r.text.clone()),
                            _ => None,
                        })
                        .unwrap_or_default();
                    found = Some((href.clone(), text));
                }
            }
        }
        let (href, text) = found.expect("a hyperlinked run is exposed as Inline::Link");
        assert_eq!(
            href,
            crate::model::LinkTarget::Url("https://example.com/docs".to_string()),
            "the link carries its URL"
        );
        assert!(
            text.contains("documentation"),
            "the link wraps the covered run text, got {text:?}"
        );
    }

    /// M1 fix 4: a link annotation whose action is neither `/URI` nor `/GoTo`
    /// (here a `/GoToR` remote jump) is no longer dropped — it surfaces in
    /// `page_blocks` as a typed `LinkTarget::Other` carrying the action
    /// summary (`"GoToR:<file>"`).
    #[test]
    fn page_blocks_expose_a_gotor_link_as_other() {
        use crate::action::{Action, Destination};

        let mut b = PdfBuilder::new();
        let page = b.add_page(612.0, 792.0);
        b.text(
            page,
            72.0,
            140.0,
            12.0,
            "See the annexe document",
            StdFont::Helvetica,
            [0.0; 3],
        );
        let mut doc = open(b.finish());
        doc.add_link(
            1,
            [70.0, 637.0, 320.0, 655.0],
            &Action::GoToR {
                file: "annexe.pdf".to_string(),
                dest: Destination::Fit { page: 1 },
            },
        )
        .expect("add GoToR link");

        let blocks = doc.page_blocks(1);
        let mut found: Option<crate::model::LinkTarget> = None;
        for bl in &blocks {
            let para = match &bl.kind {
                BK::Paragraph(p) => Some(p),
                BK::Heading(h) => Some(&h.para),
                _ => None,
            };
            let Some(p) = para else { continue };
            for inl in &p.runs {
                if let crate::model::Inline::Link { href, .. } = inl {
                    found = Some(href.clone());
                }
            }
        }
        assert_eq!(
            found.expect("the GoToR link is exposed instead of dropped"),
            crate::model::LinkTarget::Other("GoToR:annexe.pdf".to_string()),
            "the action summary carries the kind and the remote file"
        );
    }

    // ── outline folding (#4) ────────────────────────────────────────────────

    fn flat(title: &str, level: usize, page: usize) -> FlatOutline {
        FlatOutline {
            title: title.to_string(),
            level,
            page,
        }
    }

    #[test]
    fn fold_outline_builds_a_nested_tree() {
        // h1 / (h2, h2 / h3) / h1 → two roots, the first with two children, the
        // second child carrying a grandchild.
        let tree = fold_outline(&[
            flat("Chapter 1", 0, 0),
            flat("Section 1.1", 1, 1),
            flat("Section 1.2", 1, 2),
            flat("Sub 1.2.1", 2, 2),
            flat("Chapter 2", 0, 5),
        ]);
        assert_eq!(tree.len(), 2, "two top-level chapters");
        assert_eq!(tree[0].title, "Chapter 1");
        assert_eq!(tree[0].page, 0);
        assert_eq!(tree[0].children.len(), 2, "chapter 1 has two sections");
        assert_eq!(tree[0].children[1].title, "Section 1.2");
        assert_eq!(
            tree[0].children[1].children.len(),
            1,
            "section 1.2 nests a subsection"
        );
        assert_eq!(tree[0].children[1].children[0].title, "Sub 1.2.1");
        assert_eq!(tree[1].title, "Chapter 2");
        assert_eq!(tree[1].page, 5);
        assert!(tree[1].children.is_empty());
    }

    #[test]
    fn fold_outline_keeps_a_level_jump_instead_of_dropping_it() {
        // A stray deep level with no intermediate parent must still be retained
        // (clamped under the deepest open level), never silently lost.
        let tree = fold_outline(&[flat("Top", 0, 0), flat("Way Deep", 5, 1)]);
        assert_eq!(tree.len(), 1);
        assert_eq!(
            tree[0].children.len(),
            1,
            "deep entry attaches, not dropped"
        );
        assert_eq!(tree[0].children[0].title, "Way Deep");
    }

    #[test]
    fn fold_outline_empty_is_empty() {
        assert!(fold_outline(&[]).is_empty());
    }

    // ── figure captions (#9) ────────────────────────────────────────────────

    #[test]
    fn caption_cue_detection_is_conservative() {
        assert!(is_caption_text("Figure 3: a flowchart"));
        assert!(is_caption_text("  Fig. 2 — overview"));
        assert!(is_caption_text("Table 1"));
        assert!(is_caption_text("Tableau 4 : résultats"));
        assert!(is_caption_text("Illustration 7"));
        // Must not fire on words that merely start with a cue substring.
        assert!(!is_caption_text("Imagery of the coast"));
        assert!(!is_caption_text("Tabletop layout"));
        assert!(!is_caption_text("Ordinary body sentence."));
        assert!(!is_caption_text(""));
    }

    fn caption_para_block(text: &str, frame: Rect) -> Block {
        use crate::model::{Inline, InlineRun, Paragraph};
        Block {
            paint_order: None,
            id: BlockId(0),
            frame: Some(frame),
            rotation: Rotation::D0,
            kind: BlockKind::Paragraph(Paragraph {
                runs: vec![Inline::Run(InlineRun {
                    text: text.to_string(),
                    ..InlineRun::default()
                })],
                ..Paragraph::default()
            }),
        }
    }

    #[test]
    fn caption_directly_below_an_image_is_lifted_out() {
        // Image occupies y∈[100,200] (top-down), the caption sits just below it,
        // same width and horizontally aligned.
        let image_frame = Rect::new(50.0, 100.0, 200.0, 100.0);
        let mut blocks = vec![
            caption_para_block(
                "Body paragraph far above",
                Rect::new(50.0, 10.0, 400.0, 12.0),
            ),
            caption_para_block("Figure 1: the diagram", Rect::new(55.0, 205.0, 190.0, 12.0)),
        ];
        let alt = take_caption_for(&mut blocks, &image_frame);
        assert_eq!(alt.as_deref(), Some("Figure 1: the diagram"));
        assert_eq!(blocks.len(), 1, "the caption paragraph is removed");
        assert_eq!(
            match &blocks[0].kind {
                BlockKind::Paragraph(p) => paragraph_text(p),
                _ => String::new(),
            },
            "Body paragraph far above",
            "the unrelated body paragraph stays"
        );
    }

    #[test]
    fn full_width_paragraph_starting_with_table_is_not_a_caption() {
        // "Table of contents" body line at full measure must NOT be absorbed: too
        // wide relative to the image.
        let image_frame = Rect::new(50.0, 100.0, 120.0, 80.0);
        let mut blocks = vec![caption_para_block(
            "Table of historical events from 1900",
            Rect::new(50.0, 185.0, 500.0, 12.0),
        )];
        let alt = take_caption_for(&mut blocks, &image_frame);
        assert!(alt.is_none(), "a full-measure paragraph is not a caption");
        assert_eq!(blocks.len(), 1, "nothing removed");
    }

    #[test]
    fn distant_caption_is_not_associated() {
        // Right cue and width, but far below the image (gap ≫ CAPTION_MAX_GAP_PT).
        let image_frame = Rect::new(50.0, 100.0, 200.0, 100.0);
        let mut blocks = vec![caption_para_block(
            "Figure 9: detached",
            Rect::new(55.0, 400.0, 190.0, 12.0),
        )];
        assert!(take_caption_for(&mut blocks, &image_frame).is_none());
        assert_eq!(blocks.len(), 1);
    }

    // ── V3c fix 2: drawn encadrés become paragraph borders/background ─────────

    /// A rect path (PDF user space), filled and/or stroked.
    fn rect_path(
        index: usize,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        fill: Option<[f64; 3]>,
        stroke: Option<[f64; 3]>,
    ) -> crate::content::vector::VectorPath {
        use crate::content::vector::{PathSeg, VectorPath};
        use crate::content::Bounds;
        VectorPath {
            fill_gradient: None,
            stroke_pattern: false,
            index,
            bounds: Some(Bounds {
                x,
                y,
                width: w,
                height: h,
            }),
            segments: vec![
                PathSeg::Move(x, y),
                PathSeg::Line(x + w, y),
                PathSeg::Line(x + w, y + h),
                PathSeg::Line(x, y + h),
                PathSeg::Close,
            ],
            fill,
            stroke,
            stroke_width: if stroke.is_some() { 1.0 } else { 0.0 },
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            dash: Vec::new(),
            dash_phase: 0.0,
            blend_mode: None,
            soft_masked: false,
            fill_rule: "nonzero".to_string(),
            line_cap: "butt".to_string(),
            line_join: "miter".to_string(),
            miter_limit: 10.0,
        }
    }

    #[test]
    fn a_stroked_encadre_becomes_paragraph_borders_and_is_consumed() {
        // Two body lines (x 72..~222, y 686..712) framed by a stroked rect a few
        // points outside the text box. The paragraph must carry four borders and
        // the rect must NOT survive as a standalone Shape block (no double-draw
        // — the same hygiene as underline rules).
        let runs = vec![
            run("first framed body line here", 72.0, 700.0, 12.0),
            run("second framed body line too", 72.0, 686.0, 12.0),
        ];
        let frame = rect_path(3, 66.0, 682.0, 170.0, 34.0, None, Some([0.0, 0.0, 0.0]));

        let mut ids = IdGen::default();
        let blocks = reconstruct_page(
            runs,
            std::slice::from_ref(&frame),
            &[],
            (0.0, 0.0, 612.0, 792.0),
            &mut ids,
            &[],
            None,
        );

        let para = blocks
            .iter()
            .find_map(|b| match &b.kind {
                BK::Paragraph(p) => Some(p),
                _ => None,
            })
            .expect("the framed lines stay a paragraph");
        assert!(
            para.style.borders.iter().all(Option::is_some),
            "four borders recovered, got {:?}",
            para.style.borders
        );
        assert_eq!(
            count_kind(&blocks, |k| matches!(k, BK::Shape(_))),
            0,
            "the claimed frame is consumed, not re-emitted as a Shape"
        );
    }

    #[test]
    fn a_shaded_paragraph_recovers_background_and_unrelated_boxes_survive() {
        // A gray filled rect hugs the two body lines → background; a second,
        // far-away filled box is unrelated page furniture and must survive as
        // a Shape block untouched.
        let runs = vec![
            run("first shaded body line here", 72.0, 700.0, 12.0),
            run("second shaded body line too", 72.0, 686.0, 12.0),
        ];
        let shading = rect_path(0, 68.0, 682.0, 172.0, 34.0, Some([0.85, 0.85, 0.85]), None);
        let furniture = rect_path(1, 400.0, 200.0, 80.0, 60.0, Some([0.2, 0.4, 0.6]), None);
        let vpaths = [shading, furniture];

        let mut ids = IdGen::default();
        let blocks = reconstruct_page(
            runs,
            &vpaths,
            &[],
            (0.0, 0.0, 612.0, 792.0),
            &mut ids,
            &[],
            None,
        );

        let para = blocks
            .iter()
            .find_map(|b| match &b.kind {
                BK::Paragraph(p) => Some(p),
                _ => None,
            })
            .expect("the shaded lines stay a paragraph");
        assert_eq!(
            para.style.background,
            Some([0.85, 0.85, 0.85]),
            "the hugging fill becomes the paragraph shading"
        );
        assert_eq!(
            count_kind(&blocks, |k| matches!(k, BK::Shape(_))),
            1,
            "the unrelated box survives as a Shape; the claimed one is consumed"
        );
    }

    // ── reading-order interleave of shapes (wave R7, objective #3) ────────────

    /// A non-ruling shape (a filled box) sitting *between* two paragraphs by its Y
    /// must be emitted between them in reading order, not appended after all the
    /// text. Single-column page: text order is unchanged, the figure slots in.
    #[test]
    fn a_shape_between_two_paragraphs_is_interleaved_by_y() {
        use crate::content::vector::{PathSeg, VectorPath};
        use crate::content::Bounds;

        // Two single-column paragraphs, a wide vertical gap between them; a filled
        // box (not a thin rule → survives as a Shape) sits in that gap.
        let runs = vec![
            run("First paragraph line one.", 72.0, 700.0, 12.0),
            run("First paragraph line two.", 72.0, 684.0, 12.0),
            run("Second paragraph way down.", 72.0, 560.0, 12.0),
            run("Second paragraph continues.", 72.0, 544.0, 12.0),
        ];
        // A 120×60 filled box centred in the gap (PDF user space y≈600..660).
        let box_shape = VectorPath {
            fill_gradient: None,
            stroke_pattern: false,
            index: 0,
            bounds: Some(Bounds {
                x: 72.0,
                y: 600.0,
                width: 120.0,
                height: 60.0,
            }),
            segments: vec![
                PathSeg::Move(72.0, 600.0),
                PathSeg::Line(192.0, 600.0),
                PathSeg::Line(192.0, 660.0),
                PathSeg::Line(72.0, 660.0),
                PathSeg::Close,
            ],
            fill: Some([0.8, 0.8, 0.8]),
            stroke: None,
            stroke_width: 0.0,
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            dash: Vec::new(),
            dash_phase: 0.0,
            blend_mode: None,
            soft_masked: false,
            fill_rule: "nonzero".to_string(),
            line_cap: "butt".to_string(),
            line_join: "miter".to_string(),
            miter_limit: 10.0,
        };

        let mut ids = IdGen::default();
        let blocks = reconstruct_page(
            runs,
            std::slice::from_ref(&box_shape),
            &[],
            (0.0, 0.0, 612.0, 792.0),
            &mut ids,
            &[],
            None,
        );

        // Expect three blocks: para, shape, para — in that vertical order.
        let kinds: Vec<&str> = blocks
            .iter()
            .map(|b| match &b.kind {
                BK::Paragraph(_) => "para",
                BK::Shape(_) => "shape",
                BK::Heading(_) => "heading",
                BK::Image(_) => "image",
                _ => "other",
            })
            .collect();
        let shape_pos = kinds.iter().position(|&k| k == "shape");
        let first_para = kinds.iter().position(|&k| k == "para");
        let last_para = kinds.iter().rposition(|&k| k == "para");
        assert!(
            shape_pos.is_some(),
            "the filled box survives as a Shape, got {kinds:?}"
        );
        let (shape_pos, first_para, last_para) =
            (shape_pos.unwrap(), first_para.unwrap(), last_para.unwrap());
        assert!(
            first_para < shape_pos && shape_pos < last_para,
            "the shape is read between the two paragraphs, got {kinds:?}"
        );
    }

    /// The body size is the size most of the TEXT is set in — a letterhead /
    /// footer sliced into many tiny 8pt runs must not out-vote the longer
    /// 10pt prose on a per-run median (that bias used to stamp the whole body
    /// text as headings via `size >= body×1.15`).
    #[test]
    fn body_font_size_weighs_characters_not_run_count() {
        let mut runs: Vec<ReconRun> = Vec::new();
        for i in 0..9 {
            let mut r = run("ab", 72.0, 800.0 - i as f64 * 10.0, 8.0);
            r.size = 8.0;
            runs.push(r);
        }
        for i in 0..3 {
            let mut r = run(
                "a long body prose run of many many characters in the page",
                72.0,
                600.0 - i as f64 * 14.0,
                10.0,
            );
            r.size = 10.0;
            runs.push(r);
        }
        assert_eq!(body_font_size(&runs, 12.0), 10.0);
    }

    /// An UNSTROKED fill covering (nearly) the whole page is the renderer's
    /// page background, not content: it must not become a Shape block (it
    /// used to blank the first exported page and drag the estimated margins
    /// to ~0).
    #[test]
    fn full_page_background_filter_only_drops_white_base_coat() {
        use crate::content::vector::{PathSeg, VectorPath};
        let bg = VectorPath {
            fill_gradient: None,
            stroke_pattern: false,
            index: 0,
            bounds: Some(crate::content::Bounds {
                x: 0.0,
                y: 0.0,
                width: 596.0,
                height: 842.0,
            }),
            segments: vec![
                PathSeg::Move(0.0, 0.0),
                PathSeg::Line(596.0, 0.0),
                PathSeg::Line(596.0, 842.0),
                PathSeg::Line(0.0, 842.0),
                PathSeg::Close,
            ],
            fill: Some([1.0, 1.0, 1.0]),
            stroke: None,
            stroke_width: 1.0,
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            dash: Vec::new(),
            dash_phase: 0.0,
            blend_mode: None,
            soft_masked: false,
            fill_rule: "nonzero".to_string(),
            line_cap: "butt".to_string(),
            line_join: "miter".to_string(),
            miter_limit: 10.0,
        };
        let dark = VectorPath {
            fill: Some([0.102, 0.102, 0.18]),
            ..bg.clone()
        };
        let runs = vec![run("du texte ordinaire", 72.0, 600.0, 12.0)];
        let mut ids = IdGen::default();
        let blocks = reconstruct_page(
            runs,
            &[bg],
            &[],
            (0.0, 0.0, 596.0, 842.0),
            &mut ids,
            &[],
            None,
        );
        assert!(
            !blocks.iter().any(|b| matches!(b.kind, BlockKind::Shape(_))),
            "full-page background fill must not survive as a Shape block"
        );
        assert!(
            blocks
                .iter()
                .any(|b| matches!(b.kind, BlockKind::Paragraph(_))),
            "the text still reconstructs"
        );

        let images = [PlacedImageRef {
            paint_index: None,
            opaque: true,
            resource: 1,
            x: 0.00004,
            y: 0.108,
            w: 596.0,
            h: 841.946,
        }];
        let dark_blocks = reconstruct_page(
            vec![run("du texte ordinaire", 72.0, 600.0, 12.0)],
            &[dark],
            &images,
            (0.0, 0.0, 596.0, 842.0),
            &mut IdGen::default(),
            &[],
            None,
        );
        assert!(
            dark_blocks.iter().any(|b| matches!(
                &b.kind,
                BlockKind::Shape(shape) if shape.fill == Some([0.102, 0.102, 0.18])
            )),
            "a dark full-page fill is real content, not an Office white base coat"
        );
        assert!(
            matches!(&dark_blocks[0].kind, BlockKind::Shape(shape) if shape.fill == Some([0.102, 0.102, 0.18])),
            "a page fill must paint before the page's text and images"
        );
    }

    // ── layered-text deduplication (pitch-deck shadow/glow copies) ───────────

    /// A shadow copy at a different size overlapping the body run is dropped;
    /// the body-sized run survives.
    #[test]
    fn deduplicate_runs_drops_shadow_copy_keeps_body() {
        let body = run("Quarterly Results", 72.0, 600.0, 12.0);
        let mut shadow = run("Quarterly Results", 71.0, 599.0, 18.0);
        shadow.w = body.w * 1.4;
        shadow.h = body.h * 1.4;
        let out = deduplicate_runs(vec![body.clone(), shadow]);
        assert_eq!(out.len(), 1, "shadow copy is removed");
        assert_eq!(out[0].size, 12.0, "the body-sized run survives");
    }

    #[test]
    fn deduplicate_runs_prefers_the_later_paint_layer_over_body_size() {
        let mut old = run("THE SOLUTION", 72.0, 600.0, 12.0);
        old.paint_index = Some(8);
        let mut final_layer = run("THE SOLUTION", 72.0, 598.0, 11.0);
        final_layer.paint_index = Some(78);
        let context = run(
            "ordinary body copy that establishes the body size",
            72.0,
            500.0,
            12.0,
        );
        let out = deduplicate_runs(vec![old, final_layer, context]);
        let kept = out.iter().find(|run| run.text == "THE SOLUTION").unwrap();
        assert_eq!(kept.paint_index, Some(78));
    }

    /// Two runs with identical text and position but the SAME size are NOT
    /// duplicates (legitimate reflowed / split-operator text).
    #[test]
    fn deduplicate_runs_keeps_same_size_overlaps() {
        let a = run("Hello", 72.0, 600.0, 12.0);
        let b = run("Hello", 72.0, 600.0, 12.0);
        let out = deduplicate_runs(vec![a, b]);
        assert_eq!(out.len(), 2, "same-size overlaps are preserved");
    }

    /// Runs with different text at overlapping positions are not duplicates.
    #[test]
    fn deduplicate_runs_keeps_different_text() {
        let a = run("Title", 72.0, 600.0, 24.0);
        let b = run("Subtitle", 72.0, 598.0, 14.0);
        let out = deduplicate_runs(vec![a, b]);
        assert_eq!(out.len(), 2, "different text is never deduplicated");
    }

    /// Non-overlapping runs with identical text and different sizes are kept
    /// (they are separate instances on the page, not layered effects).
    #[test]
    fn deduplicate_runs_keeps_non_overlapping_copies() {
        let a = run("Note", 72.0, 700.0, 10.0);
        let b = run("Note", 72.0, 400.0, 16.0);
        let out = deduplicate_runs(vec![a, b]);
        assert_eq!(out.len(), 2, "spatially separated copies survive");
    }

    /// Among three overlapping copies, only the one closest to body size
    /// survives; both decorative layers are dropped.
    #[test]
    fn deduplicate_runs_handles_triple_layer() {
        let small = run("Key Metric", 72.0, 600.0, 8.0);
        let body = run("Key Metric", 72.0, 600.0, 12.0);
        let large = run("Key Metric", 71.0, 599.0, 20.0);
        let out = deduplicate_runs(vec![small, body, large]);
        assert_eq!(out.len(), 1, "only one copy survives");
        assert_eq!(out[0].size, 12.0, "the body-sized copy wins");
    }

    /// An empty input produces an empty output without panicking.
    #[test]
    fn deduplicate_runs_empty_is_safe() {
        assert!(deduplicate_runs(Vec::new()).is_empty());
    }

    /// A single run passes through unchanged.
    #[test]
    fn deduplicate_runs_single_passthrough() {
        let r = run("Solo", 72.0, 600.0, 12.0);
        let out = deduplicate_runs(vec![r.clone()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text, "Solo");
    }

    #[test]
    fn duplicate_candidate_index_skips_unrelated_sparse_runs() {
        let runs: Vec<ReconRun> = (0..10_000)
            .map(|i| run(&format!("run-{i}"), 10.0, 10.0, 12.0))
            .collect();
        assert!(duplicate_candidate_pairs(&runs).is_empty());
    }

    #[test]
    fn duplicate_candidate_index_keeps_overlapping_textual_pair() {
        let runs = vec![
            run("same", 10.0, 100.0, 12.0),
            run("same", 11.0, 100.0, 24.0),
        ];
        assert_eq!(duplicate_candidate_pairs(&runs), vec![(0, 1)]);
    }

    #[test]
    fn fully_transparent_vector_path_never_becomes_an_opaque_shape() {
        let mut invisible = rect_path(7, 20.0, 20.0, 100.0, 40.0, Some([0.0, 0.0, 0.0]), None);
        invisible.fill_alpha = 0.0;
        invisible.stroke_alpha = 0.0;
        let blocks = reconstruct_page(
            Vec::new(),
            &[invisible],
            &[],
            (0.0, 0.0, 200.0, 200.0),
            &mut IdGen::default(),
            &[],
            None,
        );
        assert!(
            blocks.is_empty(),
            "zero-alpha paths must stay invisible: {blocks:?}"
        );
    }
}
