//! Stage 6 — **table reconstruction**. Two paths:
//!
//! 1. **Ruled tables.** Axis-aligned ruling lines (from
//!    [`page_vector_paths`](crate::Document::page_vector_paths), classified by
//!    [`ruling_orientation`](crate::recon::ruling_orientation)) define a cell
//!    grid: the distinct vertical rules give the column edges, the horizontal
//!    rules the row edges. Each text run is dropped into the cell its centre
//!    falls in; empty interior cells become spans of their left neighbour.
//! 2. **Borderless fallback.** With no rules, cluster run start-x into column
//!    anchors and band rows by baseline — but only **promote** to a table when
//!    ≥ 2 rows share ≥ 2 consistent column anchors, so ordinary prose (which
//!    lands in a single column) is never mistaken for a table.
//!
//! [`plan_tables`] decides, up front, which lines and which painted paths each
//! table consumes; `reconstruct_page` then skips those when emitting prose and
//! shapes, and calls [`build_table`] to materialise the [`Table`] block.

use std::collections::BTreeSet;

use super::lines::ReconLine;
use super::{median, ruling_orientation, run_char_style, runs_rotation, IdGen, ReconRun, Ruling};
use crate::content::{vector::VectorPath, Bounds};
use crate::model::{
    geom::Rotation, Align, Block, BlockKind, BorderStyle, Cell, ParaBorder, Paragraph,
    ParagraphStyle, Rect, Row, Table,
};

/// A table the planner found: its grid edges (PDF user space), the line indices
/// it covers, the painted-path indices that drew its rules, and the line it
/// starts at (smallest covered index, in reading order).
#[derive(Debug, Clone)]
pub struct PlannedTable {
    /// Column edges (X), ascending — `cols.len() - 1` columns.
    cols: Vec<f64>,
    /// Row edges (Y), descending (top first) — `rows.len() - 1` rows.
    rows: Vec<f64>,
    /// Whether the grid came from ruling lines (`true`) or the borderless
    /// fallback (`false`); drives the emitted [`BorderStyle`].
    ruled: bool,
    covered_lines: BTreeSet<usize>,
    used_paths: BTreeSet<usize>,
    start_line: usize,
    /// Raw horizontal rule segments `(y, x0, x1)` that drew the grid (ruled only;
    /// empty for the borderless fallback). Used by [`build_table`] to detect a
    /// **missing interior rule** ⇒ a merged (spanning) cell. Keeping the segments
    /// (not just the clustered edges) is what lets us tell "edge exists but this
    /// row has no rule along it" apart from "edge exists everywhere".
    h_segs: Vec<(f64, f64, f64)>,
    /// Raw vertical rule segments `(x, y0, y1)` (ruled only; empty otherwise).
    v_segs: Vec<(f64, f64, f64)>,
    /// Per-column horizontal alignment, `cols.len() - 1` entries (one per column).
    /// Borderless tables fill this from the detected anchor type (left-edge vs
    /// right-edge clustering); ruled tables leave it `Align::Left` (their cells
    /// are placed by centre and carry no alignment evidence). Drives the cell
    /// [`ParagraphStyle::align`] so a right-aligned numeric column round-trips as
    /// right-aligned. Length is kept in lock-step with `cols` by construction.
    col_align: Vec<Align>,
    /// Logical reading orientation of the table. `D0` for an ordinary upright
    /// table; a cardinal rotation when the table sits on a rotated page (or its
    /// region's text reads along a rotated axis). `cols`/`rows`/`*_segs` are then
    /// expressed in the table's **logical** frame (reading-X ascending in `cols`,
    /// reading-Y descending in `rows`), and [`build_table`] both honours this
    /// orientation on the emitted [`Block::rotation`] and projects each run into
    /// the logical frame before dropping it into a cell. `D0` ⇒ the logical frame
    /// is the identity, so every upright table is byte-identical to before.
    rotation: Rotation,
    /// Optional explicit `(col_span, row_span)` per `(row, col)` slot, row-major
    /// over the `rows.len()-1 × cols.len()-1` grid. **Borderless** tables fill
    /// this from text geometry (a block whose extent covers several column/row
    /// bands), since they carry no rules to infer merges from; **ruled** tables
    /// leave it empty and let [`build_table`] infer spans from missing interior
    /// rules instead. Empty ⇒ rule-inference (or plain 1×1) governs, so ruled and
    /// upright tables are unchanged.
    spans: Vec<(u16, u16)>,
    /// For a **rotated** table only: the runs to materialise, already re-grouped
    /// into reading-order lines in the table's own logical frame (the caller's
    /// Y-banded `lines` mis-group rotated text, so a rotated table carries its own
    /// projected lines). When non-empty, [`build_table`] iterates these instead of
    /// the caller's `lines[covered_lines]`; their boxes are already in the logical
    /// frame, matching `cols`/`rows`, so cell placement is unchanged. Empty for an
    /// upright (`D0`) table ⇒ the caller's lines are used exactly as before.
    own_lines: Vec<ReconLine>,
    /// Filled background rectangles that back the grid (a shaded header row, a
    /// zebra-striped body, a tint behind a totals cell), in the **same frame** as
    /// `cols`/`rows` (the planner captures them from the page's painted paths,
    /// which `plan_rotated` has already projected into the logical frame). Used by
    /// [`build_table`] to (a) set a cell's [`Cell::shading`] and (b) detect a
    /// **shaded header row** (gap #75, sub-item 2). Empty for the borderless
    /// fallback (no painted-path access) ⇒ those tables are unchanged.
    shadings: Vec<Shade>,
}

/// A captured filled background rectangle plus its RGB colour and source painted-
/// path index. Coordinates are in the owning [`PlannedTable`]'s frame (PDF user
/// space for an upright table; the logical frame for a planned-rotated one), so
/// they compare directly against `cols`/`rows`. `path` lets [`build_table`] claim
/// the fill as consumed so the page does not also emit it as a standalone shape.
#[derive(Debug, Clone, Copy)]
struct Shade {
    /// Left/right X edges (ascending) of the filled rect.
    x0: f64,
    x1: f64,
    /// Bottom/top Y edges (ascending) of the filled rect.
    y0: f64,
    y1: f64,
    /// Fill colour, RGB `0.0..=1.0`.
    color: [f64; 3],
    /// Originating painted-path index (added to the table's `used_paths`).
    path: usize,
}

impl Shade {
    /// Fraction of the cell rect `[cx0,cx1] × [cy0,cy1]` (Y ascending) this shade
    /// covers, `0.0..=1.0`. Used to decide whether the shade backs the cell.
    fn coverage(&self, cx0: f64, cx1: f64, cy0: f64, cy1: f64) -> f64 {
        let ix = (self.x1.min(cx1) - self.x0.max(cx0)).max(0.0);
        let iy = (self.y1.min(cy1) - self.y0.max(cy0)).max(0.0);
        let cell_area = (cx1 - cx0).max(0.0) * (cy1 - cy0).max(0.0);
        if cell_area <= 0.0 {
            return 0.0;
        }
        (ix * iy) / cell_area
    }
}

/// The set of tables planned for a page, with helpers `reconstruct_page` uses to
/// interleave tables with prose and shapes.
#[derive(Debug, Clone, Default)]
pub struct TablePlan {
    tables: Vec<PlannedTable>,
}

impl TablePlan {
    /// The table that starts at `line_idx`, if any (cloned, no mutation).
    pub fn take_if_starts_at(&self, line_idx: usize) -> Option<PlannedTable> {
        self.tables
            .iter()
            .find(|t| t.start_line == line_idx)
            .cloned()
    }

    /// Whether `line_idx` is covered by a table but is *not* its start line (so
    /// it should be skipped, not re-emitted).
    pub fn is_consumed(&self, line_idx: usize) -> bool {
        self.tables
            .iter()
            .any(|t| t.start_line != line_idx && t.covered_lines.contains(&line_idx))
    }

    /// Whether painted path `index` was used as a table rule.
    pub fn uses_path(&self, index: usize) -> bool {
        self.tables.iter().any(|t| t.used_paths.contains(&index))
    }
}

// ── rotated-table support: the logical reading frame ─────────────────────────
//
// PDF text on a rotated page is still reported with **axis-aligned** bounding
// boxes (`x/y/w/h`), but its *reading* axes are rotated: a 90°-CCW table's
// columns advance up the page (+Y) and its rows stack across it (+X). Every
// heuristic here (cluster start-x into columns, band baselines into rows, drop a
// run's centre into a cell) assumes the upright convention. Rather than
// special-case each, we project all geometry into a **logical frame** whose
// reading-X runs left→right and reading-Y runs bottom→top exactly as for an
// upright page, run the unchanged planners there, then un-project the grid edges
// back to PDF space so `build_table` (which places runs by centre, in PDF space)
// works as before. For `Rotation::D0` the frame is the identity, so upright
// tables are byte-for-byte unchanged.

/// A rotation-aware mapping between PDF user space (axis-aligned boxes, origin
/// bottom-left) and the table's **logical reading frame** (reading-X →, reading-Y
/// ↑). Only the four cardinal rotations are modelled; any other orientation
/// (free-form `Deg`) is treated as upright (`D0`) so an arbitrarily-skewed region
/// never mis-projects — it simply falls back to the prior upright behaviour.
#[derive(Clone, Copy)]
struct LogicalFrame {
    rotation: Rotation,
}

impl LogicalFrame {
    fn new(rotation: Rotation) -> Self {
        let rotation = match rotation {
            Rotation::D90 | Rotation::D180 | Rotation::D270 => rotation,
            _ => Rotation::D0,
        };
        LogicalFrame { rotation }
    }

    /// The logical reading-X span `[lo, hi]` of a PDF box `[x, x+w] × [y, y+h]`.
    /// Reading-X is the direction successive glyphs of a line advance: +X (D0),
    /// +Y (D90), −X (D180), −Y (D270).
    fn lx(&self, x: f64, y: f64, w: f64, h: f64) -> (f64, f64) {
        match self.rotation {
            Rotation::D0 => (x, x + w),
            Rotation::D90 => (y, y + h),
            Rotation::D180 => (-(x + w), -x),
            Rotation::D270 => (-(y + h), -y),
            Rotation::Deg(_) => (x, x + w),
        }
    }

    /// The logical reading-Y span `[lo, hi]` of a PDF box. Reading-Y is the
    /// down-the-page direction (rows stack in **decreasing** reading-Y); the span
    /// is returned `lo ≤ hi` and a higher logical-Y is "earlier" (top) — matching
    /// the upright convention where the first row has the largest Y.
    fn ly(&self, x: f64, y: f64, w: f64, h: f64) -> (f64, f64) {
        match self.rotation {
            Rotation::D0 => (y, y + h),
            // D90 reads up the page, so the page's +X is "down the lines": a
            // larger X is a later row ⇒ negate so the first row has the largest
            // logical-Y.
            Rotation::D90 => (-(x + w), -x),
            Rotation::D180 => (-(y + h), -y),
            Rotation::D270 => (x, x + w),
            Rotation::Deg(_) => (y, y + h),
        }
    }

    /// Map a single PDF point to its logical `(reading_x, reading_y)`.
    fn point(&self, x: f64, y: f64) -> (f64, f64) {
        match self.rotation {
            Rotation::D0 => (x, y),
            Rotation::D90 => (y, -x),
            Rotation::D180 => (-x, -y),
            Rotation::D270 => (-y, x),
            Rotation::Deg(_) => (x, y),
        }
    }

    /// Inverse of [`point`]: map a logical `(reading_x, reading_y)` back to a PDF
    /// point. Used to un-project clustered grid edges into PDF space.
    fn inv_point(&self, lx: f64, ly: f64) -> (f64, f64) {
        match self.rotation {
            Rotation::D0 => (lx, ly),
            Rotation::D90 => (-ly, lx),
            Rotation::D180 => (-lx, -ly),
            Rotation::D270 => (ly, -lx),
            Rotation::Deg(_) => (lx, ly),
        }
    }
}

/// Plan the page's tables from its lines and painted paths. Ruled tables take
/// precedence; the borderless fallback runs over the lines no ruled table
/// claimed.
///
/// The page's dominant text orientation is detected first: an **upright** page
/// (the overwhelming common case) is planned directly on the caller's lines, so
/// nothing changes. A **cardinally-rotated** page (its body text reads along a
/// 90/180/270° axis — a rotated `/Rotate` page or a sideways insert) is planned
/// in a *logical reading frame* so its columns/rows project along the rotated
/// axes, and each table carries that rotation through to its emitted block.
pub fn plan_tables(
    lines: &[ReconLine],
    vpaths: &[VectorPath],
    ignore_paths: &BTreeSet<usize>,
) -> TablePlan {
    if lines.is_empty() {
        return TablePlan::default();
    }

    // The orientation a table on this page should reconstruct with: the dominant
    // baseline rotation of all the page's runs. `D0` ⇒ the ordinary upright path
    // (byte-identical to before). A cardinal rotation routes through the logical
    // frame; a free-form `Deg` falls back to upright (`LogicalFrame::new`).
    let page_runs: Vec<ReconRun> = lines.iter().flat_map(|l| l.runs.iter().cloned()).collect();
    let frame = LogicalFrame::new(runs_rotation(&page_runs));
    if matches!(frame.rotation, Rotation::D0) {
        return plan_upright(lines, vpaths, ignore_paths);
    }
    plan_rotated(lines, vpaths, ignore_paths, frame)
}

/// The upright planner: ruled tables first (gated against form layouts), then the
/// borderless fallback over the still-free lines. This is the original
/// `plan_tables` body verbatim; `plan_tables` now only dispatches to it for an
/// upright page.
fn plan_upright(
    lines: &[ReconLine],
    vpaths: &[VectorPath],
    ignore_paths: &BTreeSet<usize>,
) -> TablePlan {
    let mut plan = TablePlan::default();

    // Rules and filled background rectangles are collected once; the fills feed
    // BOTH the ruled planner (shaded header/zebra detection) and — fix V3b-6 —
    // the borderless fallback, whose tables used to lose their backgrounds.
    let (h_rules, v_rules, fills) = collect_rulings(vpaths, ignore_paths);

    // A ruled candidate is only accepted if it looks like a real *data* table
    // and not a **form** layout (dense rules that merely separate fields). When
    // rejected, its lines are left free so they flow back to the normal prose
    // pipeline (headings / paragraphs) instead of being swallowed by a giant,
    // mostly-empty grid. See [`passes_table_sanity`]. Two tables stacked on one
    // page each come back as their own grid (the rules are segmented into vertical
    // bands first), so each is gated and kept independently — neither is lost to a
    // fused englobing grid.
    for t in plan_ruled_all(lines, &h_rules, &v_rules, &fills) {
        if passes_table_sanity(&t, lines) {
            plan.tables.push(t);
        }
    }

    // Borderless fallback over lines not already covered (also segmented into
    // vertical regions, one grid per region).
    let claimed: BTreeSet<usize> = plan
        .tables
        .iter()
        .flat_map(|t| t.covered_lines.iter().copied())
        .collect();
    let free: Vec<usize> = (0..lines.len()).filter(|i| !claimed.contains(i)).collect();
    for t in plan_borderless_all(lines, &free, &fills) {
        if passes_table_sanity(&t, lines) && !spans_independent_panels(&t, lines, vpaths) {
            plan.tables.push(t);
        }
    }
    plan
}

/// Reject a borderless grid that joins text from two independent filled panels.
/// Ruled tables are exempt: their painted grid is direct evidence of tabular
/// structure. A grid contained in either panel is likewise unaffected.
fn spans_independent_panels(
    table: &PlannedTable,
    lines: &[ReconLine],
    paths: &[VectorPath],
) -> bool {
    if table.ruled {
        return false;
    }
    let panels: Vec<Bounds> = paths
        .iter()
        .filter(|path| path.fill.is_some())
        .filter_map(|path| path.bounds)
        .filter(|bounds| bounds.width >= 40.0 && bounds.height >= 40.0)
        .collect();
    let contains_text = |panel: &Bounds| {
        table.covered_lines.iter().any(|&i| {
            lines[i].runs.iter().any(|run| {
                let x = run.x + run.w / 2.0;
                let y = run.y + run.h / 2.0;
                x >= panel.x
                    && x <= panel.x + panel.width
                    && y >= panel.y
                    && y <= panel.y + panel.height
            })
        })
    };
    for panel in &panels {
        let straddles_a_text_line = table.covered_lines.iter().any(|&i| {
            lines[i]
                .runs
                .iter()
                .fold((false, false), |(inside, outside), run| {
                    let x = run.x + run.w / 2.0;
                    let y = run.y + run.h / 2.0;
                    let contained = x >= panel.x
                        && x <= panel.x + panel.width
                        && y >= panel.y
                        && y <= panel.y + panel.height;
                    (inside || contained, outside || !contained)
                })
                == (true, true)
        });
        if straddles_a_text_line {
            return true;
        }
    }
    for (i, left) in panels.iter().enumerate() {
        for right in &panels[i + 1..] {
            let disjoint_x = left.x + left.width < right.x || right.x + right.width < left.x;
            let overlap_y =
                (left.y + left.height).min(right.y + right.height) - left.y.max(right.y);
            let coexist = overlap_y >= left.height.min(right.height) * 0.5;
            if disjoint_x && coexist && contains_text(left) && contains_text(right) {
                return true;
            }
        }
    }
    false
}

/// Plan tables on a **cardinally-rotated** page. Every run box and ruling segment
/// is projected into the logical reading frame (where the table is upright), the
/// unchanged upright planners run there, and each resulting grid is mapped back so
/// it materialises against the **original** lines:
///
/// * `cols`/`rows`/`*_segs` stay in **logical** space and the table carries
///   `frame.rotation`; the runs it materialises (`own_lines`) are *also* in the
///   logical frame, so [`build_table`]'s centre-into-cell placement lines up and
///   the emitted block is oriented with `frame.rotation`;
/// * `covered_lines`/`start_line` are recomputed in **original**-line index space
///   (by PDF-extent containment) so `reconstruct_page`'s skip/emit bookkeeping is
///   unaffected;
/// * the table keeps its own projected, reading-order `own_lines` (the caller's
///   Y-banded `lines` mis-group rotated text), which is what gets materialised.
fn plan_rotated(
    lines: &[ReconLine],
    vpaths: &[VectorPath],
    ignore_paths: &BTreeSet<usize>,
    frame: LogicalFrame,
) -> TablePlan {
    // Project every run into the logical frame, then regroup into reading-order
    // lines there (banding by the now-correct logical centre-Y).
    let proj_runs: Vec<ReconRun> = lines
        .iter()
        .flat_map(|l| l.runs.iter())
        .map(|r| project_run(r, &frame))
        .collect();
    let proj_lines = super::lines::group_into_lines(&proj_runs);

    // Project the ruling paths the same way: a horizontal rule stays horizontal in
    // the logical frame for D0/D180 and becomes the *other* axis for D90/D270, so
    // we rebuild VectorPaths whose bounds/segments are the projected box. The path
    // index is preserved so `used_paths` still refers to the real page path.
    let proj_paths: Vec<VectorPath> = vpaths.iter().map(|p| project_path(p, &frame)).collect();

    // Plan in projected space exactly as upright. The returned tables index
    // `proj_lines`; we keep those projected tables so we can both (a) compute the
    // free set for the borderless pass and (b) finalise each into a rotated table.
    // Fills are collected from the projected paths so their rects line up with
    // the (also-logical) grid edges.
    let (h_rules, v_rules, fills) = collect_rulings(&proj_paths, ignore_paths);
    let mut ruled: Vec<PlannedTable> = Vec::new();
    for t in plan_ruled_all(&proj_lines, &h_rules, &v_rules, &fills) {
        if passes_table_sanity(&t, &proj_lines) {
            ruled.push(t);
        }
    }
    let claimed: BTreeSet<usize> = ruled
        .iter()
        .flat_map(|t| t.covered_lines.iter().copied())
        .collect();
    let free: Vec<usize> = (0..proj_lines.len())
        .filter(|i| !claimed.contains(i))
        .collect();
    let mut borderless: Vec<PlannedTable> = Vec::new();
    for t in plan_borderless_all(&proj_lines, &free, &fills) {
        if passes_table_sanity(&t, &proj_lines) {
            borderless.push(t);
        }
    }

    let mut plan = TablePlan::default();
    for t in ruled.into_iter().chain(borderless) {
        plan.tables
            .push(finalize_rotated(t, lines, &proj_lines, frame));
    }
    plan
}

/// Clone a run with its bounding box rewritten into the logical frame: the
/// projected reading-X/reading-Y spans become the new axis-aligned `x/y/w/h`, and
/// the run's baseline `rotation` is zeroed (it is upright *in* the logical frame).
/// Text, size, style and `source_index` are preserved so the materialised cell is
/// unchanged but its geometry is now upright.
fn project_run(run: &ReconRun, frame: &LogicalFrame) -> ReconRun {
    let (lx0, lx1) = frame.lx(run.x, run.y, run.w, run.h);
    let (ly0, ly1) = frame.ly(run.x, run.y, run.w, run.h);
    ReconRun {
        x: lx0,
        y: ly0,
        w: (lx1 - lx0).abs(),
        h: (ly1 - ly0).abs(),
        rotation: 0.0,
        ..run.clone()
    }
}

/// Clone a ruling path with its bounds and segment points projected into the
/// logical frame, so [`ruling_orientation`] classifies it along the rotated axes.
/// The path `index` is preserved (so `used_paths` still names the real page path);
/// only the geometry is transformed. Fills/strokes are carried unchanged — only
/// the bounds and segment coordinates matter to the ruling classifier.
fn project_path(path: &VectorPath, frame: &LogicalFrame) -> VectorPath {
    use crate::content::vector::PathSeg;
    use crate::content::Bounds;
    let mut out = path.clone();
    if let Some(b) = path.bounds {
        let (lx0, lx1) = frame.lx(b.x, b.y, b.width, b.height);
        let (ly0, ly1) = frame.ly(b.x, b.y, b.width, b.height);
        out.bounds = Some(Bounds {
            x: lx0.min(lx1),
            y: ly0.min(ly1),
            width: (lx1 - lx0).abs(),
            height: (ly1 - ly0).abs(),
        });
    }
    out.segments = path
        .segments
        .iter()
        .map(|seg| match *seg {
            PathSeg::Move(x, y) => {
                let (px, py) = frame.point(x, y);
                PathSeg::Move(px, py)
            }
            PathSeg::Line(x, y) => {
                let (px, py) = frame.point(x, y);
                PathSeg::Line(px, py)
            }
            PathSeg::Cubic(x0, y0, x1, y1, x2, y2) => {
                let (a, b) = frame.point(x0, y0);
                let (c, d) = frame.point(x1, y1);
                let (e, f) = frame.point(x2, y2);
                PathSeg::Cubic(a, b, c, d, e, f)
            }
            PathSeg::Close => PathSeg::Close,
        })
        .collect();
    out
}

/// Turn a table planned in the **logical** frame into a rotated table that
/// materialises against the caller's original lines. `cols`/`rows`/`*_segs` stay
/// logical (so [`build_table`]'s placement, run through the same frame, lines up);
/// the table records `frame.rotation` and its own projected reading-order lines,
/// and `covered_lines`/`start_line` are recomputed in **original**-line index
/// space by PDF-extent containment so the page's skip/emit bookkeeping is correct.
fn finalize_rotated(
    mut table: PlannedTable,
    orig_lines: &[ReconLine],
    proj_lines: &[ReconLine],
    frame: LogicalFrame,
) -> PlannedTable {
    table.rotation = frame.rotation;
    // Keep the projected lines this table covers (reading-order, upright) — they
    // are what `build_table` materialises, not the caller's Y-banded lines.
    table.own_lines = table
        .covered_lines
        .iter()
        .filter_map(|&i| proj_lines.get(i).cloned())
        .collect();

    // The table's PDF-space extent: un-project the four logical-grid corners.
    let (lx0, lx1) = (
        *table.cols.first().unwrap_or(&0.0),
        *table.cols.last().unwrap_or(&0.0),
    );
    let (ly_top, ly_bot) = (
        *table.rows.first().unwrap_or(&0.0),
        *table.rows.last().unwrap_or(&0.0),
    );
    let corners = [
        frame.inv_point(lx0, ly_top),
        frame.inv_point(lx1, ly_top),
        frame.inv_point(lx0, ly_bot),
        frame.inv_point(lx1, ly_bot),
    ];
    let (mut px_lo, mut px_hi, mut py_lo, mut py_hi) = (
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
    );
    for &(x, y) in &corners {
        px_lo = px_lo.min(x);
        px_hi = px_hi.max(x);
        py_lo = py_lo.min(y);
        py_hi = py_hi.max(y);
    }

    // Original lines whose centre lands inside that PDF box are the ones this table
    // consumes (so they are skipped by the prose pass and the table is emitted at
    // the first of them in reading order).
    let covered: BTreeSet<usize> = (0..orig_lines.len())
        .filter(|&i| {
            let l = &orig_lines[i];
            let cx = l.x + l.w / 2.0;
            let cy = l.center_y();
            cx >= px_lo - 1.0 && cx <= px_hi + 1.0 && cy >= py_lo - 1.0 && cy <= py_hi + 1.0
        })
        .collect();
    table.start_line = covered.iter().copied().min().unwrap_or(table.start_line);
    table.covered_lines = covered;
    table
}

// ── form-vs-table guardrails ─────────────────────────────────────────────────
//
// A cerfa-style **form** is drawn with many short ruling segments that fence off
// input fields. Clustered naively, those rules synthesise a huge grid (e.g.
// 15×47 on one A4 page) whose cells are mostly empty and whose labels/intro
// prose get vacuumed into cells — so the editor can no longer treat that text as
// paragraphs/headings. A genuine *data* table, by contrast, is compact, has few
// columns, and its cells are mostly filled. These geometric thresholds, all
// calibrated against real fixtures (data tables: rib 16×4 @63%, permis 4×8 @31%;
// forms: s3705 15×47 @14% / 6×16 @24%, s1106 17×16 @21% / 18×42 @7%), reject the
// form layouts while preserving the data tables.

// Discriminating a *data table* from a *form* is, for **small** grids, the proven
// fill test (a small dense grid is a table; a small fence is a form), and for
// **large** grids, **structural evidence** — a real table, however wide, long or
// sparse (financial sheets, schedules, matrices), has *most of its rows
// consistently spanning several columns*, whereas a form's field fences leave most
// rows single-column. The previous flat caps dropped legitimate large/sparse
// tables purely for size; here those caps only delimit the *small* regime, and a
// grid past them is admitted when it is structurally table-like (not merely big).
// Calibrated against the same fixtures — data tables: rib 16×4 @63%, permis 4×8
// @31% (both in-cap, dense ⇒ kept by fill); forms: s3705 15×47 @14% / 6×16 @24%,
// s1106 17×16 @21% / 18×42 @7% (in-cap small ones fail fill; out-of-cap wide ones
// fail the structural test because their rows are overwhelmingly single-column).

/// Upper bound of the **small-grid** regime (columns). At or below this a grid is
/// judged by the fill test alone (the original, fixture-calibrated behaviour). A
/// wider grid must instead clear the structural test. Forms here have 15–47
/// columns; the genuine tables have 4 and 16 — so `14` keeps every real small
/// table in the fill regime while pushing form-width grids onto the structural
/// test they cannot pass.
const SMALL_TABLE_MAX_COLS: usize = 14;

/// Upper bound of the small-grid regime (total cells). Mirrors `SMALL_TABLE_MAX_COLS`
/// for tall-but-narrow grids: a grid larger than this is judged structurally even
/// if its column count is modest, catching a tall form that stays under the column
/// cap. Genuine small tables here are 64 and 32 cells.
const SMALL_TABLE_MAX_CELLS: usize = 160;

/// Generous *pathological-size* ceiling on columns — only to bound runaway grids,
/// far above any real table. A grid past this is structural noise, never a table,
/// regardless of how its (few) rows look.
const MAX_TABLE_COLS: usize = 64;

/// Generous pathological-size ceiling on total cells. Real large tables (a dense
/// schedule/matrix flattened onto one page) can hold many hundreds of cells; only
/// a runaway grid exceeds this.
const MAX_TABLE_CELLS: usize = 4096;

/// Minimum fraction of cells that must carry text for a **small** grid to be a
/// table. Form grids are mostly empty fences (7–24 % filled in-fixture); data
/// tables are dense (31 % and 63 %). `0.28` sits in the gap with margin — the
/// original threshold, preserved for the small regime so small forms are still
/// rejected.
const MIN_FILL_RATIO: f64 = 0.28;

/// A row is **structured** when it populates at least this many distinct columns —
/// the signature of a real table row (label + ≥ 1 value) versus a form's single
/// field label. The structural test counts these.
const STRUCTURED_ROW_MIN_COLS: usize = 2;

/// Minimum fraction of a **large** grid's rows that must be structured for it to
/// be admitted as a table. A real large table populates (nearly) every row across
/// several columns (fraction ≈ 1.0); a large form leaves most rows single-column
/// (fraction well below this). `0.5` sits in the gap with margin: a table tolerates
/// some single-column rows (a section header, a totals line), a form cannot reach it.
const MIN_STRUCTURED_ROW_RATIO: f64 = 0.5;

/// Whether a planned grid looks like a real **data table** rather than a **form**
/// layout. Two regimes: a **small** grid (within `SMALL_TABLE_MAX_*`) is kept iff
/// it is reasonably filled (`MIN_FILL_RATIO`) — the original behaviour, so small
/// dense tables are kept and small forms rejected. A **larger** grid is no longer
/// dropped for size; instead it must show **structural** evidence — the majority
/// of its rows consistently span several columns (`MIN_STRUCTURED_ROW_RATIO`),
/// which a wide/long/sparse real table satisfies and a field-fence form does not.
/// A pathological-size ceiling guards against runaway grids either way.
fn passes_table_sanity(table: &PlannedTable, lines: &[ReconLine]) -> bool {
    let n_cols = table.cols.len().saturating_sub(1);
    let n_rows = table.rows.len().saturating_sub(1);
    if n_cols == 0 || n_rows == 0 {
        return false;
    }
    if n_cols > MAX_TABLE_COLS || n_cols.saturating_mul(n_rows) > MAX_TABLE_CELLS {
        return false; // pathological size — never a table.
    }

    let stats = grid_structure(table, lines);
    if stats.total == 0 {
        return false;
    }

    let is_small =
        n_cols <= SMALL_TABLE_MAX_COLS && n_cols.saturating_mul(n_rows) <= SMALL_TABLE_MAX_CELLS;
    if is_small {
        // Small regime: the proven fill test. Small dense grid ⇒ table; small
        // fence ⇒ form.
        return (stats.filled as f64) / (stats.total as f64) >= MIN_FILL_RATIO;
    }

    // Large regime: admit only on structural evidence. The rows must consistently
    // span several columns — at least two such rows, and a majority of all rows —
    // which a real wide/sparse table has and a form does not. This is what lets a
    // legitimate 20-column / 200-cell sheet through where the flat caps dropped it.
    stats.structured_rows >= 2
        && (stats.structured_rows as f64) / (n_rows as f64) >= MIN_STRUCTURED_ROW_RATIO
}

/// Structural summary of how a planned grid's text populates its cells: the count
/// of cells carrying text (`filled`) over `total`, and how many rows are
/// **structured** (populate ≥ [`STRUCTURED_ROW_MIN_COLS`] distinct columns). Runs
/// are dropped by centre exactly as [`build_table`] places them, so the summary
/// reflects the materialised table.
struct GridStructure {
    filled: usize,
    total: usize,
    structured_rows: usize,
}

fn grid_structure(table: &PlannedTable, lines: &[ReconLine]) -> GridStructure {
    let n_cols = table.cols.len().saturating_sub(1);
    let n_rows = table.rows.len().saturating_sub(1);
    let total = n_cols.saturating_mul(n_rows);
    if total == 0 {
        return GridStructure {
            filled: 0,
            total: 0,
            structured_rows: 0,
        };
    }
    let mut occupied = vec![false; total];
    for line in table_lines(table, lines) {
        for run in &line.runs {
            if run.text.trim().is_empty() {
                continue;
            }
            let cx = run.x + run.w / 2.0;
            let cy = run.y + run.h / 2.0;
            if let (Some(c), Some(r)) = (col_of(&table.cols, cx), row_of(&table.rows, cy)) {
                occupied[r * n_cols + c] = true;
            }
        }
    }
    let filled = occupied.iter().filter(|&&o| o).count();
    let structured_rows = (0..n_rows)
        .filter(|&r| {
            (0..n_cols).filter(|&c| occupied[r * n_cols + c]).count() >= STRUCTURED_ROW_MIN_COLS
        })
        .count();
    GridStructure {
        filled,
        total,
        structured_rows,
    }
}

/// The lines a planned table materialises, already in the same coordinate frame
/// as its `cols`/`rows`. A **rotated** table carries its own reading-order lines
/// in the *logical* frame (`own_lines`), matching its logical grid edges; an
/// upright table iterates the caller's `lines` at its `covered_lines` indices.
/// Either way the run boxes line up with `cols`/`rows`, so the placement code
/// (centre → cell) is identical and the grid is consistent.
fn table_lines<'a>(
    table: &'a PlannedTable,
    lines: &'a [ReconLine],
) -> Box<dyn Iterator<Item = &'a ReconLine> + 'a> {
    if !table.own_lines.is_empty() {
        Box::new(table.own_lines.iter())
    } else {
        Box::new(
            table
                .covered_lines
                .iter()
                .filter_map(move |&li| lines.get(li)),
        )
    }
}

/// Build a [`Table`] block from a planned table. Runs are dropped into the cell
/// their centre lands in; empty interior cells are merged left as spans.
pub fn build_table(
    table: &PlannedTable,
    lines: &[ReconLine],
    ids: &mut IdGen,
    to_frame: impl Fn(f64, f64, f64, f64) -> Rect,
) -> Option<Block> {
    let n_cols = table.cols.len().saturating_sub(1);
    let n_rows = table.rows.len().saturating_sub(1);
    if n_cols == 0 || n_rows == 0 {
        return None;
    }
    let direction = crate::text::document_language(
        table_lines(table, lines)
            .flat_map(|line| line.runs.iter())
            .map(|run| run.text.as_str()),
    )
    .direction;

    // Cell content accumulators. Each cell keeps its physical **text lines** (gap
    // #75, sub-item 1): the legacy single-`String` per cell flattened a multi-line
    // / multi-paragraph cell (a wrapped description, two stacked paragraphs) into
    // one run, losing the paragraph structure the model's `Cell::blocks: Vec<Block>`
    // can carry. We now group a cell's lines into one or more paragraph blocks at
    // emit time. A cell that holds a single line (the overwhelmingly common case)
    // still yields exactly one paragraph, byte-identical to before.
    let mut grid: Vec<Vec<Vec<CellLine>>> = (0..n_rows)
        .map(|_| (0..n_cols).map(|_| Vec::new()).collect())
        .collect();

    for line in table_lines(table, lines) {
        // Accumulate THIS source line's contribution per cell, then flush each as a
        // single `CellLine`. A source line shares one baseline, so the gap-aware
        // run join (multi-font split words like `"ENFANT"`+`"S"` → `"ENFANTS"`)
        // happens within the line; the wrap to the next line always opens a new
        // `CellLine` (and, downstream, a paragraph split when the gap is large).
        let mut per_cell: std::collections::BTreeMap<(usize, usize), CellLine> =
            std::collections::BTreeMap::new();
        // Per (row,col): the previous run's right edge, height, and trailing-ws
        // flag — drives the gap-aware space synthesis within this source line.
        let mut prev: std::collections::BTreeMap<(usize, usize), (f64, f64, bool)> =
            std::collections::BTreeMap::new();
        // The line builder stores runs visually (left→right). An RTL table reads
        // them in the opposite order, including numeric/punctuation-only cells
        // that carry no strong character from which to infer that direction.
        let ordered_runs: Vec<&ReconRun> = if direction == crate::text::Direction::Rtl {
            line.runs.iter().rev().collect()
        } else {
            line.runs.iter().collect()
        };
        for run in ordered_runs {
            let cx = run.x + run.w / 2.0;
            let cy = run.y + run.h / 2.0;
            let (Some(c), Some(r)) = (col_of(&table.cols, cx), row_of(&table.rows, cy)) else {
                continue;
            };
            let t = run.text.trim();
            if t.is_empty() {
                continue;
            }
            let key = (r, c);
            let cl = per_cell.entry(key).or_insert_with(|| CellLine {
                top: run.top(),
                bottom: run.y,
                h: run.h.max(1.0),
                text: String::new(),
                style: None,
                src: Vec::new(),
            });
            if !cl.text.is_empty() {
                let space = match prev.get(&key) {
                    Some(&(prev_right, prev_h, prev_trailing_ws)) => {
                        // The trim dropped the original whitespace; a space is due
                        // when either side carried one, or the gap is a real
                        // inter-word gap (not a multi-font split-word butt).
                        prev_trailing_ws
                            || run.text.starts_with(char::is_whitespace)
                            || !super::runs_join(prev_right, run.x, run.h.max(prev_h))
                    }
                    None => true,
                };
                if space {
                    cl.text.push(' ');
                }
            }
            cl.text.push_str(t);
            cl.top = cl.top.max(run.top());
            cl.bottom = cl.bottom.min(run.y);
            cl.h = cl.h.max(run.h);
            // The cell line's representative style is its FIRST run; the source
            // indices keep EVERY constituent run (the first stays the legacy
            // representative), so a space-joined cell run addresses all its
            // content-stream operators, not just the opener.
            if cl.style.is_none() {
                cl.style = Some(run_char_style(run));
            }
            if let Some(i) = run.source_index {
                cl.src.push(i);
            }
            prev.insert(
                key,
                (run.right(), run.h, run.text.ends_with(char::is_whitespace)),
            );
        }
        for (key, cl) in per_cell {
            if cl.text.is_empty() {
                continue;
            }
            grid[key.0][key.1].push(cl);
        }
    }

    // Column widths from the edges.
    let col_widths: Vec<f64> = table.cols.windows(2).map(|w| (w[1] - w[0]).abs()).collect();

    // ── merged-cell inference (ruled tables only) ────────────────────────────
    //
    // A grid edge in `cols`/`rows` exists because *some* rule lies along it, but a
    // **merged** cell is one where the interior rule along its boundary is
    // *missing for those particular rows/columns* (e.g. an invoice header that
    // spans two columns leaves no vertical divider in the header row). We grow a
    // span out of a slot only while the interior rule is provably **absent** — a
    // fully-ruled data table has every interior edge drawn, so nothing merges and
    // the output is byte-for-byte the previous 1×1 grid. Borderless tables carry
    // no segments, so this never fires there.
    let infer_spans = table.ruled && (!table.h_segs.is_empty() || !table.v_segs.is_empty());

    // `covered[r][c]` = this slot was absorbed by a span anchored above/left, so
    // it is not emitted as its own cell.
    let mut covered = vec![vec![false; n_cols]; n_rows];
    // Per-anchor computed spans (1×1 unless inference grows them).
    let mut span = vec![vec![(1usize, 1usize); n_cols]; n_rows];

    if infer_spans {
        for r in 0..n_rows {
            for c in 0..n_cols {
                if covered[r][c] {
                    continue;
                }
                // Grow the column span: extend right while the vertical edge
                // between the current block and the next column is absent across
                // row r's full height. Stop at the first present divider.
                let mut cspan = 1;
                while c + cspan < n_cols && !vrule_present(table, table.cols[c + cspan], r, r + 1) {
                    cspan += 1;
                }
                // Grow the row span: extend down while, for **every** column the
                // block already covers, the horizontal edge below the current
                // block is absent. A single present segment anywhere along the
                // boundary blocks the merge (keeps the grid honest).
                let mut rspan = 1;
                while r + rspan < n_rows
                    && (c..c + cspan)
                        .all(|cc| !hrule_present(table, table.rows[r + rspan], cc, cc + 1))
                {
                    rspan += 1;
                }
                span[r][c] = (cspan, rspan);
                absorb_span(r, c, cspan, rspan, &mut covered, &mut grid);
            }
        }
    } else if table.spans.len() == n_rows * n_cols {
        // Borderless tables carry no rules, so spans are inferred from text
        // geometry up front (see [`borderless_spans`]). A slot's stored span is
        // `(0, 0)` if it was absorbed by an anchor above/left, `(1, 1)` for an
        // ordinary cell, or `(>1, …)`/`(…, >1)` for a merge anchor.
        for r in 0..n_rows {
            for c in 0..n_cols {
                if covered[r][c] {
                    continue;
                }
                let (cs, rs) = table.spans[r * n_cols + c];
                if cs == 0 || rs == 0 {
                    continue; // absorbed by a prior anchor — handled there.
                }
                let cspan = (cs as usize).min(n_cols - c);
                let rspan = (rs as usize).min(n_rows - r);
                span[r][c] = (cspan, rspan);
                absorb_span(r, c, cspan, rspan, &mut covered, &mut grid);
            }
        }
    }

    let mut rows: Vec<Row> = Vec::with_capacity(n_rows);
    // Per emitted cell, whether each of its `[top, right, bottom, left]` edges
    // is actually **drawn** by a rule segment (span-wide probes, same
    // [`RULE_COVER`] threshold as the merge inference). Collected only for
    // ruled tables with segments; drives the per-cell border fill below when
    // the rule work turns out heterogeneous.
    let mut edge_flags: Vec<[bool; 4]> = Vec::new();
    // Per-row header signals, collected while building so the leading row can be
    // judged against the body once all rows exist:
    //   `any_text`   — the row has at least one non-empty cell,
    //   `all_bold`   — every non-empty cell is bold,
    //   `max_size`   — the largest cell font size (pt) in the row,
    //   `all_shaded` — every non-empty cell carries a background shading.
    let mut row_sig: Vec<RowSig> = Vec::with_capacity(n_rows);
    for r in 0..n_rows {
        // Row edges are top→bottom (descending Y); height is the gap.
        let height = (table.rows[r] - table.rows[r + 1]).abs();
        let mut cells: Vec<Cell> = Vec::with_capacity(n_cols);
        let mut sig = RowSig::default();
        for c in 0..n_cols {
            // A slot absorbed by a span anchored above/left is not emitted: the
            // row supplies fewer cells, which is exactly how the model (and the
            // DOCX/ODT exporters) express a merge — see `Cell::col_span`.
            if covered[r][c] {
                continue;
            }
            // Empty interior cells stay empty cells (an unfilled span renders as
            // blank), so the grid shape is preserved rather than collapsed.
            let cell_lines = std::mem::take(&mut grid[r][c]);
            let (cspan, rspan) = span[r][c];
            // The cell's PDF/logical rect (Y ascending) drives shading lookup; the
            // span widens it to the merged extent.
            let cx0 = table.cols[c];
            let cx1 = *table.cols.get(c + cspan).unwrap_or(&table.cols[n_cols]);
            let cy_top = table.rows[r];
            let cy_bot = *table.rows.get(r + rspan).unwrap_or(&table.rows[n_rows]);
            let (cy0, cy1) = (cy_bot.min(cy_top), cy_bot.max(cy_top));
            let shading = cell_shading(&table.shadings, cx0.min(cx1), cx0.max(cx1), cy0, cy1);
            // A non-empty cell contributes to the row signals; an empty cell carries
            // no style, so it neither sets nor clears the bold/size/shading tallies.
            let has_text = cell_lines.iter().any(|l| !l.text.trim().is_empty());
            if has_text {
                sig.any_text = true;
                let bold = cell_lines
                    .first()
                    .and_then(|l| l.style.as_ref())
                    .map(|s| s.bold)
                    .unwrap_or(false);
                if !bold {
                    sig.all_bold = false;
                }
                if shading.is_none() {
                    sig.all_shaded = false;
                }
                let size = cell_lines
                    .iter()
                    .filter_map(|l| l.style.as_ref().map(|s| s.size_pt))
                    .fold(0.0_f64, f64::max);
                sig.max_size = sig.max_size.max(size);
            }
            // Per-column alignment (borderless detection sets `Right` for numeric
            // columns); absent ⇒ left. A spanning cell takes its anchor column's
            // alignment.
            let align = table.col_align.get(c).copied().unwrap_or(Align::Left);
            let blocks = cell_paragraphs(cell_lines, align, ids);
            // Probe the emitted cell's own edges (span-wide) so heterogeneous
            // rule work — a totals row with only a top rule, a boxed header on
            // an otherwise open grid — can be preserved per cell below.
            if infer_spans {
                edge_flags.push([
                    hrule_present(table, table.rows[r], c, c + cspan),
                    vrule_present(table, table.cols[c + cspan], r, r + rspan),
                    hrule_present(table, table.rows[r + rspan], c, c + cspan),
                    vrule_present(table, table.cols[c], r, r + rspan),
                ]);
            }
            cells.push(make_cell(blocks, cspan as u16, rspan as u16, shading));
        }
        row_sig.push(sig);
        rows.push(Row {
            cells,
            height: Some(height),
            // Set conservatively below from `row_sig`.
            is_header: false,
        });
    }

    // Conservative header detection: mark only the **leading** row, and only on a
    // real visual contrast against the body. Three independent signals qualify
    // (gap #75, sub-item 2): the leading row is (a) entirely **bold** while a body
    // row is not, or (b) set in a clearly **larger font** than the body, or (c)
    // entirely **shaded** while a body row is not. A uniform plain data table
    // matches none, so there are still zero false positives.
    if let Some(first) = row_sig.first().copied() {
        let body = &row_sig[1..];
        let body_has_text = body.iter().any(|s| s.any_text);
        let bold_header = first.all_bold && body.iter().any(|s| s.any_text && !s.all_bold);
        let body_max_size = body
            .iter()
            .filter(|s| s.any_text)
            .map(|s| s.max_size)
            .fold(0.0_f64, f64::max);
        let size_header = body_has_text
            && body_max_size > 0.0
            && first.max_size >= body_max_size * HEADER_FONT_RATIO;
        let shaded_header = first.all_shaded && body.iter().any(|s| s.any_text && !s.all_shaded);
        if first.any_text && (bold_header || size_header || shaded_header) {
            if let Some(first_row) = rows.first_mut() {
                first_row.is_header = true;
            }
        }
    }

    // Heterogeneous rule work → per-cell borders. When every emitted cell has
    // all four edges drawn (the common fully-ruled grid) the single table-wide
    // border stays the whole story — byte-identical output. But when some
    // edges are deliberately absent (a totals row ruled only on top, a boxed
    // header over an open body), fill [`Cell::borders`] per cell: a drawn edge
    // becomes a 1pt solid side, an undrawn one an explicit `None` under the
    // cell's own regime. The table-wide border is kept as-is (the flat
    // fallback for consumers that ignore per-cell borders). Conservative: only
    // ruled tables with segments ever collect `edge_flags`.
    if !edge_flags.is_empty() && edge_flags.iter().any(|f| f.iter().any(|on| !on)) {
        let mut flags = edge_flags.iter();
        for row in &mut rows {
            for cell in &mut row.cells {
                let Some(f) = flags.next() else { break };
                cell.borders = f.map(|on| {
                    on.then(|| ParaBorder {
                        width_pt: 1.0,
                        style: "solid".to_string(),
                        color: [0.0, 0.0, 0.0],
                    })
                });
            }
        }
    }

    // Frame = the grid extent. `cols`/`rows` are in the table's own frame, so a
    // rotated table's extent is un-projected to PDF space first (the AABB of its
    // four logical corners), then `to_frame` flips it top-down. An upright table's
    // logical frame is the identity ⇒ the same PDF rect as before.
    let x_lo = *table.cols.first()?;
    let x_hi = *table.cols.last()?;
    let y_top = *table.rows.first()?;
    let y_bot = *table.rows.last()?;
    let (px, py, pw, ph) = grid_extent_pdf(table, x_lo, x_hi, y_top, y_bot);
    let frame = to_frame(px, py, pw, ph);

    let border = if table.ruled {
        BorderStyle {
            width: 1.0,
            color: [0.0, 0.0, 0.0],
        }
    } else {
        BorderStyle::default()
    };

    // A rotated table carries the cardinal rotation the planner detected; an
    // upright table judges from its runs (a free-form per-table tilt on an
    // otherwise-upright page stays catered for, byte-identical to before).
    let rotation = if matches!(table.rotation, Rotation::D0) {
        let table_runs: Vec<ReconRun> = table_lines(table, lines)
            .flat_map(|line| line.runs.iter().cloned())
            .collect();
        runs_rotation(&table_runs)
    } else {
        table.rotation
    };

    let paint_order = table_lines(table, lines)
        .flat_map(|line| line.runs.iter())
        .filter_map(|run| run.paint_index)
        .min();

    Some(Block {
        id: ids.mint(),
        frame: Some(frame),
        rotation,
        paint_order,
        kind: BlockKind::Table(Table {
            rows,
            col_widths,
            border,
        }),
    })
}

/// The table's PDF-space bounding rect `(x, y, w, h)` (origin bottom-left) from its
/// grid extent in its own frame. For an upright (`D0`) table the frame is the
/// identity, so this returns exactly `(x_lo, y_bot, x_hi - x_lo, y_top - y_bot)`
/// as before. For a rotated table the four logical corners are un-projected and
/// their axis-aligned bounding box is returned (a cardinal rotation maps an
/// upright rect to an upright rect, so the AABB is exact).
fn grid_extent_pdf(
    table: &PlannedTable,
    x_lo: f64,
    x_hi: f64,
    y_top: f64,
    y_bot: f64,
) -> (f64, f64, f64, f64) {
    let frame = LogicalFrame::new(table.rotation);
    let corners = [
        frame.inv_point(x_lo, y_top),
        frame.inv_point(x_hi, y_top),
        frame.inv_point(x_lo, y_bot),
        frame.inv_point(x_hi, y_bot),
    ];
    let (mut min_x, mut max_x, mut min_y, mut max_y) = (
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
    );
    for &(x, y) in &corners {
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    }
    (min_x, min_y, max_x - min_x, max_y - min_y)
}

/// One physical text line accumulated inside a table cell, with the geometry
/// [`cell_paragraphs`] needs to group lines into one or more paragraph blocks.
struct CellLine {
    /// Top edge (PDF/logical user space, larger Y = higher).
    top: f64,
    /// Bottom edge.
    bottom: f64,
    /// Representative line height (points).
    h: f64,
    /// The line's text (runs already joined gap-aware on its own baseline).
    text: String,
    /// The line's first run style (the paragraph block's representative style).
    style: Option<crate::model::CharStyle>,
    /// Every constituent run's `source_index`, in content order (paragraph
    /// block addressability — the first entry is the legacy representative).
    src: Vec<usize>,
}

/// Per-row header signals tallied while building a table's rows.
#[derive(Debug, Clone, Copy)]
struct RowSig {
    /// The row has at least one non-empty cell.
    any_text: bool,
    /// Every non-empty cell is bold.
    all_bold: bool,
    /// The largest cell font size (points) in the row.
    max_size: f64,
    /// Every non-empty cell carries a background shading.
    all_shaded: bool,
}

impl Default for RowSig {
    fn default() -> Self {
        // `all_bold`/`all_shaded` start `true` (vacuously) and are cleared by the
        // first non-bold / non-shaded text cell; an all-empty row stays `false` on
        // `any_text`, so it never qualifies as a header.
        Self {
            any_text: false,
            all_bold: true,
            max_size: 0.0,
            all_shaded: true,
        }
    }
}

/// The font-size multiple over the body rows at which a table's leading row reads
/// as a **header** even without bold or shading (gap #75, sub-item 2). `1.1` ⇒
/// 10 % larger; a uniform-size data table (every row identical) never trips it.
const HEADER_FONT_RATIO: f64 = 1.1;

/// Minimum fraction of a cell a filled rectangle must cover to count as the
/// cell's background shading. High enough that a tint deliberately filling the
/// cell qualifies while a fill that merely clips a corner (a logo, a rule cap)
/// does not.
const SHADE_COVER: f64 = 0.6;

/// The colour of the shading backing the cell rect `[cx0,cx1] × [cy0,cy1]`
/// (Y ascending), or `None` when no captured fill covers at least [`SHADE_COVER`]
/// of it. The best (highest-coverage) shade wins so a full-cell tint beats a
/// grazing one.
fn cell_shading(shadings: &[Shade], cx0: f64, cx1: f64, cy0: f64, cy1: f64) -> Option<[f64; 3]> {
    let mut best: Option<(f64, [f64; 3])> = None;
    for s in shadings {
        let cov = s.coverage(cx0, cx1, cy0, cy1);
        if cov >= SHADE_COVER && best.is_none_or(|(b, _)| cov > b) {
            best = Some((cov, s.color));
        }
    }
    best.map(|(_, color)| color)
}

/// Absorb the slots of an `(r, c)`-anchored span: mark each non-anchor slot
/// covered and fold its accumulated **lines** into the anchor so nothing a merge
/// swallows is lost (the anchor's lines come first, preserving reading order).
/// Shared by the ruled (rule-inferred) and borderless (geometry-inferred) span
/// passes. Style/source-index ride along on each line, so they survive the merge.
fn absorb_span(
    r: usize,
    c: usize,
    cspan: usize,
    rspan: usize,
    covered: &mut [Vec<bool>],
    grid: &mut [Vec<Vec<CellLine>>],
) {
    for rr in r..r + rspan {
        for cc in c..c + cspan {
            if rr == r && cc == c {
                continue;
            }
            covered[rr][cc] = true;
            let absorbed = std::mem::take(&mut grid[rr][cc]);
            grid[r][c].extend(absorbed);
        }
    }
}

/// Group a cell's accumulated [`CellLine`]s into paragraph [`Block`]s and wrap
/// them in a [`Cell`] body (gap #75, sub-item 1).
///
/// Lines are read top→bottom; a new paragraph opens where the **blank space**
/// between two lines exceeds [`CELL_PARA_GAP_RATIO`] of the line height (a clear
/// inter-paragraph void, not ordinary wrap leading). Within one paragraph each
/// physical line is its own run, separated by [`Inline::LineBreak`] — the same
/// line structure prose paragraphs and list continuations carry, so a consumer
/// (the editor's line model, the DOCX/ODT exporters' in-cell `<w:br/>` /
/// `<text:line-break/>`) can tell the cell's lines apart instead of receiving
/// them flattened into one space-joined run. A single-line paragraph is
/// byte-identical to before. An empty cell yields **one** empty paragraph so
/// its `blocks[0]` stays a paragraph (the shape every exporter and the editor
/// expect).
fn cell_paragraphs(mut lines: Vec<CellLine>, align: Align, ids: &mut IdGen) -> Vec<Block> {
    if lines.is_empty() {
        return vec![cell_paragraph_block(Vec::new(), align, ids)];
    }
    // Top→bottom (descending top edge) for deterministic reading order.
    lines.sort_by(|a, b| {
        b.top
            .partial_cmp(&a.top)
            .unwrap_or(core::cmp::Ordering::Equal)
    });

    let mut blocks: Vec<Block> = Vec::new();
    let mut para: Vec<&CellLine> = Vec::new();
    let mut prev: Option<&CellLine> = None;
    for line in &lines {
        let new_para = match prev {
            Some(p) => {
                let ref_h = p.h.max(line.h).max(1.0);
                // Blank space between the boxes (positive = a real void).
                (p.bottom - line.top) > ref_h * CELL_PARA_GAP_RATIO
            }
            None => false,
        };
        if new_para && !para.is_empty() {
            blocks.push(cell_paragraph_block(std::mem::take(&mut para), align, ids));
        }
        para.push(line);
        prev = Some(line);
    }
    blocks.push(cell_paragraph_block(para, align, ids));
    blocks
}

/// New-paragraph gap threshold inside a cell, as a multiple of the line height:
/// the blank space between two stacked lines must exceed this to start a new
/// paragraph. Ordinary wrap leading leaves a far smaller gap, so a wrapped cell
/// stays one paragraph; a real blank-line break (≈ a full line of space) splits.
const CELL_PARA_GAP_RATIO: f64 = 0.6;

/// One paragraph [`Block`] for a cell: each physical line as its own run (its
/// own style + source ordinals), separated by [`Inline::LineBreak`] so the
/// line structure survives into the model (an empty `lines` ⇒ no runs, so an
/// empty cell's paragraph has empty runs). Carries the column `align`.
fn cell_paragraph_block(lines: Vec<&CellLine>, align: Align, ids: &mut IdGen) -> Block {
    use crate::model::{Inline, InlineRun};
    let mut runs: Vec<Inline> = Vec::new();
    for line in lines {
        if line.text.is_empty() {
            continue;
        }
        if !runs.is_empty() {
            runs.push(Inline::LineBreak);
        }
        runs.push(Inline::Run(InlineRun {
            text: line.text.clone(),
            style: line.style.clone().unwrap_or_default(),
            source_index: (!line.src.is_empty()).then(|| line.src.clone()),
            width_pt: None,
        }));
    }
    Block {
        paint_order: None,
        id: ids.mint(),
        frame: None,
        rotation: Rotation::D0,
        kind: BlockKind::Paragraph(Paragraph {
            style: ParagraphStyle {
                align,
                ..ParagraphStyle::default()
            },
            style_ref: None,
            runs,
        }),
    }
}

/// Materialise one [`Cell`] from its paragraph `blocks` with the given spans and
/// optional background `shading`. A 1×1 cell is the common case; `col_span`/
/// `row_span` > 1 mark a merged region whose absorbed slots were dropped from
/// their rows (the merge encoding the model and exporters expect).
fn make_cell(blocks: Vec<Block>, col_span: u16, row_span: u16, shading: Option<[f64; 3]>) -> Cell {
    Cell {
        blocks,
        col_span: col_span.max(1),
        row_span: row_span.max(1),
        shading,
        ..Default::default()
    }
}

// ── interior-rule probes (drive merged-cell inference) ───────────────────────
//
// X/Y match tolerance for "a segment lies on this edge" — the same slack
// `cluster_edges` used to fuse near-equal coordinates into one edge.
const EDGE_TOL: f64 = 3.0;
// A boundary counts as **ruled** only when drawn segments cover at least this
// fraction of its length. High enough that a real interior divider (drawn full
// height/width) always qualifies, so only a *deliberately omitted* divider reads
// as absent and triggers a span. Conservative by design.
const RULE_COVER: f64 = 0.6;

/// Whether a **vertical** rule lies along `x_edge` across the Y-band between row
/// edges `r0` (top) and `r1` (bottom). Sums the coverage of every collinear
/// vertical segment (a divider can be drawn in pieces) and tests it against
/// [`RULE_COVER`] of the band height.
fn vrule_present(table: &PlannedTable, x_edge: f64, r0: usize, r1: usize) -> bool {
    let (Some(&y_top), Some(&y_bot)) = (table.rows.get(r0), table.rows.get(r1)) else {
        return false;
    };
    let band = (y_top - y_bot).abs();
    if band <= 0.0 {
        return false;
    }
    let mut covered = 0.0;
    for &(x, sy0, sy1) in &table.v_segs {
        if (x - x_edge).abs() > EDGE_TOL {
            continue;
        }
        let lo = sy0.min(sy1).max(y_bot.min(y_top));
        let hi = sy0.max(sy1).min(y_top.max(y_bot));
        if hi > lo {
            covered += hi - lo;
        }
    }
    covered >= band * RULE_COVER
}

/// Whether a **horizontal** rule lies along `y_edge` across the X-band between
/// column edges `c0` (left) and `c1` (right). Mirror of [`vrule_present`].
fn hrule_present(table: &PlannedTable, y_edge: f64, c0: usize, c1: usize) -> bool {
    let (Some(&x_lo), Some(&x_hi)) = (table.cols.get(c0), table.cols.get(c1)) else {
        return false;
    };
    let band = (x_hi - x_lo).abs();
    if band <= 0.0 {
        return false;
    }
    let mut covered = 0.0;
    for &(y, sx0, sx1) in &table.h_segs {
        if (y - y_edge).abs() > EDGE_TOL {
            continue;
        }
        let lo = sx0.min(sx1).max(x_lo.min(x_hi));
        let hi = sx0.max(sx1).min(x_lo.max(x_hi));
        if hi > lo {
            covered += hi - lo;
        }
    }
    covered >= band * RULE_COVER
}

/// Find the column index whose `[lo, hi)` contains `x` (edges ascending).
fn col_of(cols: &[f64], x: f64) -> Option<usize> {
    if cols.len() < 2 {
        return None;
    }
    if x < cols[0] - 0.5 || x > cols[cols.len() - 1] + 0.5 {
        return None;
    }
    (0..cols.len() - 1).find(|&i| x >= cols[i] - 0.5 && x <= cols[i + 1] + 0.5)
}

/// Find the row index whose `[top, bottom)` contains `y` (edges descending).
fn row_of(rows: &[f64], y: f64) -> Option<usize> {
    if rows.len() < 2 {
        return None;
    }
    if y > rows[0] + 0.5 || y < rows[rows.len() - 1] - 0.5 {
        return None;
    }
    (0..rows.len() - 1).find(|&i| y <= rows[i] + 0.5 && y >= rows[i + 1] - 0.5)
}

// ── ruled tables ─────────────────────────────────────────────────────────────

/// A ruling segment kept with the painted-path index that drew it, so each table
/// a band yields can claim exactly the paths whose rules lie inside it (a path
/// belonging to table A must not be marked used by table B).
#[derive(Clone, Copy)]
struct HSeg {
    y: f64,
    x0: f64,
    x1: f64,
    path: usize,
}
#[derive(Clone, Copy)]
struct VSeg {
    x: f64,
    y0: f64,
    y1: f64,
    path: usize,
}

/// A maximal vertical band the rules glue together — the connected component on
/// the **Y axis** that becomes one candidate table. Two ruled tables stacked on a
/// page leave a vertical gap with no rule, which splits them into two bands.
struct RuleBand {
    /// Inclusive Y-extent `[lo, hi]` (PDF user space, lo ≤ hi).
    lo: f64,
    hi: f64,
}

/// Maximum vertical gap, **as a fraction of the band's own height built so far**,
/// that two rule intervals may straddle and still join the same table. Within one
/// table the vertical rules bridge its full height into a single continuous
/// interval, so consecutive horizontal rules never open a hole; a genuine
/// inter-table gap is a clear void of rules. A tiny absolute floor
/// ([`BAND_MIN_GAP`]) keeps slivers from over-splitting.
const BAND_MIN_GAP: f64 = 6.0;

/// Collect the page's ruling segments and filled background rectangles from its
/// painted paths. Filled backgrounds (header tints, zebra rows) are captured
/// alongside the rules so both the ruled planner and — fix V3b-6 — the
/// borderless fallback can shade cells and flag a shaded header. In
/// `plan_rotated` the paths are already projected into the logical frame, so
/// everything lines up with the (also-logical) grid edges.
fn collect_rulings(
    vpaths: &[VectorPath],
    ignore_paths: &BTreeSet<usize>,
) -> (Vec<HSeg>, Vec<VSeg>, Vec<Shade>) {
    let mut h_rules: Vec<HSeg> = Vec::new();
    let mut v_rules: Vec<VSeg> = Vec::new();
    let mut fills: Vec<Shade> = Vec::new();

    for vp in vpaths {
        // Skip rules already claimed as text underlines — they must not be read
        // as table grid edges (a drawn underline near a table would add a phantom
        // row/column).
        if ignore_paths.contains(&vp.index) {
            continue;
        }
        match ruling_orientation(vp) {
            Some(Ruling::Horizontal { y, x0, x1 }) => h_rules.push(HSeg {
                y,
                x0,
                x1,
                path: vp.index,
            }),
            Some(Ruling::Vertical { x, y0, y1 }) => v_rules.push(VSeg {
                x,
                y0,
                y1,
                path: vp.index,
            }),
            // Not a thin rule — it may still be a filled background rectangle.
            None => {
                if let Some(shade) = filled_rect_shade(vp) {
                    fills.push(shade);
                }
            }
        }
    }
    (h_rules, v_rules, fills)
}

/// Plan **all** ruled tables on the page. Rules are first segmented into vertical
/// connected components (bands separated by a rule-free gap); each band that
/// still has ≥ 2 column edges and ≥ 2 row edges becomes its own [`PlannedTable`].
/// Replaces the previous single-grid planner so two tables stacked on one page are
/// no longer fused into one englobing grid (which the sanity gate then dropped,
/// losing both).
///
/// Fix V3b-5: a page with horizontal rules but **fewer than two vertical
/// rules** is no longer a dead end. Scientific *booktabs* tables draw 2–3
/// full-width horizontal rules and **no** verticals; they route to
/// [`plan_hrule_only_tables`], which scopes the borderless column/row inference
/// to the text framed by matching rules.
fn plan_ruled_all(
    lines: &[ReconLine],
    h_rules: &[HSeg],
    v_rules: &[VSeg],
    fills: &[Shade],
) -> Vec<PlannedTable> {
    if h_rules.len() < 2 {
        return Vec::new();
    }
    if v_rules.len() < 2 {
        return plan_hrule_only_tables(lines, h_rules, fills);
    }

    let bands = segment_rule_bands(h_rules, v_rules);

    let mut out: Vec<PlannedTable> = Vec::new();
    for band in &bands {
        // Rules whose Y-extent sits inside this band (a horizontal rule is a point
        // in Y; a vertical rule is included if it overlaps the band — its whole
        // segment then drives the grid).
        let lo = band.lo - EDGE_TOL;
        let hi = band.hi + EDGE_TOL;
        let band_h: Vec<HSeg> = h_rules
            .iter()
            .copied()
            .filter(|s| s.y >= lo && s.y <= hi)
            .collect();
        let band_v: Vec<VSeg> = v_rules
            .iter()
            .copied()
            .filter(|s| s.y0.min(s.y1) <= hi && s.y0.max(s.y1) >= lo)
            .collect();
        // Fills overlapping this band's Y-range are candidate cell backgrounds.
        let band_fills: Vec<Shade> = fills
            .iter()
            .copied()
            .filter(|s| s.y0 <= hi && s.y1 >= lo)
            .collect();
        if let Some(t) = build_ruled_band(lines, &band_h, &band_v, &band_fills) {
            out.push(t);
        }
    }
    out
}

// ── booktabs-style tables: horizontal rules only (fix V3b-5) ─────────────────

/// Two horizontal rules belong to the same **frame group** when their X extents
/// match within this tolerance — booktabs top/mid/bottom rules are drawn at the
/// exact same span, whereas a form's scattered field underlines are not.
const BOOKTABS_X_TOL: f64 = 6.0;

/// The frame rules must cover at least this fraction of the framed text's width.
/// Booktabs rules run the full table width; a field underline covers only its
/// own input box, far less than the label + field row around it.
const BOOKTABS_RULE_TEXT_COVER: f64 = 0.8;

/// The framed text must fill at least this fraction of the rule band's height.
/// A booktabs frame hugs its content; two page-decoration rules (a letterhead
/// top rule + a footer rule) enclose far more whitespace than text, and the
/// content between them is left to the ordinary borderless pass instead (which
/// does not consume the decoration rules).
const BOOKTABS_TEXT_FILL_MIN: f64 = 0.5;

/// Plan tables framed by **horizontal rules only** — the scientific *booktabs*
/// convention: 2–3 full-width horizontal rules (top rule, optional mid rule
/// under the header, bottom rule) and **no vertical rules at all**. The old
/// planner demanded ≥ 2 verticals, so these tables fell through to the
/// unscoped borderless heuristic or to nothing.
///
/// Matching rules (same X extent) are grouped into a frame; the text between
/// the frame's top and bottom rules, horizontally inside the rules' span, gets
/// the borderless column/row inference ([`build_borderless_region`]) — columns
/// from the runs' x-clusters, rows from the baselines — plus the frame's exact
/// outer edges, and the table claims the rule paths so they are not re-emitted
/// as stray shapes. All the usual gates still apply (≥ 2 columns, ≥ 2 rows with
/// a real inter-cell gutter, then [`passes_table_sanity`] in the caller), so a
/// run of prose between two section rules is not promoted.
fn plan_hrule_only_tables(
    lines: &[ReconLine],
    h_rules: &[HSeg],
    fills: &[Shade],
) -> Vec<PlannedTable> {
    // Group the rules by shared X extent (the booktabs frame signature).
    let mut groups: Vec<Vec<HSeg>> = Vec::new();
    'seg: for &s in h_rules {
        for g in &mut groups {
            if (g[0].x0 - s.x0).abs() <= BOOKTABS_X_TOL && (g[0].x1 - s.x1).abs() <= BOOKTABS_X_TOL
            {
                g.push(s);
                continue 'seg;
            }
        }
        groups.push(vec![s]);
    }

    let mut out: Vec<PlannedTable> = Vec::new();
    let mut claimed_lines: BTreeSet<usize> = BTreeSet::new();
    for g in &groups {
        if g.len() < 2 {
            continue;
        }
        let y_top = g.iter().map(|s| s.y).fold(f64::NEG_INFINITY, f64::max);
        let y_bot = g.iter().map(|s| s.y).fold(f64::INFINITY, f64::min);
        if y_top - y_bot <= EDGE_TOL {
            continue; // coincident strokes, not a frame.
        }
        let x_lo = g.iter().map(|s| s.x0).fold(f64::INFINITY, f64::min);
        let x_hi = g.iter().map(|s| s.x1).fold(f64::NEG_INFINITY, f64::max);

        // The lines the frame encloses: centre between the outer rules, X extent
        // inside the rules' span. A caption above the top rule stays out.
        let scoped: Vec<usize> = (0..lines.len())
            .filter(|&i| {
                let l = &lines[i];
                let cy = l.center_y();
                cy < y_top
                    && cy > y_bot
                    && l.x >= x_lo - EDGE_TOL
                    && l.x + l.w <= x_hi + EDGE_TOL
                    && !claimed_lines.contains(&i)
            })
            .collect();
        if scoped.len() < 2 {
            continue;
        }

        // The rules must span the framed text and hug it vertically.
        let t_lo = scoped
            .iter()
            .map(|&i| lines[i].x)
            .fold(f64::INFINITY, f64::min);
        let t_hi = scoped
            .iter()
            .map(|&i| lines[i].x + lines[i].w)
            .fold(f64::NEG_INFINITY, f64::max);
        if (x_hi - x_lo) < (t_hi - t_lo).max(1.0) * BOOKTABS_RULE_TEXT_COVER {
            continue;
        }
        let cy_lo = scoped
            .iter()
            .map(|&i| lines[i].center_y())
            .fold(f64::INFINITY, f64::min);
        let cy_hi = scoped
            .iter()
            .map(|&i| lines[i].center_y())
            .fold(f64::NEG_INFINITY, f64::max);
        if (cy_hi - cy_lo) < (y_top - y_bot) * BOOKTABS_TEXT_FILL_MIN {
            continue;
        }

        // Borderless column/row inference over the framed lines (top→bottom).
        let mut heights: Vec<f64> = scoped
            .iter()
            .flat_map(|&i| lines[i].runs.iter().map(|r| r.h.max(1.0)))
            .collect();
        let h_med = median(&mut heights, 10.0);
        let col_gap = (h_med * 2.0).max(16.0);
        let mut region = scoped.clone();
        region.sort_by(|&a, &b| {
            lines[b]
                .center_y()
                .partial_cmp(&lines[a].center_y())
                .unwrap_or(core::cmp::Ordering::Equal)
        });
        let Some(mut table) = build_borderless_region(lines, &region, h_med, col_gap, fills) else {
            continue;
        };

        // Frame-true outer edges (the drawn rules bound the table exactly), and
        // the rules are consumed so the page does not re-emit them as shapes.
        // Every scoped run centre lies inside the frame by construction, so
        // widening the outer edges never drops a run from its cell.
        if let Some(first) = table.rows.first_mut() {
            *first = first.max(y_top);
        }
        if let Some(last) = table.rows.last_mut() {
            *last = last.min(y_bot);
        }
        if let Some(first) = table.cols.first_mut() {
            *first = first.min(x_lo);
        }
        if let Some(last) = table.cols.last_mut() {
            *last = last.max(x_hi);
        }
        table.used_paths.extend(g.iter().map(|s| s.path));
        claimed_lines.extend(table.covered_lines.iter().copied());
        out.push(table);
    }
    out
}

/// A painted path read as a **filled background rectangle** (a shaded header row,
/// a zebra body stripe, a tint behind a totals cell), or `None` when it is not a
/// solid axis-aligned fill big enough to back a table cell. Curved paths (logos,
/// rounded badges) and hairline marks are rejected so only real cell tints are
/// captured. Only reached for paths [`ruling_orientation`] already declined (i.e.
/// not thin rules).
fn filled_rect_shade(vp: &VectorPath) -> Option<Shade> {
    let color = vp.fill?;
    if vp.fill_alpha <= 0.0 {
        return None;
    }
    let b = vp.bounds?;
    if vp
        .segments
        .iter()
        .any(|s| matches!(s, crate::content::vector::PathSeg::Cubic(..)))
    {
        return None;
    }
    // Big enough to be a cell background, not a stray glyph fill or rule cap.
    if b.width < 8.0 || b.height < 4.0 {
        return None;
    }
    Some(Shade {
        x0: b.x,
        x1: b.x + b.width,
        y0: b.y,
        y1: b.y + b.height,
        color,
        path: vp.index,
    })
}

/// Materialise one ruled table from the rules of a single band. Mirror of the old
/// `plan_ruled` body, but over a pre-segmented slice of rules. `fills` are the
/// candidate background rectangles overlapping the band (gap #75, sub-item 2).
fn build_ruled_band(
    lines: &[ReconLine],
    h_rules: &[HSeg],
    v_rules: &[VSeg],
    fills: &[Shade],
) -> Option<PlannedTable> {
    if h_rules.len() < 2 || v_rules.len() < 2 {
        return None;
    }

    let cols = cluster_edges(v_rules.iter().map(|r| r.x));
    let rows_asc = cluster_edges(h_rules.iter().map(|r| r.y));
    if cols.len() < 2 || rows_asc.len() < 2 {
        return None;
    }
    // Row edges top→bottom (descending Y).
    let mut rows: Vec<f64> = rows_asc;
    rows.reverse();

    let x_lo = *cols.first().unwrap();
    let x_hi = *cols.last().unwrap();
    let y_top = *rows.first().unwrap();
    let y_bot = *rows.last().unwrap();

    // Which lines fall inside the grid extent.
    let covered: BTreeSet<usize> = (0..lines.len())
        .filter(|&i| {
            let l = &lines[i];
            let cx = l.x + l.w / 2.0;
            let cy = l.center_y();
            cx >= x_lo - 1.0 && cx <= x_hi + 1.0 && cy <= y_top + 1.0 && cy >= y_bot - 1.0
        })
        .collect();

    // Background fills whose rect overlaps the grid extent are this table's
    // shadings; the rest belong to the page (or another table) and are left alone.
    let shadings: Vec<Shade> = fills
        .iter()
        .copied()
        .filter(|s| {
            s.x1 >= x_lo - 1.0 && s.x0 <= x_hi + 1.0 && s.y1 >= y_bot - 1.0 && s.y0 <= y_top + 1.0
        })
        .collect();

    // Each table owns only the paths whose rules lie in its band — plus the fills
    // it consumes as cell shadings, so the page does not also emit them as shapes.
    let used_paths: BTreeSet<usize> = h_rules
        .iter()
        .map(|s| s.path)
        .chain(v_rules.iter().map(|s| s.path))
        .chain(shadings.iter().map(|s| s.path))
        .collect();

    let start_line = *covered.iter().min()?;
    // Ruled cells are placed by centre and carry no per-column alignment evidence
    // (the rules say where columns *are*, not how text sits in them), so default
    // every column to left — matching the prior behaviour exactly.
    let col_align = vec![Align::Left; cols.len().saturating_sub(1)];
    Some(PlannedTable {
        cols,
        rows,
        ruled: true,
        covered_lines: covered,
        used_paths,
        start_line,
        h_segs: h_rules.iter().map(|s| (s.y, s.x0, s.x1)).collect(),
        v_segs: v_rules.iter().map(|s| (s.x, s.y0, s.y1)).collect(),
        col_align,
        // Upright by default; `finalize_rotated` stamps the real rotation when the
        // grid was planned in a logical frame. Ruled tables infer spans from
        // missing rules, so the explicit-span override stays empty.
        rotation: Rotation::D0,
        spans: Vec::new(),
        own_lines: Vec::new(),
        shadings,
    })
}

/// Segment the page's ruling segments into vertical connected components.
///
/// Each segment projects to a Y-interval: a horizontal rule to the point
/// `[y, y]`, a vertical rule to `[min(y0,y1), max(y0,y1)]`. We sort the intervals
/// and merge any that overlap or are separated by less than an adaptive gap; a
/// wider void of rules opens a new band. Because a single table's vertical rules
/// run its full height, they fuse all its horizontal-rule points into one
/// interval — so a fully-ruled grid stays **one** band (non-regression), while two
/// stacked tables, whose rules never bridge the gap between them, split into two.
fn segment_rule_bands(h_rules: &[HSeg], v_rules: &[VSeg]) -> Vec<RuleBand> {
    let mut intervals: Vec<(f64, f64)> = Vec::with_capacity(h_rules.len() + v_rules.len());
    for s in h_rules {
        intervals.push((s.y, s.y));
    }
    for s in v_rules {
        intervals.push((s.y0.min(s.y1), s.y0.max(s.y1)));
    }
    if intervals.is_empty() {
        return Vec::new();
    }
    intervals.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(core::cmp::Ordering::Equal));

    // Split scale = one row pitch. A single table's frame verticals normally
    // bridge its whole height (union gapless ⇒ never splits, whatever the
    // threshold); the threshold only bites if verticals are drawn piecewise, where
    // the worst intra-table hole is about one row pitch. We therefore split only on
    // a void wider than `max(BAND_MIN_GAP, 1.5 × median row pitch)` — above any
    // single-row hole, yet below the frame-to-frame whitespace separating two
    // stacked tables. Conservative by construction: a single grid never splits.
    let split_gap = BAND_MIN_GAP.max(row_pitch(h_rules) * 1.5);

    let mut bands: Vec<RuleBand> = Vec::new();
    let (mut cur_lo, mut cur_hi) = intervals[0];
    for &(lo, hi) in &intervals[1..] {
        if lo - cur_hi > split_gap {
            bands.push(RuleBand {
                lo: cur_lo,
                hi: cur_hi,
            });
            cur_lo = lo;
            cur_hi = hi;
        } else {
            cur_hi = cur_hi.max(hi);
        }
    }
    bands.push(RuleBand {
        lo: cur_lo,
        hi: cur_hi,
    });
    bands
}

/// Median spacing between consecutive distinct horizontal-rule Y positions — the
/// natural "one row" scale used to size the band-splitting gap. Falls back to a
/// small positive value when fewer than two distinct rows exist (then only
/// [`BAND_MIN_GAP`] governs the split, which is already conservative).
fn row_pitch(h_rules: &[HSeg]) -> f64 {
    let mut ys: Vec<f64> = h_rules.iter().map(|s| s.y).collect();
    ys.sort_by(|a, b| a.partial_cmp(b).unwrap_or(core::cmp::Ordering::Equal));
    let mut gaps: Vec<f64> = Vec::new();
    for w in ys.windows(2) {
        let g = w[1] - w[0];
        if g > EDGE_TOL {
            gaps.push(g);
        }
    }
    if gaps.is_empty() {
        return 0.0;
    }
    gaps.sort_by(|a, b| a.partial_cmp(b).unwrap_or(core::cmp::Ordering::Equal));
    gaps[gaps.len() / 2]
}

/// Cluster a set of nearly-equal edge coordinates into distinct edges (merging
/// values within a small tolerance), returned ascending.
fn cluster_edges(values: impl Iterator<Item = f64>) -> Vec<f64> {
    let mut vs: Vec<f64> = values.collect();
    vs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(core::cmp::Ordering::Equal));
    let mut out: Vec<f64> = Vec::new();
    for v in vs {
        match out.last_mut() {
            Some(last) if (v - *last).abs() <= 3.0 => {
                *last = (*last + v) / 2.0;
            }
            _ => out.push(v),
        }
    }
    out
}

// ── borderless fallback ──────────────────────────────────────────────────────

/// Estimate the abscissa of a numeric run's **decimal separator** (the decimal
/// tab a financial column aligns on), or `None` when the run is not a decimal
/// value. Convenience wrapper over [`decimal_sep_x_at`] that picks the advance
/// model from the run's own font (fix V3b-8): the position is no longer always
/// computed with hard-coded Helvetica widths — a monospaced run (Courier &
/// friends, where the separator advances a full digit width, not half of one)
/// uses uniform advances instead. See [`run_uses_mono_advances`].
fn decimal_sep_x(run: &ReconRun) -> Option<f64> {
    decimal_sep_x_at(&run.text, run.x, run.w, run_uses_mono_advances(run))
}

/// Whether a run's glyph advances should be modelled as **monospaced** (every
/// glyph the same width) rather than tabular-proportional (digits wide, the
/// separators half a digit — the near-universal tabular-numeral geometry of
/// Helvetica, Times, Arial, …).
///
/// Two independent signals, either suffices:
/// 1. the font family names a monospaced face (`Courier`, `…Mono`, subset
///    prefixes included);
/// 2. the run's **measured width** agrees with the monospace prediction
///    (`0.6 em` per glyph) clearly better than with the proportional one, *and*
///    is close to it in absolute terms — so a synthetic/degenerate box (a width
///    wildly inconsistent with the font size) never flips the model.
fn run_uses_mono_advances(run: &ReconRun) -> bool {
    let family = run.style.family.to_ascii_lowercase();
    if family.contains("courier") || family.contains("mono") {
        return true;
    }
    if run.size <= 0.0 || run.w <= 0.0 {
        return false;
    }
    let trimmed = run.text.trim();
    let n = trimmed.chars().count();
    if n == 0 {
        return false;
    }
    let prop_units: f64 = trimmed.chars().map(char_advance).sum();
    let prop_w = run.size * prop_units / 1000.0;
    let mono_w = run.size * 0.6 * n as f64;
    let (prop_err, mono_err) = ((run.w - prop_w).abs(), (run.w - mono_w).abs());
    // Trust the mono reading only when it explains the measured width well
    // (within 10 %) and the proportional model does not.
    mono_err < mono_w * 0.10 && prop_err > prop_w * 0.10 && mono_err < prop_err
}

/// Locate the decimal separator inside the trimmed `text` of a run box
/// `[x, x + w]`. This is the R10 refinement of R8: amounts with *different*
/// decimal counts (`1,5` / `12,00` / `3,75`) share neither a right edge nor a
/// left edge but DO share the X of their `,` (or `.`). Returns the X of the
/// last decimal separator so `1.234,00` aligns on its `,`, not on a thousands
/// `.`. `mono` selects the advance model (see [`run_uses_mono_advances`]);
/// `text` is trimmed first so leading currency/sign/space don't bias the ratio —
/// the trimmed offsets are mapped back onto the original box width.
fn decimal_sep_x_at(text: &str, x: f64, w: f64, mono: bool) -> Option<f64> {
    if w <= 0.0 {
        return None;
    }
    let trimmed = text.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    let n = chars.len();
    if n < 2 {
        return None;
    }
    // European convention (matching the codebase's amounts, e.g. `1.234,00`): the
    // decimal separator is a `,` when any `,` is present — then a `.` is always a
    // thousands grouping, never the decimal point. With no `,`, a `.` may be the
    // decimal point UNLESS the value is a dot-grouped integer (≥ 2 dots, each
    // group exactly 3 digits, e.g. `1.234.567`), which carries no fractional part.
    let has_comma = chars.contains(&',');
    let dot_count = chars.iter().filter(|&&c| c == '.').count();
    // Decide which separator character is the decimal point for this run.
    let decimal_char: char = if has_comma {
        ','
    } else if dot_count >= 2 {
        // Looks like dot-grouped thousands; only a `,` could be decimal, and there
        // is none → no decimal separator.
        return None;
    } else {
        '.'
    };
    // Find the last occurrence of the decimal character that is a real decimal
    // separator: 1–3 trailing fractional digits, at least one digit before it, and
    // only currency/space/sign after the fractional digits.
    let mut sep_idx: Option<usize> = None;
    for i in (0..n).rev() {
        if chars[i] != decimal_char {
            continue;
        }
        let mut frac = 0usize;
        let mut j = i + 1;
        while j < n && chars[j].is_ascii_digit() {
            frac += 1;
            j += 1;
        }
        let tail_ok = chars[j..]
            .iter()
            .all(|&c| c.is_whitespace() || matches!(c, '€' | '$' | '%' | '£' | '-' | '+'));
        let has_lead_digit = i > 0 && chars[..i].iter().any(|c| c.is_ascii_digit());
        if (1..=3).contains(&frac) && tail_ok && has_lead_digit {
            sep_idx = Some(i);
            break;
        }
    }
    let sep_idx = sep_idx?;
    // Place X at the *centre of the separator's own advance* over the run's total
    // advance, weighting every glyph by the chosen model (per-glyph advances, gap
    // #75 sub-item 3; model per font, fix V3b-8). On a proportional face the
    // narrow `,`/`.` advances half a digit ([`char_advance`]); on a monospaced
    // face every glyph advances the same, so the weights are uniform. Mapped onto
    // the original box `[x, x + w]` over the trimmed advances (leading trimmed
    // chars shift the text right but the proportional centre stays stable).
    let advance = |c: char| if mono { 600.0 } else { char_advance(c) };
    let total: f64 = chars.iter().map(|&c| advance(c)).sum();
    if total <= 0.0 {
        return None;
    }
    let before: f64 = chars[..sep_idx].iter().map(|&c| advance(c)).sum();
    let ratio = (before + advance(chars[sep_idx]) / 2.0) / total;
    Some(x + w * ratio)
}

/// Approximate per-glyph advance width in **tabular-numeral** 1000-unit em
/// metrics — the geometry virtually every proportional text face shares for
/// figures (digits all one width, the separators about half of it; Helvetica
/// 556/278, Times 500/250, Arial 556/278 — the *ratios* coincide even though
/// the absolute widths differ, and only the ratios survive into the position
/// estimate). Used by [`decimal_sep_x_at`] to locate a decimal separator inside
/// a run box far more accurately than a uniform `1 / n` split; a monospaced run
/// bypasses this table for uniform advances (fix V3b-8, see
/// [`run_uses_mono_advances`]). An unknown glyph falls back to a digit-like
/// advance so a stray currency/sign glyph never skews the estimate toward zero.
fn char_advance(c: char) -> f64 {
    match c {
        '0'..='9' => 556.0,
        ',' | '.' | '\'' | ' ' | '\u{00A0}' => 278.0,
        '-' => 333.0,
        '+' | '=' => 584.0,
        '%' => 889.0,
        // € $ £ — currency marks sit roughly at a digit's advance.
        '\u{20AC}' | '$' | '\u{00A3}' => 556.0,
        _ => 556.0,
    }
}

/// One detected borderless column: the abscissa its cells align on (`anchor`) and
/// *which* edge that is (`align`). A left-aligned column shares its runs' **left**
/// edge (`run.x`); a right-aligned column shares their **right** edge
/// (`run.x + run.w`) — the latter is how numeric/financial columns with a fixed
/// right edge line up. R10 adds a third family, the **decimal column**: amounts
/// with differing decimal counts (`1,5` / `12,00` / `3,75`) share neither a left
/// nor a right edge, but they share the X of their decimal separator. A decimal
/// column anchors on that separator X yet is *reported* as `Align::Right` (the
/// nearest existing semantic — the `Align` enum lives outside `recon/` and is not
/// extended here), so downstream cell styling is unchanged.
#[derive(Debug, Clone, Copy)]
struct Column {
    /// The shared edge abscissa used to *assign* runs to this column: the left
    /// edge for `Left`, the right edge for `Right` (or the decimal-separator X for
    /// a decimal column — see [`Column::decimal`]).
    anchor: f64,
    align: Align,
    /// `true` when this column was detected as a **decimal** column: `align` is
    /// still `Right` (no `Align::Decimal`), but `anchor` is the decimal-separator
    /// X and runs are matched on their own separator X, not their right edge.
    decimal: bool,
    /// A representative horizontal position used only to *order* columns and place
    /// the boundary between neighbours — the cluster's centre-of-mass X.
    center: f64,
}

/// A 1-D cluster: members fused because each sits within `gap` of the previous,
/// keeping their mean position and spread so callers can score tightness.
struct Cluster {
    /// Mean of the member values.
    mean: f64,
    /// Member values (an edge abscissa each); `len()` is the support.
    members: Vec<f64>,
}

impl Cluster {
    /// Max member distance from the mean — smaller = tighter = stronger evidence
    /// the runs deliberately share this edge.
    fn spread(&self) -> f64 {
        self.members
            .iter()
            .map(|v| (v - self.mean).abs())
            .fold(0.0, f64::max)
    }
}

/// Cluster values (each tagged with the row it came from) into 1-D groups: a new
/// cluster opens when a value sits more than `gap` past the previous. Returns the
/// clusters with their mean and members, ascending.
fn cluster_1d(values: &[f64], gap: f64) -> Vec<Cluster> {
    let mut v: Vec<f64> = values.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(core::cmp::Ordering::Equal));
    let mut out: Vec<Cluster> = Vec::new();
    for x in v {
        match out.last_mut() {
            Some(c) if x - *c.members.last().unwrap() <= gap => {
                c.members.push(x);
                c.mean = c.members.iter().sum::<f64>() / c.members.len() as f64;
            }
            _ => out.push(Cluster {
                mean: x,
                members: vec![x],
            }),
        }
    }
    out
}

/// Detect the borderless columns of a region by clustering the left edges, the
/// right edges, **and** the decimal-separator abscissae of its runs, then letting
/// each run vote for whichever it sits on most tightly. This recognises
/// right-aligned numeric columns (shared right edge, scattered left edges), mixed
/// layouts (a left-aligned label column beside an amount column), and — the R10
/// refinement — **decimal columns** whose amounts have varying decimal counts
/// (`1,5` / `12,00` / `3,75`) so they share only the X of their `,`. Pure
/// left/right-edge clustering would shatter that last case into parasitic columns.
///
/// `runs` is `(left, right, decimal_x)` per run across the region, where
/// `decimal_x` is `Some(x_of_separator)` for a numeric value with decimals (from
/// [`decimal_sep_x`]) and `None` otherwise. The gate is deliberately kept
/// downstream (≥ 2 rows hitting ≥ 2 columns); this only *proposes* columns.
fn detect_columns(runs: &[(f64, f64, Option<f64>)], col_gap: f64) -> Vec<Column> {
    if runs.len() < 2 {
        return Vec::new();
    }
    let lefts: Vec<f64> = runs.iter().map(|&(l, _, _)| l).collect();
    let rights: Vec<f64> = runs.iter().map(|&(_, r, _)| r).collect();
    let decimals: Vec<f64> = runs.iter().filter_map(|&(_, _, d)| d).collect();
    let left_clusters = cluster_1d(&lefts, col_gap);
    let right_clusters = cluster_1d(&rights, col_gap);
    // Decimal columns align on the separator, which is tighter than a right edge,
    // so cluster them on a smaller gap to avoid fusing two adjacent money columns.
    let dec_clusters = cluster_1d(&decimals, (col_gap * 0.5).max(4.0));

    /// What a candidate column aligns on. `Decimal` is reported to callers as a
    /// right-aligned column (`Align::Right`) but matches runs on their separator X.
    #[derive(PartialEq, Clone, Copy)]
    enum Kind {
        Left,
        Right,
        Decimal,
    }
    // Candidate columns from the three families. Each run is assigned to a single
    // best candidate, so overlapping candidates compete for runs rather than all
    // surviving.
    struct Cand {
        pos: f64,
        kind: Kind,
        spread: f64,
        /// Cluster support = how many edges fell in this candidate's cluster. The
        /// *primary* tiebreak when a run sits equally on two candidates: a shared
        /// right edge (or separator X) backed by many runs beats each run's own
        /// singleton left edge, so numeric columns win over the accidental per-row
        /// left-edge clusters their scattered left edges create.
        support: usize,
        // Edges of the runs that ended up choosing this candidate, used to re-fit
        // the anchor and to compute the centre.
        chosen_left: Vec<f64>,
        chosen_right: Vec<f64>,
        // Separator X of the (decimal) runs that chose this candidate; only filled
        // for `Decimal` candidates, used to re-fit the decimal anchor.
        chosen_dec: Vec<f64>,
    }
    let mk = |pos: f64, kind: Kind, spread: f64, support: usize| Cand {
        pos,
        kind,
        spread,
        support,
        chosen_left: Vec::new(),
        chosen_right: Vec::new(),
        chosen_dec: Vec::new(),
    };
    let mut cands: Vec<Cand> = Vec::new();
    for c in &left_clusters {
        cands.push(mk(c.mean, Kind::Left, c.spread(), c.members.len()));
    }
    for c in &right_clusters {
        cands.push(mk(c.mean, Kind::Right, c.spread(), c.members.len()));
    }
    for c in &dec_clusters {
        // A decimal column needs ≥ 2 amounts agreeing on the separator to be
        // evidence; a lone decimal value is not a column on its own.
        if c.members.len() >= 2 {
            cands.push(mk(c.mean, Kind::Decimal, c.spread(), c.members.len()));
        }
    }

    // Assign each run to its best candidate: the nearest left-candidate by its left
    // edge, the nearest right-candidate by its right edge, or — for a numeric run —
    // the nearest decimal-candidate by its separator X. When a run sits on two
    // candidates at (near-)equal distance, prefer a decimal match (the most
    // specific evidence for a money column), then more support, then the tighter
    // one, then left (stable).
    for &(l, r, dec) in runs {
        // (idx, dist, is_decimal, support, spread)
        let mut best: Option<(usize, f64, bool, usize, f64)> = None;
        for (idx, cand) in cands.iter().enumerate() {
            let edge = match cand.kind {
                Kind::Left => l,
                Kind::Right => r,
                // Only a numeric run (with its own separator X) can match a decimal
                // candidate; a label never lands in a decimal column.
                Kind::Decimal => match dec {
                    Some(d) => d,
                    None => continue,
                },
            };
            let dist = (edge - cand.pos).abs();
            if dist > col_gap {
                continue;
            }
            let is_dec = cand.kind == Kind::Decimal;
            let better = match best {
                None => true,
                Some((_, bd, bdec, bsup, bspr)) => {
                    if (dist - bd).abs() > 1e-6 {
                        dist < bd
                    } else if is_dec != bdec {
                        // Equal distance: the decimal-tab interpretation wins, so a
                        // money column anchors on its separator rather than fanning
                        // out across right-edge / left-edge singletons.
                        is_dec
                    } else if cand.support != bsup {
                        cand.support > bsup
                    } else {
                        cand.spread < bspr - 1e-6
                    }
                }
            };
            if better {
                best = Some((idx, dist, is_dec, cand.support, cand.spread));
            }
        }
        if let Some((idx, _, _, _, _)) = best {
            cands[idx].chosen_left.push(l);
            cands[idx].chosen_right.push(r);
            if let Some(d) = dec {
                cands[idx].chosen_dec.push(d);
            }
        }
    }

    // Keep only candidates that actually won runs, re-fit their anchor from the
    // chosen edges, and compute a centre-of-mass for ordering. A candidate that
    // lost all its runs to a coincident one drops out here, so we never emit two
    // columns for the same physical column.
    let mut columns: Vec<Column> = Vec::new();
    for cand in &cands {
        if cand.chosen_left.len() < 2 {
            // A column needs ≥ 2 stacked runs to be evidence of alignment; a lone
            // run is just a word and never anchors a column on its own.
            continue;
        }
        let is_decimal = cand.kind == Kind::Decimal;
        let anchor = match cand.kind {
            Kind::Left => cand.chosen_left.iter().sum::<f64>() / cand.chosen_left.len() as f64,
            Kind::Right => cand.chosen_right.iter().sum::<f64>() / cand.chosen_right.len() as f64,
            // Decimal columns anchor on the mean separator X of their amounts.
            Kind::Decimal => {
                if cand.chosen_dec.len() < 2 {
                    continue;
                }
                cand.chosen_dec.iter().sum::<f64>() / cand.chosen_dec.len() as f64
            }
        };
        let lo = cand
            .chosen_left
            .iter()
            .cloned()
            .fold(f64::INFINITY, f64::min);
        let hi = cand
            .chosen_right
            .iter()
            .cloned()
            .fold(f64::NEG_INFINITY, f64::max);
        let center = (lo + hi) / 2.0;
        // A decimal column reports as right-aligned (no `Align::Decimal`); the
        // other families map to their natural alignment.
        let align = match cand.kind {
            Kind::Left => Align::Left,
            Kind::Right | Kind::Decimal => Align::Right,
        };
        columns.push(Column {
            anchor,
            align,
            decimal: is_decimal,
            center,
        });
    }

    // Order columns left→right by centre and drop any whose centres collide within
    // `col_gap` (defensive — should not happen after the run-assignment contest),
    // keeping the first (already the lower-X) one.
    columns.sort_by(|a, b| {
        a.center
            .partial_cmp(&b.center)
            .unwrap_or(core::cmp::Ordering::Equal)
    });
    let mut deduped: Vec<Column> = Vec::new();
    for col in columns {
        match deduped.last() {
            Some(prev) if (col.center - prev.center).abs() <= col_gap => {}
            _ => deduped.push(col),
        }
    }
    deduped
}

/// Which detected column a run belongs to: the column whose *matching* abscissa is
/// nearest the run's corresponding one — the left edge for a `Left` column, the
/// right edge for a `Right` column, or the **decimal-separator X** for a decimal
/// column (when the run has one). Returns the index, or `None` if nothing is
/// within `col_gap` (a stray run between columns is not counted toward the row's
/// hits). `dec` is the run's separator X from [`decimal_sep_x`], or `None`.
fn column_of_run(
    columns: &[Column],
    left: f64,
    right: f64,
    dec: Option<f64>,
    col_gap: f64,
) -> Option<usize> {
    let mut best: Option<(usize, f64)> = None;
    for (i, col) in columns.iter().enumerate() {
        // A decimal column is matched on the run's separator X when the run is
        // numeric; a non-numeric run falls back to its right edge so labels still
        // resolve sensibly against the column's (separator) anchor.
        let edge = if col.decimal {
            match dec {
                Some(d) => d,
                None => right,
            }
        } else if col.align == Align::Left {
            left
        } else {
            right
        };
        let dist = (edge - col.anchor).abs();
        if dist > col_gap {
            continue;
        }
        if best.is_none_or(|(_, bd)| dist < bd) {
            best = Some((i, dist));
        }
    }
    best.map(|(i, _)| i)
}

/// Whether a line shows a real **inter-cell gutter** — an empty horizontal band
/// at least `gutter_min` wide between two of its runs — and is therefore a
/// plausible table *row* rather than a wrapped line of prose.
///
/// The trap this guards against (CERFA-style notices): full-measure prose whose
/// content stream emits **two `Tj` per visual line** (e.g. a line broken as
/// `[x=45 … 346]` + `[x=364 … 544]`). Each line then has a run on the left margin
/// **and** a run reaching the right margin, so [`detect_columns`] sees a "Left"
/// column at the margin and a "Right" column at the page edge, and every prose
/// line "hits ≥ 2 columns" — promoting the paragraph to a bogus 2-column table.
/// But those two runs are *horizontally continuous* (the second resumes a few
/// points after the first ends): there is no empty gutter between them. A genuine
/// table row, by contrast, separates its cells with a visible blank band (the
/// CERFA fixtures' real tables show 62–174 pt gutters; the prose lines show ≤ 18).
///
/// Runs are merged into maximal occupied intervals first (so overlapping/stacked
/// runs — common in dense legal footers — collapse instead of faking a gutter),
/// then the widest hole between consecutive intervals is tested against
/// `gutter_min`. A single run (or fully-continuous text) has no hole ⇒ no gutter.
fn line_has_gutter(line: &ReconLine, gutter_min: f64) -> bool {
    // Occupied X-intervals of the non-blank runs, left→right.
    let mut spans: Vec<(f64, f64)> = line
        .runs
        .iter()
        .filter(|r| !r.text.trim().is_empty() && r.w > 0.0)
        .map(|r| (r.x, r.x + r.w))
        .collect();
    if spans.len() < 2 {
        return false;
    }
    spans.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(core::cmp::Ordering::Equal));
    // Merge overlapping/touching spans, tracking the widest gap opened between two
    // merged (i.e. genuinely separated) occupied bands.
    let mut max_gap = 0.0f64;
    let mut cur_hi = spans[0].1;
    for &(lo, hi) in &spans[1..] {
        if lo > cur_hi {
            max_gap = max_gap.max(lo - cur_hi);
            cur_hi = hi;
        } else {
            cur_hi = cur_hi.max(hi);
        }
    }
    max_gap >= gutter_min
}

/// Plan **all** borderless tables among the free lines. Candidate tabular rows
/// (those hitting ≥ 2 columns **and** showing a real inter-cell gutter, see
/// [`line_has_gutter`]) are first segmented into vertical regions separated
/// by a band of prose (a large baseline gap); each region is then built into its
/// own grid with **region-local**, alignment-aware columns (see [`detect_columns`]),
/// so two stacked lists with different column layouts are not fused into one
/// englobing grid (which the sanity gate could then drop, losing both).
/// `fills` are the page's filled background rectangles — fix V3b-6: a borderless
/// table backed by tints (zebra stripes, a shaded header) now carries them as
/// cell shadings instead of dropping them.
fn plan_borderless_all(lines: &[ReconLine], free: &[usize], fills: &[Shade]) -> Vec<PlannedTable> {
    if free.len() < 2 {
        return Vec::new();
    }

    // First pass: global columns only to *identify* which free lines are tabular
    // (hit ≥ 2 columns). The grid itself is rebuilt per region below with local
    // columns, so a global mismatch between two regions can't distort either.
    // Each edge tuple is `(left, right, decimal_x)` — the third carries the X of a
    // numeric run's decimal separator so amounts with varying decimals still group.
    let mut edges: Vec<(f64, f64, Option<f64>)> = Vec::new();
    let mut heights: Vec<f64> = Vec::new();
    for &i in free {
        for r in &lines[i].runs {
            edges.push((r.x, r.x + r.w, decimal_sep_x(r)));
            heights.push(r.h.max(1.0));
        }
    }
    if edges.len() < 4 {
        return Vec::new();
    }
    let h_med = median(&mut heights, 10.0);
    let col_gap = (h_med * 2.0).max(16.0);
    // Minimum empty band that separates two cells of a real table row. Wider than
    // any inter-word space in wrapped prose, narrower than a table's column gutter
    // (CERFA fixtures: prose lines ≤ 18 pt, real-table gutters ≥ 62 pt).
    let gutter_min = (h_med * 2.5).max(20.0);
    let global_columns = detect_columns(&edges, col_gap);
    if global_columns.len() < 2 {
        return Vec::new(); // single column ⇒ prose, not a table
    }

    let mut row_lines: Vec<usize> = Vec::new();
    for &i in free {
        let mut hit: BTreeSet<usize> = BTreeSet::new();
        for r in &lines[i].runs {
            let dec = decimal_sep_x(r);
            if let Some(c) = column_of_run(&global_columns, r.x, r.x + r.w, dec, col_gap) {
                hit.insert(c);
            }
        }
        // A tabular row both hits ≥ 2 columns AND shows a real gutter between
        // cells — the latter rejects full-measure prose whose lines reach both
        // margins (two runs per line) but flow continuously across the middle.
        if hit.len() >= 2 && line_has_gutter(&lines[i], gutter_min) {
            row_lines.push(i);
        }
    }
    if row_lines.len() < 2 {
        return Vec::new(); // need ≥ 2 tabular rows somewhere
    }

    // Segment the tabular rows into vertical regions: a baseline gap wider than a
    // few line-heights is a band of prose splitting two separate tables. Rows are
    // ordered top→bottom (descending centre-Y) before scanning the gaps.
    let row_gap = (h_med * 2.5).max(20.0);
    let mut ordered = row_lines.clone();
    ordered.sort_by(|&a, &b| {
        lines[b]
            .center_y()
            .partial_cmp(&lines[a].center_y())
            .unwrap_or(core::cmp::Ordering::Equal)
    });
    let mut regions: Vec<Vec<usize>> = Vec::new();
    let mut cur: Vec<usize> = vec![ordered[0]];
    for &i in &ordered[1..] {
        let prev = *cur.last().unwrap();
        if (lines[prev].center_y() - lines[i].center_y()).abs() > row_gap {
            regions.push(std::mem::take(&mut cur));
        }
        cur.push(i);
    }
    regions.push(cur);

    let mut out: Vec<PlannedTable> = Vec::new();
    for region in &regions {
        if let Some(t) = build_borderless_region(lines, region, h_med, col_gap, fills) {
            out.push(t);
        }
    }
    out
}

/// Build one borderless table from a vertical region of candidate rows, using
/// **region-local**, alignment-aware columns. Re-validates the ≥ 2 rows / ≥ 2
/// columns gate so a region that no longer looks tabular on its own is dropped,
/// and vetoes a region that reads as side-by-side **prose columns** (fix V3b-1).
/// `fills` are candidate cell backgrounds (fix V3b-6).
fn build_borderless_region(
    lines: &[ReconLine],
    region: &[usize],
    h_med: f64,
    col_gap: f64,
    fills: &[Shade],
) -> Option<PlannedTable> {
    if region.len() < 2 {
        return None;
    }
    // `(left, right, decimal_x)` per run — the decimal X groups varying-decimal
    // amounts onto their shared separator (R10).
    let mut edges: Vec<(f64, f64, Option<f64>)> = Vec::new();
    for &i in region {
        for r in &lines[i].runs {
            edges.push((r.x, r.x + r.w, decimal_sep_x(r)));
        }
    }
    let columns = detect_columns(&edges, col_gap);
    if columns.len() < 2 {
        return None;
    }
    // Same gutter floor as the global pass (see [`plan_borderless_all`]): a row
    // must separate its cells with a real blank band, not merely reach two margins.
    let gutter_min = (h_med * 2.5).max(20.0);
    // Keep only rows that hit ≥ 2 of the region's own columns AND show a gutter.
    let mut row_lines: Vec<usize> = Vec::new();
    for &i in region {
        let mut hit: BTreeSet<usize> = BTreeSet::new();
        for r in &lines[i].runs {
            let dec = decimal_sep_x(r);
            if let Some(c) = column_of_run(&columns, r.x, r.x + r.w, dec, col_gap) {
                hit.insert(c);
            }
        }
        if hit.len() >= 2 && line_has_gutter(&lines[i], gutter_min) {
            row_lines.push(i);
        }
    }
    if row_lines.len() < 2 {
        return None;
    }
    // Fix V3b-1: two side-by-side columns of running text whose baselines happen
    // to align look exactly like a 2-column borderless grid to the gates above —
    // and materialising them INTERLEAVES the reading order (row 1 = line 1 of
    // both columns, …). When every "column" is a stack of full text lines, this
    // is page layout, not a table.
    if region_is_prose_columns(lines, &row_lines, &columns, col_gap, h_med) {
        return None;
    }

    // Column edges midway between adjacent columns' centres. Using the
    // centre-of-mass — not the alignment anchor — keeps the boundary between a
    // left- and a right-aligned column on the visual gap between them, so every
    // run's *centre* still lands in the right cell.
    //
    // Fix V3b-7: the OUTER edges hug the region's real content — the min left /
    // max right edge of the accepted rows' runs, plus a symmetric half-gap
    // margin — instead of the flat `centre ± k × col_gap` bounds. The old
    // `+ 4 × col_gap` right edge inflated the last column's width (and DOCX's
    // column widths with it); the old centre-based left edge could even sit
    // *right of* a left-aligned first column's runs (a wide cell pulls the
    // centre-of-mass right), silently dropping their text from the grid. Every
    // run's centre lies within its own box, so content-true outer edges keep
    // every run on the grid.
    let centers: Vec<f64> = columns.iter().map(|c| c.center).collect();
    let content_lo = row_lines
        .iter()
        .flat_map(|&i| lines[i].runs.iter().map(|r| r.x))
        .fold(f64::INFINITY, f64::min);
    let content_hi = row_lines
        .iter()
        .flat_map(|&i| lines[i].runs.iter().map(super::ReconRun::right))
        .fold(f64::NEG_INFINITY, f64::max);
    let mut cols: Vec<f64> = Vec::with_capacity(centers.len() + 1);
    cols.push(content_lo.min(centers[0]) - col_gap / 2.0);
    for w in centers.windows(2) {
        cols.push((w[0] + w[1]) / 2.0);
    }
    cols.push(content_hi.max(*centers.last().unwrap()) + col_gap / 2.0);
    let col_align: Vec<Align> = columns.iter().map(|c| c.align).collect();

    // Row edges from the tabular rows' centres (descending Y).
    let mut centers: Vec<f64> = row_lines.iter().map(|&i| lines[i].center_y()).collect();
    centers.sort_by(|a, b| b.partial_cmp(a).unwrap_or(core::cmp::Ordering::Equal));
    let top_h = lines[row_lines[0]].h.max(h_med);
    let mut rows: Vec<f64> = Vec::with_capacity(centers.len() + 1);
    rows.push(centers[0] + top_h);
    for w in centers.windows(2) {
        rows.push((w[0] + w[1]) / 2.0);
    }
    rows.push(*centers.last().unwrap() - top_h);

    let covered: BTreeSet<usize> = row_lines.iter().copied().collect();
    let start_line = *covered.iter().min()?;
    // Borderless tables carry no rules, so a span cannot be proven by a *missing*
    // interior rule (as ruled tables do). Instead, infer spans directly from text
    // geometry: a run whose box covers several column/row bands is a merged cell.
    let spans = borderless_spans(lines, &row_lines, &cols, &rows);

    // Fix V3b-6: background fills sitting (mostly) inside the grid extent are
    // this table's cell shadings — zebra stripes, a tinted header — and their
    // paths are consumed so the page does not also emit them as shapes. The
    // ≥-half-area containment keeps a page-band decoration that merely brushes
    // the table with the page.
    let (gx_lo, gx_hi) = (cols[0], *cols.last()?);
    let (gy_top, gy_bot) = (rows[0], *rows.last()?);
    let shadings: Vec<Shade> = fills
        .iter()
        .copied()
        .filter(|s| {
            let ix = (s.x1.min(gx_hi) - s.x0.max(gx_lo)).max(0.0);
            let iy = (s.y1.min(gy_top) - s.y0.max(gy_bot)).max(0.0);
            let area = ((s.x1 - s.x0) * (s.y1 - s.y0)).max(f64::EPSILON);
            ix * iy >= area * 0.5
        })
        .collect();
    let used_paths: BTreeSet<usize> = shadings.iter().map(|s| s.path).collect();

    Some(PlannedTable {
        cols,
        rows,
        ruled: false,
        covered_lines: covered,
        used_paths,
        start_line,
        // Borderless tables have no rules, so the rule-based merge inference cannot
        // run — leave the segs empty and rely on `spans` (geometry-derived) above.
        h_segs: Vec::new(),
        v_segs: Vec::new(),
        col_align,
        rotation: Rotation::D0,
        spans,
        own_lines: Vec::new(),
        shadings,
    })
}

// ── prose-column veto (fix V3b-1) ────────────────────────────────────────────

/// A candidate region must hold at least this many rows before the prose veto
/// can fire — short regions (a 3-row list, a header + two data rows) are the
/// bread-and-butter of real borderless tables and are never vetoed.
const PROSE_MIN_ROWS: usize = 8;

/// Fraction of a column's runs that must look like full text lines for the
/// column to read as prose.
const PROSE_FULL_LINE_SHARE: f64 = 0.6;

/// A prose line carries at least this many words. Table cells are short — a
/// label, an amount, a date; even long description cells rarely sustain this
/// across most rows *and* the near-measure width test below.
const PROSE_MIN_WORDS: usize = 4;

/// A prose line is *wide* in absolute terms: at least this many line heights.
const PROSE_WIDE_MULT: f64 = 8.0;

/// A prose line fills its column: at least this fraction of the column's
/// widest run (justified/near-justified text is width-uniform; cell contents
/// scatter).
const PROSE_WIDTH_NEAR_MAX: f64 = 0.75;

/// Row-pitch regularity gate: the share of consecutive row gaps that must sit
/// within [`PROSE_PITCH_TOL`] of the median gap. Running text is set on a
/// uniform leading grid.
const PROSE_PITCH_SHARE: f64 = 0.8;
const PROSE_PITCH_TOL: f64 = 0.45;

/// Whether a candidate borderless region actually reads as side-by-side
/// **prose columns** (an academic/newsletter two-up whose column baselines
/// happen to align) rather than a table. Tabulating such a region interleaves
/// the columns' lines row by row and destroys the reading order (fix V3b-1).
///
/// Prose columns and data tables separate on three joint signals — **all**
/// must hold to veto, so a real table is never rejected:
/// 1. **many rows** ([`PROSE_MIN_ROWS`]) on a **regular vertical pitch** (the
///    leading grid of running text);
/// 2. **every** detected column is a stack of **full text lines**: a majority
///    of its runs are multi-word, wide in absolute terms *and* near the
///    column's own measure. A genuine table always keeps at least one column
///    of short cells (amounts, dates, quantities), which fails this and saves
///    the table.
fn region_is_prose_columns(
    lines: &[ReconLine],
    row_lines: &[usize],
    columns: &[Column],
    col_gap: f64,
    h_med: f64,
) -> bool {
    if row_lines.len() < PROSE_MIN_ROWS || columns.is_empty() {
        return false;
    }

    // Regular vertical pitch (rows arrive sorted top→bottom).
    let centers: Vec<f64> = row_lines.iter().map(|&i| lines[i].center_y()).collect();
    let gaps: Vec<f64> = centers.windows(2).map(|w| (w[0] - w[1]).abs()).collect();
    if gaps.is_empty() {
        return false;
    }
    let mut sorted_gaps = gaps.clone();
    let g_med = median(&mut sorted_gaps, h_med).max(1.0);
    let regular = gaps
        .iter()
        .filter(|&&g| (g - g_med).abs() <= g_med * PROSE_PITCH_TOL)
        .count();
    if (regular as f64) < gaps.len() as f64 * PROSE_PITCH_SHARE {
        return false;
    }

    // Per-column full-line share: every column must read as prose.
    let wide_floor = h_med * PROSE_WIDE_MULT;
    let mut per_col: Vec<Vec<f64>> = vec![Vec::new(); columns.len()]; // run widths
    let mut per_col_full: Vec<usize> = vec![0; columns.len()];
    for &i in row_lines {
        for r in &lines[i].runs {
            if r.text.trim().is_empty() {
                continue;
            }
            let dec = decimal_sep_x(r);
            let Some(c) = column_of_run(columns, r.x, r.x + r.w, dec, col_gap) else {
                continue;
            };
            per_col[c].push(r.w);
            if r.text.split_whitespace().count() >= PROSE_MIN_WORDS && r.w >= wide_floor {
                per_col_full[c] += 1;
            }
        }
    }
    per_col.iter().zip(&per_col_full).all(|(widths, &full)| {
        if widths.is_empty() {
            return false; // a column that won no runs is no evidence of prose.
        }
        let max_w = widths.iter().copied().fold(0.0_f64, f64::max).max(1.0);
        let near_max = widths
            .iter()
            .filter(|&&w| w >= max_w * PROSE_WIDTH_NEAR_MAX)
            .count();
        let share = widths.len() as f64 * PROSE_FULL_LINE_SHARE;
        (full as f64) >= share && (near_max as f64) >= share
    })
}

/// Infer per-slot `(col_span, row_span)` for a borderless grid from text geometry.
///
/// A borderless table has no rules to read merges from, so a **merged** cell is
/// detected as a run whose box reaches across one or more *otherwise-empty*
/// columns: a header like `"Billing details"` typeset across two empty money
/// columns is anchored in its centre column `c0` and stretches right to cover the
/// empty columns `c0+1 … c1`, so its cell spans `c1 − c0 + 1` columns and the
/// covered slots are dropped from the row (no phantom empty cell). Row spans are
/// derived the same way from a run reaching into empty row bands below it.
///
/// The **empty-column** condition is what keeps this honest: a merely *wide label*
/// whose right edge pokes into a *populated* neighbour (e.g. `"Materiel divers"`
/// beside an amount) does **not** merge — its neighbour holds its own cell. The
/// anchor column is the run's **centre** column, matching exactly where
/// [`build_table`] drops the run, so the merged cell carries the run's text.
///
/// Returned row-major over the `(rows.len()-1) × (cols.len()-1)` grid; a slot
/// absorbed by a span anchored above/left is `(0, 0)` so the builder skips it.
/// Conservative: an ordinary aligned table (every populated column distinct) stays
/// all-`(1, 1)` and is unchanged.
fn borderless_spans(
    lines: &[ReconLine],
    row_lines: &[usize],
    cols: &[f64],
    rows: &[f64],
) -> Vec<(u16, u16)> {
    let n_cols = cols.len().saturating_sub(1);
    let n_rows = rows.len().saturating_sub(1);
    if n_cols == 0 || n_rows == 0 {
        return Vec::new();
    }
    // Which (row, col) slots a run **centre** populates — the same placement
    // `build_table` uses. A span may only swallow slots that are *empty* here.
    let mut populated = vec![false; n_rows * n_cols];
    for &li in row_lines {
        let Some(line) = lines.get(li) else { continue };
        for run in &line.runs {
            if run.text.trim().is_empty() {
                continue;
            }
            let cx = run.x + run.w / 2.0;
            let cy = run.y + run.h / 2.0;
            if let (Some(c), Some(r)) = (col_of(cols, cx), row_of(rows, cy)) {
                populated[r * n_cols + c] = true;
            }
        }
    }

    let mut spans = vec![(1u16, 1u16); n_rows * n_cols];
    let mut covered = vec![false; n_rows * n_cols];
    for &li in row_lines {
        let Some(line) = lines.get(li) else { continue };
        for run in &line.runs {
            if run.text.trim().is_empty() {
                continue;
            }
            // Anchor at the run's centre cell (where its text lands).
            let cx = run.x + run.w / 2.0;
            let cy = run.y + run.h / 2.0;
            let (Some(c0), Some(r0)) = (col_of(cols, cx), row_of(rows, cy)) else {
                continue;
            };
            // Column span: extend right over consecutive *empty* columns the run's
            // right edge actually reaches. Stop at the first populated or unreached
            // column.
            let mut c_hi = c0;
            while c_hi + 1 < n_cols
                && !populated[r0 * n_cols + (c_hi + 1)]
                && run.right() >= cols[c_hi + 1] + 0.5
            {
                c_hi += 1;
            }
            // Row span: extend down over consecutive *empty* row bands the run's
            // bottom edge reaches (rows descend in Y, so "down" = increasing index =
            // smaller Y). Only meaningful when the run box is genuinely tall.
            let mut r_hi = r0;
            while r_hi + 1 < n_rows
                && (c0..=c_hi).all(|cc| !populated[(r_hi + 1) * n_cols + cc])
                && run.y <= rows[r_hi + 1] - 0.5
            {
                r_hi += 1;
            }
            let cspan = c_hi - c0 + 1;
            let rspan = r_hi - r0 + 1;
            if cspan == 1 && rspan == 1 {
                continue; // ordinary 1×1 cell — nothing to merge.
            }
            // Keep spans disjoint: skip if any covered slot is already taken.
            let clash = (r0..=r_hi).any(|rr| {
                (c0..=c_hi).any(|cc| {
                    let idx = rr * n_cols + cc;
                    covered[idx] || (!(rr == r0 && cc == c0) && spans[idx] != (1, 1))
                })
            });
            if clash {
                continue;
            }
            spans[r0 * n_cols + c0] = (cspan as u16, rspan as u16);
            for rr in r0..=r_hi {
                for cc in c0..=c_hi {
                    if rr == r0 && cc == c0 {
                        continue;
                    }
                    covered[rr * n_cols + cc] = true;
                    spans[rr * n_cols + cc] = (0, 0);
                }
            }
        }
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::vector::PathSeg;
    use crate::convert::style::TextStyle;
    use crate::recon::lines::group_into_lines;
    use crate::recon::ReconRun;

    fn run(text: &str, x: f64, y: f64, w: f64) -> ReconRun {
        ReconRun {
            paint_index: None,
            text: text.to_string(),
            x,
            y,
            w,
            h: 10.0,
            size: 10.0,
            style: TextStyle::default(),
            rotation: 0.0,
            source_index: None,
            underline: false,
            strike: false,
        }
    }

    /// `run` with an explicit content-stream `source_index` (for addressability).
    fn run_src(text: &str, x: f64, y: f64, w: f64, source_index: usize) -> ReconRun {
        ReconRun {
            source_index: Some(source_index),
            ..run(text, x, y, w)
        }
    }

    /// `run` rendered in a bold font (drives header-row detection).
    fn run_bold(text: &str, x: f64, y: f64, w: f64) -> ReconRun {
        ReconRun {
            style: TextStyle {
                bold: true,
                ..TextStyle::default()
            },
            ..run(text, x, y, w)
        }
    }

    /// A horizontal ruling line as a thin filled rectangle path.
    fn hrule(y: f64, x0: f64, x1: f64) -> VectorPath {
        rect_path(x0, y - 0.25, x1 - x0, 0.5)
    }
    /// A vertical ruling line as a thin filled rectangle path.
    fn vrule(x: f64, y0: f64, y1: f64) -> VectorPath {
        rect_path(x - 0.25, y0, 0.5, y1 - y0)
    }
    fn rect_path(x: f64, y: f64, w: f64, h: f64) -> VectorPath {
        use crate::content::Bounds;
        VectorPath {
            fill_gradient: None,
            stroke_pattern: false,
            index: 0,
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
            fill: Some([0.0, 0.0, 0.0]),
            stroke: None,
            stroke_width: 0.5,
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
    fn borderless_text_across_independent_cards_is_not_a_table() {
        let runs = vec![
            run("targeting.", 52.5, 247.0, 59.0),
            run(" ", 513.75, 247.0, 7.8),
            run("❌", 521.4, 247.0, 16.2),
            run("No algorithmic feed → kills their ads", 537.5, 247.0, 220.0),
            run("●", 62.5, 213.0, 7.9),
            run("TikTok:", 88.5, 213.0, 46.5),
            run(" bans, forced sales", 135.0, 213.0, 116.0),
            run(" ", 513.75, 208.0, 3.7),
            run("❌", 517.4, 208.0, 16.2),
            run(
                "No public metrics → kills aspiration growth",
                533.5,
                208.0,
                261.0,
            ),
        ];
        let runs: Vec<ReconRun> = runs
            .into_iter()
            .map(|run| ReconRun {
                h: 15.6,
                size: 13.0,
                ..run
            })
            .collect();
        let lines = group_into_lines(&runs);
        let mut left = rect_path(30.0, 80.0, 438.0, 315.0);
        let mut right = rect_path(491.0, 80.0, 438.0, 315.0);
        left.segments
            .insert(3, PathSeg::Cubic(30.0, 80.0, 30.0, 80.0, 30.0, 80.0));
        right
            .segments
            .insert(3, PathSeg::Cubic(491.0, 80.0, 491.0, 80.0, 491.0, 80.0));
        let cards = vec![left, right];
        let plan = plan_tables(&lines, &cards, &BTreeSet::new());
        assert!(
            (0..lines.len()).all(|i| plan.take_if_starts_at(i).is_none()),
            "two independent cards are page layout, not one borderless table"
        );
    }

    #[test]
    fn ruled_grid_builds_a_table_with_rows_and_cells() {
        // 2×2 ruled grid: columns at x=50,150,250; rows at y=100,120,140.
        // Cell text placed inside each cell.
        let runs = vec![
            run("Name", 60.0, 122.0, 40.0),
            run("Age", 160.0, 122.0, 30.0),
            run("Alice", 60.0, 102.0, 40.0),
            run("30", 160.0, 102.0, 20.0),
        ];
        let lines = group_into_lines(&runs);
        let mut paths = vec![
            hrule(100.0, 50.0, 250.0),
            hrule(120.0, 50.0, 250.0),
            hrule(140.0, 50.0, 250.0),
            vrule(50.0, 100.0, 140.0),
            vrule(150.0, 100.0, 140.0),
            vrule(250.0, 100.0, 140.0),
        ];
        for (i, p) in paths.iter_mut().enumerate() {
            p.index = i;
        }
        let plan = plan_tables(&lines, &paths, &BTreeSet::new());
        let tbl = plan.take_if_starts_at(0).expect("table at line 0");
        let mut ids = IdGen::default();
        let block = build_table(&tbl, &lines, &mut ids, Rect::new).unwrap();
        let BlockKind::Table(t) = block.kind else {
            panic!("expected table");
        };
        assert_eq!(t.rows.len(), 2, "two rows");
        assert_eq!(t.rows[0].cells.len(), 2, "two columns");
        // Top row (higher Y) is "Name"/"Age".
        let cell_text = |c: &Cell| -> String {
            match &c.blocks[0].kind {
                BlockKind::Paragraph(p) => match p.runs.first() {
                    Some(crate::model::Inline::Run(r)) => r.text.clone(),
                    _ => String::new(),
                },
                _ => String::new(),
            }
        };
        assert_eq!(cell_text(&t.rows[0].cells[0]), "Name");
        assert_eq!(cell_text(&t.rows[0].cells[1]), "Age");
        assert_eq!(cell_text(&t.rows[1].cells[0]), "Alice");
        assert_eq!(cell_text(&t.rows[1].cells[1]), "30");
        // Ruled border is widened.
        assert!(t.border.width > 0.0);
        // The rule paths are marked used.
        assert!(plan.uses_path(0) && plan.uses_path(3));
    }

    #[test]
    fn cell_runs_carry_the_first_source_index() {
        // Same 2×2 ruled grid as above, but each cell's run carries a distinct
        // content-stream `source_index`. The reconstructed cell run must surface
        // that index so a host can address the cell by its flat run-index space.
        let runs = vec![
            run_src("Name", 60.0, 122.0, 40.0, 10),
            run_src("Age", 160.0, 122.0, 30.0, 11),
            run_src("Alice", 60.0, 102.0, 40.0, 12),
            run_src("30", 160.0, 102.0, 20.0, 13),
        ];
        let lines = group_into_lines(&runs);
        let mut paths = vec![
            hrule(100.0, 50.0, 250.0),
            hrule(120.0, 50.0, 250.0),
            hrule(140.0, 50.0, 250.0),
            vrule(50.0, 100.0, 140.0),
            vrule(150.0, 100.0, 140.0),
            vrule(250.0, 100.0, 140.0),
        ];
        for (i, p) in paths.iter_mut().enumerate() {
            p.index = i;
        }
        let plan = plan_tables(&lines, &paths, &BTreeSet::new());
        let tbl = plan.take_if_starts_at(0).expect("table at line 0");
        let mut ids = IdGen::default();
        let block = build_table(&tbl, &lines, &mut ids, Rect::new).unwrap();
        let BlockKind::Table(t) = block.kind else {
            panic!("expected table");
        };
        let cell_src = |c: &Cell| -> Option<Vec<usize>> {
            match &c.blocks[0].kind {
                BlockKind::Paragraph(p) => match p.runs.first() {
                    Some(crate::model::Inline::Run(r)) => r.source_index.clone(),
                    _ => None,
                },
                _ => None,
            }
        };
        assert_eq!(
            cell_src(&t.rows[0].cells[0]),
            Some(vec![10]),
            "Name cell index"
        );
        assert_eq!(
            cell_src(&t.rows[0].cells[1]),
            Some(vec![11]),
            "Age cell index"
        );
        assert_eq!(
            cell_src(&t.rows[1].cells[0]),
            Some(vec![12]),
            "Alice cell index"
        );
        assert_eq!(
            cell_src(&t.rows[1].cells[1]),
            Some(vec![13]),
            "30 cell index"
        );
    }

    #[test]
    fn empty_cell_has_no_source_index() {
        // A cell with no text run carries no `source_index` (stays addressable as
        // an empty cell by its grid position, but has no flat run index).
        let runs = vec![
            run_src("Name", 60.0, 122.0, 40.0, 10),
            // top-right cell intentionally left empty
            run_src("Alice", 60.0, 102.0, 40.0, 12),
            run_src("30", 160.0, 102.0, 20.0, 13),
        ];
        let lines = group_into_lines(&runs);
        let mut paths = vec![
            hrule(100.0, 50.0, 250.0),
            hrule(120.0, 50.0, 250.0),
            hrule(140.0, 50.0, 250.0),
            vrule(50.0, 100.0, 140.0),
            vrule(150.0, 100.0, 140.0),
            vrule(250.0, 100.0, 140.0),
        ];
        for (i, p) in paths.iter_mut().enumerate() {
            p.index = i;
        }
        let plan = plan_tables(&lines, &paths, &BTreeSet::new());
        let tbl = plan.take_if_starts_at(0).expect("table at line 0");
        let mut ids = IdGen::default();
        let block = build_table(&tbl, &lines, &mut ids, Rect::new).unwrap();
        let BlockKind::Table(t) = block.kind else {
            panic!("expected table");
        };
        // Empty cell → empty runs → no index.
        let empty = &t.rows[0].cells[1];
        match &empty.blocks[0].kind {
            BlockKind::Paragraph(p) => assert!(p.runs.is_empty(), "empty cell has no run"),
            _ => panic!("expected paragraph"),
        }
    }

    #[test]
    fn prose_is_not_promoted_to_a_table() {
        // Single-column left-aligned prose must stay out of the table planner.
        let runs = vec![
            run("First line of body text", 72.0, 700.0, 150.0),
            run("Second line of body text", 72.0, 686.0, 150.0),
            run("Third line of the body", 72.0, 672.0, 150.0),
        ];
        let lines = group_into_lines(&runs);
        let plan = plan_tables(&lines, &[], &BTreeSet::new());
        assert!(plan.take_if_starts_at(0).is_none(), "prose stays prose");
    }

    #[test]
    fn borderless_grid_with_two_aligned_columns_is_a_table() {
        // Two rows, two clearly separated columns, no rules → borderless table.
        let runs = vec![
            run("Product", 72.0, 700.0, 50.0),
            run("Price", 300.0, 700.0, 40.0),
            run("Widget", 72.0, 684.0, 50.0),
            run("9.99", 300.0, 684.0, 30.0),
        ];
        let lines = group_into_lines(&runs);
        let plan = plan_tables(&lines, &[], &BTreeSet::new());
        let tbl = plan.take_if_starts_at(0).expect("borderless table");
        let mut ids = IdGen::default();
        let block = build_table(&tbl, &lines, &mut ids, Rect::new).unwrap();
        let BlockKind::Table(t) = block.kind else {
            panic!("expected table");
        };
        assert_eq!(t.rows.len(), 2);
        assert_eq!(t.rows[0].cells.len(), 2);
        // Borderless ⇒ no widened border.
        assert_eq!(t.border.width, 0.0);
    }

    #[test]
    fn borderless_grid_crossing_a_card_boundary_is_rejected() {
        let runs = vec![
            run("Stars", 93.75, 382.544, 56.86),
            run("Measure emotional proximity", 99.75, 348.67, 177.554),
            run("Revenue Streams", 513.75, 378.8, 295.32),
            run("IAP Orb Packs", 513.75, 347.955, 82.92),
        ];
        let lines = group_into_lines(&runs);
        let panel = fill_rect(30.0, 251.256, 438.756, 176.244, [0.1, 0.2, 0.3]);
        let table = PlannedTable {
            cols: vec![36.156, 364.082, 923.089],
            rows: vec![421.119, 374.041, 326.962],
            ruled: false,
            covered_lines: (0..lines.len()).collect(),
            used_paths: BTreeSet::new(),
            start_line: 0,
            h_segs: Vec::new(),
            v_segs: Vec::new(),
            col_align: vec![Align::Left, Align::Left],
            rotation: Rotation::D0,
            spans: Vec::new(),
            own_lines: Vec::new(),
            shadings: Vec::new(),
        };
        assert!(
            spans_independent_panels(&table, &lines, &[panel]),
            "text inside a card and unrelated text outside it must stay out of a table"
        );
    }

    #[test]
    fn sparse_form_like_ruled_grid_is_rejected() {
        // A form: many vertical + horizontal field fences make a wide grid, but
        // almost every cell is empty (one short label per row). It must NOT be
        // promoted to a giant table — the labels stay free for the prose path.
        let mut paths: Vec<VectorPath> = Vec::new();
        // 16 vertical rules at x = 50,80,…,500 (15 columns), spanning y∈[100,400].
        let xs: Vec<f64> = (0..16).map(|i| 50.0 + i as f64 * 30.0).collect();
        for &x in &xs {
            paths.push(vrule(x, 100.0, 400.0));
        }
        // 11 horizontal rules at y = 100,130,…,400 (10 rows).
        let ys: Vec<f64> = (0..11).map(|i| 100.0 + i as f64 * 30.0).collect();
        for &y in &ys {
            paths.push(hrule(y, 50.0, 500.0));
        }
        for (i, p) in paths.iter_mut().enumerate() {
            p.index = i;
        }
        // One short label in the top-left cell of each row → ~10/150 cells.
        let runs: Vec<ReconRun> = (0..10)
            .map(|r| run("x", 55.0, 105.0 + r as f64 * 30.0, 8.0))
            .collect();
        let lines = group_into_lines(&runs);
        let plan = plan_tables(&lines, &paths, &BTreeSet::new());
        assert!(
            plan.take_if_starts_at(0).is_none(),
            "a sparse {}-column form grid must not become a table",
            xs.len() - 1
        );
    }

    #[test]
    fn dense_compact_ruled_grid_is_kept() {
        // A real 2×3 data table, fully filled → survives the sanity gate.
        let mut paths = vec![
            hrule(100.0, 50.0, 350.0),
            hrule(120.0, 50.0, 350.0),
            hrule(140.0, 50.0, 350.0),
            vrule(50.0, 100.0, 140.0),
            vrule(150.0, 100.0, 140.0),
            vrule(250.0, 100.0, 140.0),
            vrule(350.0, 100.0, 140.0),
        ];
        for (i, p) in paths.iter_mut().enumerate() {
            p.index = i;
        }
        let runs = vec![
            run("A", 60.0, 122.0, 30.0),
            run("B", 160.0, 122.0, 30.0),
            run("C", 260.0, 122.0, 30.0),
            run("D", 60.0, 102.0, 30.0),
            run("E", 160.0, 102.0, 30.0),
            run("F", 260.0, 102.0, 30.0),
        ];
        let lines = group_into_lines(&runs);
        let plan = plan_tables(&lines, &paths, &BTreeSet::new());
        let tbl = plan
            .take_if_starts_at(0)
            .expect("a dense compact grid stays a table");
        assert!(passes_table_sanity(&tbl, &lines));
    }

    #[test]
    fn sanity_gate_thresholds() {
        // Build a planner table directly and probe the three rejection paths.
        let dense = PlannedTable {
            cols: vec![0.0, 10.0, 20.0],
            rows: vec![20.0, 10.0, 0.0],
            ruled: true,
            covered_lines: BTreeSet::new(),
            used_paths: BTreeSet::new(),
            start_line: 0,
            h_segs: Vec::new(),
            v_segs: Vec::new(),
            col_align: vec![Align::Left, Align::Left],
            rotation: Rotation::D0,
            spans: Vec::new(),
            own_lines: Vec::new(),
            shadings: Vec::new(),
        };
        // 2×2 grid, 4 cells, all filled.
        let runs = vec![
            run("a", 1.0, 11.0, 8.0),
            run("b", 11.0, 11.0, 8.0),
            run("c", 1.0, 1.0, 8.0),
            run("d", 11.0, 1.0, 8.0),
        ];
        let lines = group_into_lines(&runs);
        let mut t = dense.clone();
        t.covered_lines = (0..lines.len()).collect();
        assert!(passes_table_sanity(&t, &lines), "dense 2×2 passes");

        // Too many columns.
        let mut wide = dense.clone();
        wide.cols = (0..=MAX_TABLE_COLS as i32 + 2)
            .map(|i| i as f64 * 5.0)
            .collect();
        wide.covered_lines = (0..lines.len()).collect();
        assert!(
            !passes_table_sanity(&wide, &lines),
            "over-wide grid rejected"
        );

        // Empty grid (no runs land in cells) → zero fill → rejected.
        let mut empty = dense.clone();
        empty.covered_lines = BTreeSet::new();
        assert!(
            !passes_table_sanity(&empty, &lines),
            "an empty grid is rejected (0% fill)"
        );
    }

    #[test]
    fn col_and_row_lookup_are_correct() {
        let cols = vec![50.0, 150.0, 250.0];
        assert_eq!(col_of(&cols, 60.0), Some(0));
        assert_eq!(col_of(&cols, 160.0), Some(1));
        assert_eq!(col_of(&cols, 500.0), None);
        // Rows descending (top first).
        let rows = vec![140.0, 120.0, 100.0];
        assert_eq!(row_of(&rows, 130.0), Some(0));
        assert_eq!(row_of(&rows, 110.0), Some(1));
        assert_eq!(row_of(&rows, 10.0), None);
    }

    /// Build a table and return its rows, for span assertions.
    fn build_rows(paths: &[VectorPath], runs: &[ReconRun]) -> Vec<Row> {
        let lines = group_into_lines(runs);
        let mut paths = paths.to_vec();
        for (i, p) in paths.iter_mut().enumerate() {
            p.index = i;
        }
        let plan = plan_tables(&lines, &paths, &BTreeSet::new());
        let tbl = plan.take_if_starts_at(0).expect("a table");
        let mut ids = IdGen::default();
        let BlockKind::Table(t) = build_table(&tbl, &lines, &mut ids, Rect::new)
            .expect("table block")
            .kind
        else {
            panic!("expected table");
        };
        t.rows
    }

    /// Flatten a paragraph's runs into one string — a [`Inline::LineBreak`]
    /// (the per-line separator cell paragraphs now carry) reads as a space.
    fn para_text(p: &Paragraph) -> String {
        let mut s = String::new();
        for i in &p.runs {
            match i {
                crate::model::Inline::Run(r) => s.push_str(&r.text),
                crate::model::Inline::LineBreak => s.push(' '),
                _ => {}
            }
        }
        s
    }

    fn cell_text(c: &Cell) -> String {
        match &c.blocks[0].kind {
            BlockKind::Paragraph(p) => para_text(p),
            _ => String::new(),
        }
    }

    #[test]
    fn rtl_table_keeps_neutral_cell_runs_in_reading_order() {
        let runs = vec![
            run("2026", 135.0, 755.07, 24.0),
            run("/", 130.0, 755.07, 6.0),
            run("001", 111.0, 755.07, 18.0),
            run("אישור מס'", 212.0, 755.07, 54.0),
        ];
        let paths = vec![
            hrule(750.0, 100.0, 280.0),
            hrule(770.0, 100.0, 280.0),
            vrule(100.0, 750.0, 770.0),
            vrule(170.0, 750.0, 770.0),
            vrule(280.0, 750.0, 770.0),
        ];
        let rows = build_rows(&paths, &runs);
        assert_eq!(cell_text(&rows[0].cells[0]), "2026 / 001");
        assert_eq!(cell_text(&rows[0].cells[1]), "אישור מס'");
    }

    /// The text of the `n`th paragraph block of a cell (for multi-paragraph cells).
    fn cell_para_text(c: &Cell, n: usize) -> String {
        match c.blocks.get(n).map(|b| &b.kind) {
            Some(BlockKind::Paragraph(p)) => para_text(p),
            _ => String::new(),
        }
    }

    /// A solid filled rectangle painted-path (a cell background tint) — the input
    /// [`build_table`] reads as cell shading / a shaded header signal.
    fn fill_rect(x: f64, y: f64, w: f64, h: f64, color: [f64; 3]) -> VectorPath {
        use crate::content::Bounds;
        VectorPath {
            fill_gradient: None,
            stroke_pattern: false,
            index: 0,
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
            fill: Some(color),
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
        }
    }

    #[test]
    fn multiline_cell_with_blank_gap_splits_into_two_paragraphs() {
        // A single 1×1 ruled cell (cols x=50..350, one row y=100..170) holds two
        // text lines separated by a blank-line gap (y=150 then y=110, ~30 pt of
        // void). The cell must materialise TWO paragraph blocks (gap #75 #1), not
        // one flattened run.
        let runs = vec![
            run("First paragraph", 60.0, 150.0, 80.0),
            run("Second paragraph", 60.0, 110.0, 80.0),
        ];
        let lines = group_into_lines(&runs);
        let mut paths = vec![
            hrule(170.0, 50.0, 350.0),
            hrule(100.0, 50.0, 350.0),
            vrule(50.0, 100.0, 170.0),
            vrule(350.0, 100.0, 170.0),
        ];
        for (i, p) in paths.iter_mut().enumerate() {
            p.index = i;
        }
        let plan = plan_tables(&lines, &paths, &BTreeSet::new());
        let tbl = plan.take_if_starts_at(0).expect("table at line 0");
        let mut ids = IdGen::default();
        let BlockKind::Table(t) = build_table(&tbl, &lines, &mut ids, Rect::new)
            .expect("table block")
            .kind
        else {
            panic!("expected table");
        };
        let cell = &t.rows[0].cells[0];
        assert_eq!(
            cell.blocks.len(),
            2,
            "blank-gap cell splits into two paragraphs"
        );
        assert_eq!(cell_para_text(cell, 0), "First paragraph");
        assert_eq!(cell_para_text(cell, 1), "Second paragraph");
    }

    #[test]
    fn wrapped_cell_lines_stay_one_paragraph() {
        // Two lines at an ordinary wrap leading (14 pt step, no blank line) inside
        // one cell join into a SINGLE paragraph. Since fix a4 the lines are no
        // longer flattened into one space-joined run: each line is its own run,
        // separated by `Inline::LineBreak`, so consumers can tell them apart
        // (the flattened text is unchanged).
        let runs = vec![
            run("alpha", 60.0, 140.0, 80.0),
            run("beta", 60.0, 126.0, 80.0),
        ];
        let lines = group_into_lines(&runs);
        let mut paths = vec![
            hrule(160.0, 50.0, 350.0),
            hrule(110.0, 50.0, 350.0),
            vrule(50.0, 110.0, 160.0),
            vrule(350.0, 110.0, 160.0),
        ];
        for (i, p) in paths.iter_mut().enumerate() {
            p.index = i;
        }
        let plan = plan_tables(&lines, &paths, &BTreeSet::new());
        let tbl = plan.take_if_starts_at(0).expect("table at line 0");
        let mut ids = IdGen::default();
        let BlockKind::Table(t) = build_table(&tbl, &lines, &mut ids, Rect::new)
            .expect("table block")
            .kind
        else {
            panic!("expected table");
        };
        let cell = &t.rows[0].cells[0];
        assert_eq!(cell.blocks.len(), 1, "wrapped lines stay one paragraph");
        assert_eq!(cell_text(cell), "alpha beta");
        // Line structure (fix a4): Run("alpha"), LineBreak, Run("beta").
        let BlockKind::Paragraph(p) = &cell.blocks[0].kind else {
            panic!("expected paragraph");
        };
        assert_eq!(p.runs.len(), 3, "run, br, run");
        assert!(
            matches!(&p.runs[0], crate::model::Inline::Run(r) if r.text == "alpha"),
            "first line is its own run"
        );
        assert!(
            matches!(p.runs[1], crate::model::Inline::LineBreak),
            "a LineBreak separates the cell's lines"
        );
        assert!(
            matches!(&p.runs[2], crate::model::Inline::Run(r) if r.text == "beta"),
            "second line is its own run"
        );
    }

    #[test]
    fn cell_line_runs_keep_their_own_source_indices() {
        // Fix a4 companion: with one run per cell line, each line's run carries
        // ITS OWN source ordinals (the seam the editor's `replaceText` rides),
        // and their concatenation in reading order equals the legacy joined
        // list — nothing is lost or reordered by the per-line split.
        let mut a = run("alpha", 60.0, 140.0, 80.0);
        a.source_index = Some(4);
        let mut b = run("beta", 60.0, 126.0, 80.0);
        b.source_index = Some(9);
        let lines = group_into_lines(&[a, b]);
        let mut paths = vec![
            hrule(160.0, 50.0, 350.0),
            hrule(110.0, 50.0, 350.0),
            vrule(50.0, 110.0, 160.0),
            vrule(350.0, 110.0, 160.0),
        ];
        for (i, p) in paths.iter_mut().enumerate() {
            p.index = i;
        }
        let plan = plan_tables(&lines, &paths, &BTreeSet::new());
        let tbl = plan.take_if_starts_at(0).expect("table at line 0");
        let mut ids = IdGen::default();
        let BlockKind::Table(t) = build_table(&tbl, &lines, &mut ids, Rect::new)
            .expect("table block")
            .kind
        else {
            panic!("expected table");
        };
        let BlockKind::Paragraph(p) = &t.rows[0].cells[0].blocks[0].kind else {
            panic!("expected paragraph");
        };
        let per_run: Vec<Vec<usize>> = p
            .runs
            .iter()
            .filter_map(|i| match i {
                crate::model::Inline::Run(r) => Some(r.source_index.clone().unwrap_or_default()),
                _ => None,
            })
            .collect();
        assert_eq!(
            per_run,
            vec![vec![4], vec![9]],
            "one line = one run = its own ordinals"
        );
    }

    #[test]
    fn larger_font_leading_row_is_detected_as_header() {
        // 2 rows × 2 cols, no bold, no shading: the leading row is set in a larger
        // font (14 pt) than the body (10 pt). The size signal alone flags it as a
        // header (gap #75 #2); the body row is not.
        let big = |text: &str, x: f64, y: f64, w: f64| ReconRun {
            h: 14.0,
            size: 14.0,
            ..run(text, x, y, w)
        };
        let paths = vec![
            hrule(140.0, 50.0, 250.0),
            hrule(120.0, 50.0, 250.0),
            hrule(100.0, 50.0, 250.0),
            vrule(50.0, 100.0, 140.0),
            vrule(150.0, 100.0, 140.0),
            vrule(250.0, 100.0, 140.0),
        ];
        let runs = vec![
            big("Name", 60.0, 126.0, 40.0),
            big("City", 160.0, 126.0, 40.0),
            run("Ada", 60.0, 106.0, 30.0),
            run("Lyon", 160.0, 106.0, 30.0),
        ];
        let rows = build_rows(&paths, &runs);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].is_header, "larger-font leading row → header");
        assert!(!rows[1].is_header, "body row → not header");
    }

    #[test]
    fn shaded_leading_row_is_detected_as_header_and_cells_carry_shading() {
        // 2 rows × 2 cols, no bold, uniform size. A filled tint backs the top row
        // [y 120..140]. The shading flags the leading row as a header (gap #75 #2)
        // and each shaded cell carries the fill colour.
        let tint = [0.85, 0.90, 0.95];
        let mut paths = vec![
            hrule(140.0, 50.0, 250.0),
            hrule(120.0, 50.0, 250.0),
            hrule(100.0, 50.0, 250.0),
            vrule(50.0, 100.0, 140.0),
            vrule(150.0, 100.0, 140.0),
            vrule(250.0, 100.0, 140.0),
            // Header-row background tint covering the whole top band.
            fill_rect(50.0, 120.0, 200.0, 20.0, tint),
        ];
        for (i, p) in paths.iter_mut().enumerate() {
            p.index = i;
        }
        let runs = vec![
            run("Name", 60.0, 126.0, 40.0),
            run("City", 160.0, 126.0, 40.0),
            run("Ada", 60.0, 106.0, 30.0),
            run("Lyon", 160.0, 106.0, 30.0),
        ];
        let lines = group_into_lines(&runs);
        let plan = plan_tables(&lines, &paths, &BTreeSet::new());
        let tbl = plan.take_if_starts_at(0).expect("table at line 0");
        let mut ids = IdGen::default();
        let BlockKind::Table(t) = build_table(&tbl, &lines, &mut ids, Rect::new)
            .expect("table block")
            .kind
        else {
            panic!("expected table");
        };
        assert!(t.rows[0].is_header, "shaded leading row → header");
        assert!(!t.rows[1].is_header, "unshaded body row → not header");
        assert_eq!(
            t.rows[0].cells[0].shading,
            Some(tint),
            "header cell carries shading"
        );
        assert_eq!(t.rows[1].cells[0].shading, None, "body cell has no shading");
    }

    #[test]
    fn decimal_sep_x_weights_glyph_advances() {
        // A digit-heavy prefix: a uniform `k / n` split places "1234,5"'s comma at
        // 0.75 of the box; weighting per-glyph advances (the wide digits, the narrow
        // comma) shifts it right, to ≈ 0.773. Proof the per-glyph model (gap #75 #3)
        // is in effect rather than a uniform division.
        let x = decimal_sep_x_at("1234,5", 0.0, 1000.0, false).expect("comma is a decimal sep");
        assert!(
            x > 760.0 && x < 785.0,
            "advance-weighted sep ≈ 773, got {x}"
        );
        // A wide glyph advances more than a narrow separator.
        assert!(char_advance('5') > char_advance(','));
    }

    #[test]
    fn decimal_sep_x_uses_uniform_advances_for_monospaced_runs() {
        // Fix V3b-8: the tabular-proportional table (digits wide, comma half a
        // digit) is wrong for a monospaced face, where every glyph advances the
        // same. A Courier run must place "1234,5"'s comma at the uniform 0.75 of
        // the box — not at the proportional 0.773 — and the model must be chosen
        // from the run's own font.
        let x = decimal_sep_x_at("1234,5", 0.0, 1000.0, true).expect("comma is a decimal sep");
        assert!(
            (x - 750.0).abs() < 1.0,
            "uniform-advance sep = 750 (0.75 of the box), got {x}"
        );

        // Family-name signal: a (subset-prefixed) Courier run selects the
        // monospace model even without a trustworthy measured width.
        let courier = ReconRun {
            style: TextStyle {
                family: "ABCDEF+CourierNew".to_string(),
                ..TextStyle::default()
            },
            ..run("1234,5", 0.0, 700.0, 1000.0)
        };
        assert!(run_uses_mono_advances(&courier), "Courier family ⇒ mono");
        let xc = decimal_sep_x(&courier).expect("decimal sep on the Courier run");
        assert!((xc - 750.0).abs() < 1.0, "Courier sep at 0.75, got {xc}");

        // Width signal: an unnamed face whose measured width matches the
        // monospace prediction (0.6 em × 6 glyphs × 10 pt = 36) and not the
        // proportional one (30.58) is read as monospaced.
        let mono_w = run("1234,5", 0.0, 700.0, 36.0);
        assert!(
            run_uses_mono_advances(&mono_w),
            "a mono-consistent measured width selects the mono model"
        );

        // A Helvetica-consistent width keeps the proportional model, and a
        // synthetic width matching neither prediction defaults to proportional
        // (the test-fixture case: w=1000 at size 10 is inconsistent with both).
        let prop_w = run("1234,5", 0.0, 700.0, 30.6);
        assert!(!run_uses_mono_advances(&prop_w), "prop width stays prop");
        let synthetic = run("1234,5", 0.0, 700.0, 1000.0);
        assert!(
            !run_uses_mono_advances(&synthetic),
            "a width matching neither model defaults to proportional"
        );
    }

    #[test]
    fn cell_text_joins_split_word_runs_gap_aware() {
        // A CERFA title cell draws one word across several embedded fonts:
        // "ENFANTS" = "ENFANT"+"S" butting (gap ≈ 0), "MINEURS" = "MINEUR"+"S"
        // butting, with a real inter-word gap between the two words. The cell must
        // read "ENFANTS MINEURS", never "ENFANT S MINEUR S". A single 1×1 ruled
        // cell (columns x=50..350, rows y=100..140) holds the runs at y≈120.
        let paths = vec![
            hrule(140.0, 50.0, 350.0),
            hrule(100.0, 50.0, 350.0),
            vrule(50.0, 100.0, 140.0),
            vrule(350.0, 100.0, 140.0),
        ];
        let runs = vec![
            run("ENFANT", 60.0, 116.0, 40.0),  // x 60..100
            run("S", 100.0, 116.0, 6.0),       // butts → join → "ENFANTS"
            run("MINEUR", 130.0, 116.0, 40.0), // gap 130-106 = 24 → space
            run("S", 170.0, 116.0, 6.0),       // butts → join → "MINEURS"
        ];
        let rows = build_rows(&paths, &runs);
        assert_eq!(rows.len(), 1, "one ruled band → one row");
        assert_eq!(rows[0].cells.len(), 1, "one column → one cell");
        assert_eq!(cell_text(&rows[0].cells[0]), "ENFANTS MINEURS");
    }

    #[test]
    fn header_spanning_two_columns_gets_col_span_2() {
        // 2 rows × 3 columns. Columns at x=50,150,250,350; rows at y=140,120,100.
        // The interior vertical at x=150 is drawn **only in the bottom row**
        // [100,120] — it is missing across the header band [120,140]. So the top
        // cell spans columns 0+1 (col_span 2); x=250 is full-height, capping the
        // span. The bottom row stays three 1×1 cells.
        let paths = vec![
            hrule(140.0, 50.0, 350.0),
            hrule(120.0, 50.0, 350.0),
            hrule(100.0, 50.0, 350.0),
            // Outer verticals: full height.
            vrule(50.0, 100.0, 140.0),
            vrule(350.0, 100.0, 140.0),
            // x=150 interior: ONLY bottom row → absent in the header band.
            vrule(150.0, 100.0, 120.0),
            // x=250 interior: full height → present everywhere (caps the span).
            vrule(250.0, 100.0, 140.0),
        ];
        let runs = vec![
            // Header text sits in the merged region (col 0).
            run("Billing address", 60.0, 126.0, 80.0),
            run("Qty", 260.0, 126.0, 20.0),
            run("Rue de Paris", 60.0, 106.0, 40.0),
            run("75001", 160.0, 106.0, 30.0),
            run("3", 260.0, 106.0, 10.0),
        ];
        let rows = build_rows(&paths, &runs);
        assert_eq!(rows.len(), 2, "two rows");

        // Top row: a spanning cell (col_span 2) then a 1×1 cell ⇒ 2 cells total.
        assert_eq!(rows[0].cells.len(), 2, "header row merges to 2 cells");
        assert_eq!(
            rows[0].cells[0].col_span, 2,
            "header cell spans two columns"
        );
        assert_eq!(rows[0].cells[0].row_span, 1);
        assert_eq!(cell_text(&rows[0].cells[0]), "Billing address");
        assert_eq!(rows[0].cells[1].col_span, 1, "third column not merged");
        assert_eq!(cell_text(&rows[0].cells[1]), "Qty");

        // Bottom row: three full 1×1 cells (every interior divider present).
        assert_eq!(rows[1].cells.len(), 3, "body row keeps three cells");
        assert!(rows[1]
            .cells
            .iter()
            .all(|c| c.col_span == 1 && c.row_span == 1));
    }

    #[test]
    fn bold_first_row_is_detected_as_header() {
        // 2 rows × 2 cols, fully ruled. The top band [120,140] holds bold runs
        // (a header), the bottom band [100,120] holds plain runs. The leading row
        // is marked `is_header`; the body row is not.
        let paths = vec![
            hrule(140.0, 50.0, 250.0),
            hrule(120.0, 50.0, 250.0),
            hrule(100.0, 50.0, 250.0),
            vrule(50.0, 100.0, 140.0),
            vrule(150.0, 100.0, 140.0),
            vrule(250.0, 100.0, 140.0),
        ];
        let runs = vec![
            run_bold("Name", 60.0, 126.0, 40.0),
            run_bold("City", 160.0, 126.0, 40.0),
            run("Ada", 60.0, 106.0, 30.0),
            run("Lyon", 160.0, 106.0, 30.0),
        ];
        let rows = build_rows(&paths, &runs);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].is_header, "bold leading row → header");
        assert!(!rows[1].is_header, "plain body row → not header");
    }

    #[test]
    fn uniform_table_has_no_header_row() {
        // The same grid with NO bold anywhere: a plain data table must not flag any
        // header row (conservative — zero false positives).
        let paths = vec![
            hrule(140.0, 50.0, 250.0),
            hrule(120.0, 50.0, 250.0),
            hrule(100.0, 50.0, 250.0),
            vrule(50.0, 100.0, 140.0),
            vrule(150.0, 100.0, 140.0),
            vrule(250.0, 100.0, 140.0),
        ];
        let runs = vec![
            run("Name", 60.0, 126.0, 40.0),
            run("City", 160.0, 126.0, 40.0),
            run("Ada", 60.0, 106.0, 30.0),
            run("Lyon", 160.0, 106.0, 30.0),
        ];
        let rows = build_rows(&paths, &runs);
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter().all(|r| !r.is_header),
            "uniform table has no header row"
        );
    }

    #[test]
    fn cell_spanning_two_rows_gets_row_span_2() {
        // 2 rows × 2 columns. The horizontal divider at y=120 is drawn **only in
        // the right column** [150,250] — missing under the left column. So the
        // left cell spans both rows (row_span 2); the right column stays two
        // 1×1 cells. No interior vertical is missing ⇒ no column merge.
        let paths = vec![
            hrule(140.0, 50.0, 250.0),
            hrule(100.0, 50.0, 250.0),
            // Interior horizontal at y=120: ONLY the right column.
            hrule(120.0, 150.0, 250.0),
            vrule(50.0, 100.0, 140.0),
            vrule(150.0, 100.0, 140.0),
            vrule(250.0, 100.0, 140.0),
        ];
        let runs = vec![
            run("Logo", 60.0, 116.0, 40.0),
            run("Name", 160.0, 126.0, 40.0),
            run("Addr", 160.0, 106.0, 40.0),
        ];
        let rows = build_rows(&paths, &runs);
        assert_eq!(rows.len(), 2);

        // Top row: left cell row_span 2 (col 0) + right 1×1 ⇒ 2 cells.
        assert_eq!(rows[0].cells.len(), 2);
        assert_eq!(rows[0].cells[0].row_span, 2, "left cell spans two rows");
        assert_eq!(rows[0].cells[0].col_span, 1, "left cell is one column");
        assert_eq!(cell_text(&rows[0].cells[0]), "Logo");

        // Bottom row: the left slot is covered by the row span above, so the row
        // supplies only the right cell.
        assert_eq!(rows[1].cells.len(), 1, "left slot absorbed by the row span");
        assert_eq!(cell_text(&rows[1].cells[0]), "Addr");
    }

    #[test]
    fn fully_ruled_grid_keeps_unit_cells() {
        // The conservative contract: when **every** interior rule is drawn, no
        // cell merges — output is the plain 1×1 grid (guards against the merge
        // inference firing spuriously on a normal data table).
        let paths = vec![
            hrule(140.0, 50.0, 250.0),
            hrule(120.0, 50.0, 250.0),
            hrule(100.0, 50.0, 250.0),
            vrule(50.0, 100.0, 140.0),
            vrule(150.0, 100.0, 140.0),
            vrule(250.0, 100.0, 140.0),
        ];
        let runs = vec![
            run("A", 60.0, 126.0, 30.0),
            run("B", 160.0, 126.0, 30.0),
            run("C", 60.0, 106.0, 30.0),
            run("D", 160.0, 106.0, 30.0),
        ];
        let rows = build_rows(&paths, &runs);
        assert_eq!(rows.len(), 2);
        for row in &rows {
            assert_eq!(row.cells.len(), 2, "every row keeps both cells");
            assert!(
                row.cells.iter().all(|c| c.col_span == 1 && c.row_span == 1),
                "fully-ruled grid produces only 1×1 cells"
            );
        }
    }

    /// Count the `Table` blocks emitted for a page, the way `reconstruct_page`
    /// does: walk every line, materialise the table that starts there.
    fn count_tables(lines: &[ReconLine], paths: &[VectorPath]) -> usize {
        let plan = plan_tables(lines, paths, &BTreeSet::new());
        let mut ids = IdGen::default();
        let mut n = 0;
        for li in 0..lines.len() {
            if let Some(tbl) = plan.take_if_starts_at(li) {
                if let Some(block) = build_table(&tbl, lines, &mut ids, Rect::new) {
                    if matches!(block.kind, BlockKind::Table(_)) {
                        n += 1;
                    }
                }
            }
        }
        n
    }

    #[test]
    fn two_stacked_ruled_tables_yield_two_tables() {
        // GAP #5 — two distinct ruled grids stacked on one page, separated by a
        // clear vertical void. Table A (top) at y∈[300,340], Table B (bottom) at
        // y∈[100,140]; the 160-unit gap (140 → 300) carries no rule. Before the
        // fix these fused into ONE englobing grid (then dropped by the sanity gate,
        // losing both). Now the rules are segmented into two bands ⇒ two tables.
        let mut paths = vec![
            // Table A: 2×2, columns x=50,150,250; rows y=300,320,340.
            hrule(300.0, 50.0, 250.0),
            hrule(320.0, 50.0, 250.0),
            hrule(340.0, 50.0, 250.0),
            vrule(50.0, 300.0, 340.0),
            vrule(150.0, 300.0, 340.0),
            vrule(250.0, 300.0, 340.0),
            // Table B: 2×2, columns x=50,150,250; rows y=100,120,140.
            hrule(100.0, 50.0, 250.0),
            hrule(120.0, 50.0, 250.0),
            hrule(140.0, 50.0, 250.0),
            vrule(50.0, 100.0, 140.0),
            vrule(150.0, 100.0, 140.0),
            vrule(250.0, 100.0, 140.0),
        ];
        for (i, p) in paths.iter_mut().enumerate() {
            p.index = i;
        }
        let runs = vec![
            // Table A cells.
            run("Name", 60.0, 322.0, 40.0),
            run("Age", 160.0, 322.0, 30.0),
            run("Alice", 60.0, 302.0, 40.0),
            run("30", 160.0, 302.0, 20.0),
            // Table B cells.
            run("Item", 60.0, 122.0, 40.0),
            run("Qty", 160.0, 122.0, 30.0),
            run("Pen", 60.0, 102.0, 40.0),
            run("5", 160.0, 102.0, 20.0),
        ];
        let lines = group_into_lines(&runs);

        assert_eq!(
            count_tables(&lines, &paths),
            2,
            "two stacked ruled tables must yield two Table blocks, not one fused (or zero)"
        );

        // Both bands' paths are claimed, none leak back to the shape pass.
        let plan = plan_tables(&lines, &paths, &BTreeSet::new());
        for i in 0..paths.len() {
            assert!(
                plan.uses_path(i),
                "rule path {i} should be owned by a table"
            );
        }
    }

    #[test]
    fn single_ruled_grid_stays_one_table() {
        // Non-regression on the table *count*: a single fully-ruled grid — even a
        // tall one with several rows — must come back as exactly ONE table (its
        // frame verticals bridge the full height, so the band segmenter never
        // splits it).
        let mut paths = vec![
            hrule(100.0, 50.0, 250.0),
            hrule(130.0, 50.0, 250.0),
            hrule(160.0, 50.0, 250.0),
            hrule(190.0, 50.0, 250.0),
            vrule(50.0, 100.0, 190.0),
            vrule(150.0, 100.0, 190.0),
            vrule(250.0, 100.0, 190.0),
        ];
        for (i, p) in paths.iter_mut().enumerate() {
            p.index = i;
        }
        let runs = vec![
            run("A", 60.0, 172.0, 30.0),
            run("B", 160.0, 172.0, 30.0),
            run("C", 60.0, 142.0, 30.0),
            run("D", 160.0, 142.0, 30.0),
            run("E", 60.0, 112.0, 30.0),
            run("F", 160.0, 112.0, 30.0),
        ];
        let lines = group_into_lines(&runs);
        assert_eq!(
            count_tables(&lines, &paths),
            1,
            "a single (tall) ruled grid stays one table"
        );
    }

    #[test]
    fn two_stacked_borderless_tables_yield_two_tables() {
        // Two borderless lists stacked on one page, separated by a band of prose.
        // List A (top) at y≈700/684, list B (bottom) at y≈300/284; the ~380-unit
        // baseline void splits them into two regions, each rebuilt with its own
        // column anchors ⇒ two tables.
        let runs = vec![
            // List A.
            run("Product", 72.0, 700.0, 50.0),
            run("Price", 300.0, 700.0, 40.0),
            run("Widget", 72.0, 684.0, 50.0),
            run("9.99", 300.0, 684.0, 30.0),
            // List B (different right column position is fine — anchors are local).
            run("City", 72.0, 300.0, 50.0),
            run("Pop", 320.0, 300.0, 40.0),
            run("Paris", 72.0, 284.0, 50.0),
            run("2M", 320.0, 284.0, 30.0),
        ];
        let lines = group_into_lines(&runs);
        assert_eq!(
            count_tables(&lines, &[]),
            2,
            "two stacked borderless tables must yield two Table blocks"
        );
    }

    #[test]
    fn segment_rule_bands_splits_on_gap_not_on_row_pitch() {
        // The segmenter splits on an inter-table void but never on a normal row
        // pitch. Build raw HSeg/VSeg directly.
        let h = |y: f64| HSeg {
            y,
            x0: 50.0,
            x1: 250.0,
            path: 0,
        };
        let v = |x: f64, y0: f64, y1: f64| VSeg { x, y0, y1, path: 0 };

        // One grid: rows 100/120/140, verticals bridge full height → ONE band.
        let h1 = vec![h(100.0), h(120.0), h(140.0)];
        let v1 = vec![v(50.0, 100.0, 140.0), v(250.0, 100.0, 140.0)];
        assert_eq!(
            segment_rule_bands(&h1, &v1).len(),
            1,
            "a single framed grid is one band"
        );

        // Two grids: [100..140] and [300..340], 160-unit void → TWO bands.
        let h2 = vec![h(100.0), h(120.0), h(140.0), h(300.0), h(320.0), h(340.0)];
        let v2 = vec![
            v(50.0, 100.0, 140.0),
            v(250.0, 100.0, 140.0),
            v(50.0, 300.0, 340.0),
            v(250.0, 300.0, 340.0),
        ];
        assert_eq!(
            segment_rule_bands(&h2, &v2).len(),
            2,
            "two grids separated by a void are two bands"
        );
    }

    // ── R8: right-aligned / decimal borderless columns ───────────────────────

    /// Build the (single) borderless table a layout produces, or `None`.
    fn borderless_table(lines: &[ReconLine]) -> Option<Table> {
        let plan = plan_tables(lines, &[], &BTreeSet::new());
        let mut ids = IdGen::default();
        for li in 0..lines.len() {
            if let Some(tbl) = plan.take_if_starts_at(li) {
                if let Some(block) = build_table(&tbl, lines, &mut ids, Rect::new) {
                    if let BlockKind::Table(t) = block.kind {
                        return Some(t);
                    }
                }
            }
        }
        None
    }

    fn cell_align(c: &Cell) -> Align {
        match c.blocks.first().map(|b| &b.kind) {
            Some(BlockKind::Paragraph(p)) => p.style.align,
            _ => Align::Left,
        }
    }

    #[test]
    fn detect_columns_separates_left_label_from_right_amount() {
        // Unit-level: a left-aligned label column (left edge x=72) and a
        // right-aligned amount column (right edge 540, scattered left edges) must
        // resolve to exactly TWO columns — Left then Right — not three shattered
        // numeric columns. Left-edge-only clustering produced four anchors here.
        let edges = vec![
            // labels: (left, right, decimal_x) — left edge fixed, varying widths,
            // no decimal separator.
            (72.0, 112.0, None),
            (72.0, 192.0, None),
            (72.0, 132.0, None),
            // amounts: right edge fixed at 540, widely varying left edge. These
            // amounts carry no fractional text in this unit test (the edges are
            // synthetic), so they stay a right-aligned column, not a decimal one.
            (490.0, 540.0, None),
            (465.0, 540.0, None),
            (520.0, 540.0, None),
        ];
        let cols = detect_columns(&edges, 20.0);
        assert_eq!(cols.len(), 2, "label + amount = 2 columns, got {cols:?}");
        assert_eq!(cols[0].align, Align::Left, "label column is left-aligned");
        assert_eq!(
            cols[1].align,
            Align::Right,
            "amount column is right-aligned"
        );
        // The right column's anchor is its shared right edge.
        assert!(
            (cols[1].anchor - 540.0).abs() < 1.0,
            "right anchor ≈ 540, got {}",
            cols[1].anchor
        );
    }

    #[test]
    fn borderless_invoice_right_aligned_amounts_is_one_amount_column() {
        // GAP #7 — a borderless "Libellé … Montant" table: labels left-aligned
        // (x=72, variable widths), amounts right-aligned (right edge=540, widely
        // varying left edges so left-edge clustering would shatter the column into
        // three). Must become a 2-column table (label + amount), not 4 columns and
        // not fused prose.
        let runs = vec![
            // Header row.
            run("Libelle", 72.0, 700.0, 40.0),  // right 112
            run("Montant", 490.0, 700.0, 50.0), // right 540
            // "Consulting services" 1.234,00
            run("Consulting services", 72.0, 684.0, 120.0), // right 192
            run("1.234,00", 480.0, 684.0, 60.0),            // right 540
            // "Travel" 99,50
            run("Travel", 72.0, 668.0, 40.0), // right 112
            run("99,50", 505.0, 668.0, 35.0), // right 540
            // "Software license" 12.345,67
            run("Software license", 72.0, 652.0, 100.0), // right 172
            run("12.345,67", 465.0, 652.0, 75.0),        // right 540
        ];
        let lines = group_into_lines(&runs);
        let table = borderless_table(&lines).expect("invoice rows form a borderless table");
        assert_eq!(
            table.rows.len(),
            4,
            "four rows (header + 3 lines), got {}",
            table.rows.len()
        );
        // Every row has exactly two cells: the amount column did not shatter.
        for (ri, row) in table.rows.iter().enumerate() {
            assert_eq!(
                row.cells.len(),
                2,
                "row {ri} must have 2 cells (label + amount), got {}",
                row.cells.len()
            );
        }
        // Labels land in column 0, amounts in column 1.
        assert_eq!(cell_text(&table.rows[1].cells[0]), "Consulting services");
        assert_eq!(cell_text(&table.rows[1].cells[1]), "1.234,00");
        assert_eq!(cell_text(&table.rows[3].cells[1]), "12.345,67");
        // Borderless ⇒ no widened border.
        assert_eq!(table.border.width, 0.0);
        // Bonus #3: the amount column is marked right-aligned; the label column is
        // left-aligned.
        assert_eq!(
            cell_align(&table.rows[1].cells[0]),
            Align::Left,
            "label cell is left-aligned"
        );
        assert_eq!(
            cell_align(&table.rows[1].cells[1]),
            Align::Right,
            "amount cell is right-aligned"
        );
    }

    #[test]
    fn borderless_three_columns_mixed_alignment() {
        // A 3-column borderless table: left-aligned label, left-aligned quantity,
        // right-aligned amount (shared right edge 540). All three must be detected
        // with the correct per-column alignment.
        let runs = vec![
            run("Item", 72.0, 700.0, 40.0),      // label, left @72
            run("Qty", 260.0, 700.0, 30.0),      // qty, left @260
            run("Total", 490.0, 700.0, 50.0),    // amount header, right 540
            run("Apples", 72.0, 684.0, 60.0),    // left @72
            run("3", 260.0, 684.0, 12.0),        // left @260
            run("1.234,00", 480.0, 684.0, 60.0), // right 540
            run("Pears", 72.0, 668.0, 50.0),     // left @72
            run("12", 260.0, 668.0, 22.0),       // left @260
            run("99,50", 505.0, 668.0, 35.0),    // right 540
        ];
        let lines = group_into_lines(&runs);
        let table = borderless_table(&lines).expect("three-column mixed table");
        assert_eq!(table.rows.len(), 3, "three rows");
        for (ri, row) in table.rows.iter().enumerate() {
            assert_eq!(row.cells.len(), 3, "row {ri} has 3 columns");
        }
        // Alignment per column on a data row.
        let data = &table.rows[1];
        assert_eq!(cell_align(&data.cells[0]), Align::Left, "label left");
        assert_eq!(cell_align(&data.cells[1]), Align::Left, "qty left");
        assert_eq!(cell_align(&data.cells[2]), Align::Right, "amount right");
        assert_eq!(cell_text(&data.cells[0]), "Apples");
        assert_eq!(cell_text(&data.cells[2]), "1.234,00");
    }

    #[test]
    fn borderless_left_aligned_table_still_detected_unchanged() {
        // Non-regression: a plain left-aligned borderless table (both columns share
        // their left edge) is detected exactly as before — two columns, both
        // left-aligned, three rows.
        let runs = vec![
            run("Name", 72.0, 700.0, 50.0),
            run("Role", 300.0, 700.0, 50.0),
            run("Alice", 72.0, 684.0, 50.0),
            run("Engineer", 300.0, 684.0, 70.0),
            run("Bob", 72.0, 668.0, 50.0),
            run("Designer", 300.0, 668.0, 70.0),
        ];
        let lines = group_into_lines(&runs);
        let table = borderless_table(&lines).expect("left-aligned borderless table");
        assert_eq!(table.rows.len(), 3, "three rows");
        for row in &table.rows {
            assert_eq!(row.cells.len(), 2, "two columns");
            for cell in &row.cells {
                assert_eq!(
                    cell_align(cell),
                    Align::Left,
                    "left-aligned columns stay left-aligned"
                );
            }
        }
        assert_eq!(cell_text(&table.rows[1].cells[0]), "Alice");
        assert_eq!(cell_text(&table.rows[1].cells[1]), "Engineer");
    }

    #[test]
    fn right_ragged_prose_is_not_promoted_to_a_table() {
        // Anti-prose: ordinary single-column body text. The left edges share x=72
        // but the right edges are ragged (justified-off prose), so NEITHER edge
        // family yields a second column — it must stay prose, never a table.
        let runs = vec![
            run("The quick brown fox jumps over", 72.0, 700.0, 180.0),
            run("the lazy dog while the sun sets", 72.0, 686.0, 188.0),
            run("slowly behind the distant hills", 72.0, 672.0, 176.0),
            run("and the evening grows quiet now", 72.0, 658.0, 184.0),
        ];
        let lines = group_into_lines(&runs);
        let plan = plan_tables(&lines, &[], &BTreeSet::new());
        assert!(
            plan.take_if_starts_at(0).is_none(),
            "single-column ragged prose stays prose"
        );
        assert!(borderless_table(&lines).is_none());
    }

    #[test]
    fn coincidental_shared_right_edge_in_prose_is_not_a_table() {
        // Stronger anti-prose: two lines happen to end at the same right edge (a
        // coincidence justified text can produce) but there is no left-aligned
        // second column and no consistent interior column — still single-column,
        // so not promoted.
        let runs = vec![
            run("First paragraph line ending here", 72.0, 700.0, 200.0), // right 272
            run("A different second line ends too", 72.0, 686.0, 200.0), // right 272
            run("Third line is a bit shorter ok", 72.0, 672.0, 170.0),
        ];
        let lines = group_into_lines(&runs);
        let plan = plan_tables(&lines, &[], &BTreeSet::new());
        assert!(
            plan.take_if_starts_at(0).is_none(),
            "a shared right edge alone is not a column"
        );
    }

    // ── R10: decimal-tab borderless columns (varying decimal counts) ─────────

    #[test]
    fn decimal_sep_x_locates_the_separator() {
        // The estimate places the separator proportionally inside the run box. For
        // a box [400, 480] (w=80), the `,` of "12,00" (offset 2 of 5) lands near the
        // middle; an integer or a trailing-dot string has no decimal separator.
        let x = decimal_sep_x_at("12,00", 400.0, 80.0, false).expect("comma is a decimal sep");
        assert!((x - 440.0).abs() < 1.0, "sep ≈ 440 (mid box), got {x}");
        // "1.234,00": the LAST separator (the comma) is the decimal point, not the
        // thousands dot.
        let x2 = decimal_sep_x_at("1.234,00", 400.0, 80.0, false).expect("last sep is the comma");
        assert!(
            x2 > 440.0,
            "decimal sep is the comma (right of centre), got {x2}"
        );
        // Non-decimal text returns None.
        assert!(
            decimal_sep_x_at("Total", 0.0, 50.0, false).is_none(),
            "word: no separator"
        );
        assert!(
            decimal_sep_x_at("42", 0.0, 20.0, false).is_none(),
            "integer: no separator"
        );
        assert!(
            decimal_sep_x_at("End of sentence.", 0.0, 90.0, false).is_none(),
            "trailing dot is not a decimal separator"
        );
        assert!(
            decimal_sep_x_at("1.234.567", 0.0, 60.0, false).is_none(),
            "grouped integer (no fractional part) is not a decimal value"
        );
    }

    #[test]
    fn detect_columns_groups_varying_decimal_amounts_into_one_column() {
        // R10 unit-level: a left-aligned label column plus amounts whose DECIMAL
        // SEPARATORS align at X=500 but whose left edges (440..480, spread 40) AND
        // right edges (510..545, spread 35) both scatter beyond col_gap (20). Pure
        // R8 left/right clustering shatters the amounts into singletons (no column
        // survives); the decimal family recovers a single amount column.
        let edges_with_dec: Vec<(f64, f64, Option<f64>)> = vec![
            // labels: left edge fixed at 72, ragged right edges.
            (72.0, 110.0, None),
            (72.0, 190.0, None),
            (72.0, 130.0, None),
            // amounts "1,5" / "12,00" / "3,75"-like: separator X = 500, scattered edges.
            (480.0, 510.0, Some(500.0)),
            (450.0, 525.0, Some(500.0)),
            (440.0, 545.0, Some(500.0)),
        ];
        let cols = detect_columns(&edges_with_dec, 20.0);
        assert_eq!(
            cols.len(),
            2,
            "label + decimal amount = 2 columns, got {cols:?}"
        );
        assert_eq!(cols[0].align, Align::Left, "label column is left-aligned");
        assert!(!cols[0].decimal, "label column is not a decimal column");
        // The amount column is a decimal column anchored on the separator X (≈500),
        // reported as right-aligned (no Align::Decimal variant).
        assert!(cols[1].decimal, "amount column is detected as decimal");
        assert_eq!(
            cols[1].align,
            Align::Right,
            "decimal column reports as Right"
        );
        assert!(
            (cols[1].anchor - 500.0).abs() < 1.0,
            "decimal anchor ≈ separator X 500, got {}",
            cols[1].anchor
        );

        // Proof the decimal path is what saves it: drop the separator info and the
        // SAME scattered edges no longer yield an amount column at all (R8 alone).
        let edges_no_dec: Vec<(f64, f64, Option<f64>)> = edges_with_dec
            .iter()
            .map(|&(l, r, _)| (l, r, None))
            .collect();
        let r8_only = detect_columns(&edges_no_dec, 20.0);
        assert!(
            r8_only.len() < 2,
            "without the decimal family these amounts shatter (no 2nd column), got {r8_only:?}"
        );
    }

    #[test]
    fn borderless_varying_decimal_amounts_is_one_amount_column() {
        // R10 integration: a "Libellé … Montant" table where amounts have DIFFERENT
        // decimal counts (1, 2 and 3 decimals) so their separators align but their
        // left edges scatter (436..468, spread > col_gap) — exactly the case R8's
        // right-edge approximation could not hold. Must resolve to a 2-column table
        // (label + amount), with the amount column right-aligned.
        // Amounts placed so the decimal separator sits at X≈480 (8px/char widths).
        let runs = vec![
            // Header.
            run("Libelle", 72.0, 700.0, 56.0),  // right 128
            run("Montant", 440.0, 700.0, 56.0), // header over the amount column
            // "5,5"  (1 decimal)   x=468 w=24  right=492
            run("Service", 72.0, 684.0, 56.0),
            run("5,5", 468.0, 684.0, 24.0),
            // "1.250,00" (2 decimals) x=436 w=64 right=500
            run("Materiel divers", 72.0, 668.0, 120.0),
            run("1.250,00", 436.0, 668.0, 64.0),
            // "99,750" (3 decimals) x=460 w=48 right=508
            run("Quantite", 72.0, 652.0, 64.0),
            run("99,750", 460.0, 652.0, 48.0),
        ];
        let lines = group_into_lines(&runs);
        let table = borderless_table(&lines).expect("decimal-aligned amounts form a table");
        assert_eq!(
            table.rows.len(),
            4,
            "four rows (header + 3 lines), got {}",
            table.rows.len()
        );
        // Each row has exactly two cells: the amount column did not shatter into
        // several decimal-count columns.
        for (ri, row) in table.rows.iter().enumerate() {
            assert_eq!(
                row.cells.len(),
                2,
                "row {ri} must have 2 cells (label + amount), got {}",
                row.cells.len()
            );
        }
        // Amounts land together in column 1.
        assert_eq!(cell_text(&table.rows[2].cells[1]), "1.250,00");
        assert_eq!(cell_text(&table.rows[3].cells[1]), "99,750");
        // The amount column is right-aligned (decimal reported as Right).
        assert_eq!(
            cell_align(&table.rows[2].cells[1]),
            Align::Right,
            "amount cell is right-aligned"
        );
        assert_eq!(
            cell_align(&table.rows[1].cells[0]),
            Align::Left,
            "label cell is left-aligned"
        );
        // Borderless ⇒ no widened border.
        assert_eq!(table.border.width, 0.0);
    }

    // ── prose-notice (full-measure prose, two runs per line) vs real table rows ──
    //
    // Captured from CERFA s3705 page 1. The notice prose has a content stream that
    // emits two `Tj` per visual line: a left run on the margin and a right run that
    // reaches the right margin. [`detect_columns`] then sees a Left column (margin)
    // and a Right column (page edge), and every line "hits ≥ 2 columns" — but the
    // two runs are horizontally continuous (no empty gutter between them), so it is
    // a wrapped paragraph, not a table row. [`line_has_gutter`] makes the call.

    /// A run spanning `[x, x1]` on baseline `y`, 12 pt — the geometry the
    /// borderless detector reads (left/right edges + height).
    fn span(text: &str, x: f64, y: f64, x1: f64) -> ReconRun {
        ReconRun {
            paint_index: None,
            text: text.to_string(),
            x,
            y,
            w: x1 - x,
            h: 12.0,
            size: 12.0,
            style: TextStyle::default(),
            rotation: 0.0,
            source_index: None,
            underline: false,
            strike: false,
        }
    }

    #[test]
    fn cerfa_prose_notice_two_runs_per_line_is_not_a_table() {
        // CERFA s3705 block-8 geometry: five wrapped notice lines, each split into a
        // left run (margin ≈ x45) and a right run reaching ≈ x550. The runs of each
        // line are continuous (inter-run gaps ≤ 18 pt), so there is no real gutter
        // and the paragraph must NOT be promoted to a borderless table.
        let runs = vec![
            span("Si vous relevez du regime", 45.0, 731.0, 428.0),
            span("r detache depuis la France", 428.0, 731.0, 532.0),
            span("ou retraite, vous devez", 44.0, 720.0, 346.0),
            span("s et ceux des membres", 364.0, 720.0, 544.0),
            span("devez fournir les informations", 45.0, 710.0, 261.0),
            span("lieu de residence en France", 265.0, 710.0, 555.0),
            span("- soit le formulaire S1", 45.0, 686.0, 445.0),
            span("si vous etes ressortissant", 450.0, 686.0, 551.0),
            span("- soit le", 45.0, 662.0, 77.0),
            span("ertificat d'assujettissement", 77.0, 662.0, 450.0),
            span("la France par un accord", 454.0, 662.0, 550.0),
        ];
        let lines = group_into_lines(&runs);
        // No ruling lines → only the borderless path can fire. It must not.
        let plan = plan_tables(&lines, &[], &BTreeSet::new());
        assert!(
            (0..lines.len()).all(|i| plan.take_if_starts_at(i).is_none()),
            "full-measure prose split into two runs per line stays prose, not a table"
        );
        assert!(
            borderless_table(&lines).is_none(),
            "no borderless table is built from the notice prose"
        );
    }

    #[test]
    fn two_runs_per_line_with_a_real_gutter_is_still_a_table() {
        // The guard must not reject a genuine two-column borderless table whose rows
        // also carry two runs each — here a left label and a right value separated
        // by a wide blank gutter (label ends ≈ x120, value starts ≈ x300 ⇒ 180 pt
        // gutter, far above the prose floor). This stays a 2-column table.
        let runs = vec![
            span("Product name", 72.0, 700.0, 150.0),
            span("Unit price", 300.0, 700.0, 360.0),
            span("Widget assembly", 72.0, 684.0, 160.0),
            span("12,50", 300.0, 684.0, 330.0),
            span("Bolt pack", 72.0, 668.0, 130.0),
            span("3,75", 300.0, 668.0, 326.0),
        ];
        let lines = group_into_lines(&runs);
        let table = borderless_table(&lines)
            .expect("two columns with a real gutter remain a borderless table");
        assert_eq!(table.rows.len(), 3, "header + two data rows");
        for row in &table.rows {
            assert_eq!(row.cells.len(), 2, "two cells per row (label + value)");
        }
        assert_eq!(cell_text(&table.rows[1].cells[0]), "Widget assembly");
        assert_eq!(cell_text(&table.rows[1].cells[1]), "12,50");
    }

    #[test]
    fn line_has_gutter_separates_prose_rows_from_table_rows() {
        // gutter floor = 2.5 × 12 pt body = 30 pt (the value the borderless planner
        // uses for this fixture height).
        let gutter_min = 30.0;

        // Prose row (CERFA notice y=720): two continuous runs, inter-run gap 18 pt.
        let prose = group_into_lines(&[
            span("ou retraite, vous devez", 44.0, 720.0, 346.0),
            span("s et ceux des membres", 364.0, 720.0, 544.0),
        ]);
        assert_eq!(prose.len(), 1, "one baseline band");
        assert!(
            !line_has_gutter(&prose[0], gutter_min),
            "continuous wrapped prose has no inter-cell gutter"
        );

        // Real table row (CERFA NOM/PRENOM y=592): left cell ends ≈ x263, right cell
        // starts ≈ x338 ⇒ a 75 pt blank gutter.
        let table_row = group_into_lines(&[
            span("NOM :", 44.0, 592.0, 73.0),
            span("...............", 77.0, 592.0, 263.0),
            span("NOM :", 338.0, 592.0, 367.0),
            span("...............", 371.0, 592.0, 557.0),
        ]);
        assert_eq!(table_row.len(), 1);
        assert!(
            line_has_gutter(&table_row[0], gutter_min),
            "a real two-column row shows a wide blank gutter"
        );

        // Dense footer with stacked/overlapping runs must NOT fake a gutter: the
        // merged occupied band is continuous, so the largest hole is tiny.
        let footer = group_into_lines(&[
            span("La loi rend passible", 30.0, 38.0, 440.0),
            span("'obtenir", 372.0, 38.0, 392.0), // overlaps the previous run
            span("e obtenir communication", 445.0, 38.0, 551.0), // 5 pt after x440
        ]);
        assert_eq!(footer.len(), 1);
        assert!(
            !line_has_gutter(&footer[0], gutter_min),
            "overlapping footer runs collapse to one band — no spurious gutter"
        );
    }

    #[test]
    fn decimals_scattered_in_prose_are_not_promoted_to_a_table() {
        // R10 anti-prose: a single column of body text that merely *mentions*
        // numbers with decimals must not become a table. The lines share their left
        // edge (prose), there is no aligned separator forming a real column, and no
        // second column — so the decimal family must not manufacture one.
        let runs = vec![
            run("The total was 12,50 last quarter", 72.0, 700.0, 190.0),
            run("but only 3,7 in the prior period", 72.0, 686.0, 188.0),
            run("and roughly 145,99 the year before", 72.0, 672.0, 196.0),
        ];
        let lines = group_into_lines(&runs);
        let plan = plan_tables(&lines, &[], &BTreeSet::new());
        assert!(
            plan.take_if_starts_at(0).is_none(),
            "prose mentioning decimals stays prose"
        );
        assert!(
            borderless_table(&lines).is_none(),
            "no table is built from prose with stray decimals"
        );
    }

    // ── fix V3b-1: side-by-side prose columns are not a table ────────────────

    #[test]
    fn two_prose_columns_with_aligned_baselines_are_not_a_table() {
        // An academic two-up whose column baselines share the leading grid: every
        // visual line is one ReconLine with a left-column run AND a right-column
        // run, separated by a real (> gutter floor) column gap. The old planner
        // promoted this to a 2-column borderless table, INTERLEAVING the reading
        // order (row 1 = line 1 of both columns, row 2 = line 2 of both …). Every
        // "column" is a stack of full multi-word lines on a regular pitch — page
        // layout, not a table.
        let mut runs: Vec<ReconRun> = Vec::new();
        for i in 0..10 {
            let y = 700.0 - f64::from(i) * 14.0;
            // Last line of each column is a short paragraph ender (realism: the
            // veto tolerates a minority of short lines).
            let (lw, rw) = if i == 9 {
                (120.0, 110.0)
            } else {
                (200.0, 200.0)
            };
            runs.push(ReconRun {
                h: 12.0,
                size: 12.0,
                ..run("Lorem ipsum dolor sit amet consectetur", 72.0, y, lw)
            });
            runs.push(ReconRun {
                h: 12.0,
                size: 12.0,
                ..run("adipiscing elit sed do eiusmod tempor", 310.0, y, rw)
            });
        }
        let lines = group_into_lines(&runs);
        assert_eq!(lines.len(), 10, "aligned baselines: one line per row");
        let plan = plan_tables(&lines, &[], &BTreeSet::new());
        assert!(
            (0..lines.len()).all(|i| plan.take_if_starts_at(i).is_none()),
            "two prose columns must not become an interleaved borderless table"
        );
        assert!(borderless_table(&lines).is_none());
    }

    #[test]
    fn many_long_label_rows_with_short_amounts_stay_a_table() {
        // The prose veto must NOT fire on a real table just because it is long
        // and its label column is wordy: the amount column's short cells fail the
        // full-line test, and one non-prose column saves the table.
        let mut runs: Vec<ReconRun> = Vec::new();
        for i in 0..9 {
            let y = 700.0 - f64::from(i) * 14.0;
            runs.push(ReconRun {
                h: 12.0,
                size: 12.0,
                ..run("Prestation de conseil en organisation", 72.0, y, 190.0)
            });
            runs.push(ReconRun {
                h: 12.0,
                size: 12.0,
                ..run("1.234,00", 460.0, y, 45.0)
            });
        }
        let lines = group_into_lines(&runs);
        let table = borderless_table(&lines).expect("a long two-column table stays a table");
        assert_eq!(table.rows.len(), 9, "all nine rows kept");
        for row in &table.rows {
            assert_eq!(row.cells.len(), 2, "label + amount");
        }
    }

    // ── fix V3b-5: booktabs tables (horizontal rules only) ───────────────────

    #[test]
    fn booktabs_hrules_only_table_is_detected() {
        // A scientific booktabs table: three full-width horizontal rules (top,
        // midrule under the header, bottom) and NO vertical rules. The old
        // planner required ≥ 2 verticals and returned nothing. The rules frame
        // the text; columns come from the runs' x-clusters.
        let mut paths = vec![
            hrule(210.0, 70.0, 470.0),
            hrule(188.0, 70.0, 470.0),
            hrule(100.0, 70.0, 470.0),
        ];
        for (i, p) in paths.iter_mut().enumerate() {
            p.index = i;
        }
        let mut runs = vec![
            run("Method", 80.0, 195.0, 60.0),
            run("Accuracy", 250.0, 195.0, 70.0),
            run("Time", 400.0, 195.0, 40.0),
        ];
        for (i, y) in [170.0, 150.0, 130.0, 110.0].into_iter().enumerate() {
            runs.push(run(
                ["Baseline", "Ours", "Ablated", "Prior"][i],
                80.0,
                y,
                60.0,
            ));
            runs.push(run("0,84", 250.0, y, 32.0));
            runs.push(run("12s", 400.0, y, 26.0));
        }
        let lines = group_into_lines(&runs);
        let plan = plan_tables(&lines, &paths, &BTreeSet::new());
        let tbl = plan
            .take_if_starts_at(0)
            .expect("a booktabs table is planned from horizontal rules alone");
        let mut ids = IdGen::default();
        let BlockKind::Table(t) = build_table(&tbl, &lines, &mut ids, Rect::new)
            .expect("table block")
            .kind
        else {
            panic!("expected table");
        };
        assert_eq!(t.rows.len(), 5, "header + four data rows");
        for row in &t.rows {
            assert_eq!(row.cells.len(), 3, "three x-cluster columns");
        }
        assert_eq!(cell_text(&t.rows[0].cells[0]), "Method");
        assert_eq!(cell_text(&t.rows[1].cells[0]), "Baseline");
        assert_eq!(cell_text(&t.rows[1].cells[1]), "0,84");
        // The frame rules are consumed (not re-emitted as stray shapes) …
        assert!(
            plan.uses_path(0) && plan.uses_path(1) && plan.uses_path(2),
            "the booktabs rules are claimed by the table"
        );
        // … and the booktabs look carries no full grid border.
        assert_eq!(t.border.width, 0.0, "no fabricated full-grid border");
    }

    #[test]
    fn scattered_field_underlines_do_not_make_a_booktabs_table() {
        // Anti-form guard: underline-style fields ("Nom: ____") are horizontal
        // rules too, but they neither share an X extent (each fits its own box)
        // nor span the text around them — no booktabs frame, no table.
        let mut paths = vec![
            hrule(690.0, 120.0, 220.0), // field 1 underline
            hrule(670.0, 130.0, 260.0), // field 2 underline (different span)
            hrule(650.0, 120.0, 220.0), // matches field 1's span…
            hrule(630.0, 120.0, 220.0), // …and field 3's — a same-span pair,
        ];
        for (i, p) in paths.iter_mut().enumerate() {
            p.index = i;
        }
        // …but the label+field text lines are far wider than the rules, so the
        // rule-spans-the-text gate rejects the group.
        let runs = vec![
            run("Nom :", 45.0, 695.0, 40.0),
            run("Prenom :", 45.0, 675.0, 60.0),
            run("Adresse :", 45.0, 655.0, 65.0),
            run("Ville :", 45.0, 635.0, 45.0),
        ];
        let lines = group_into_lines(&runs);
        let plan = plan_tables(&lines, &paths, &BTreeSet::new());
        assert!(
            (0..lines.len()).all(|i| plan.take_if_starts_at(i).is_none()),
            "scattered field underlines must not fabricate a booktabs table"
        );
    }

    // ── fix V3b-6: borderless tables carry their background shadings ─────────

    #[test]
    fn borderless_table_with_shaded_header_carries_shading() {
        // A borderless table whose header row is backed by a filled rectangle:
        // the fill must become the header cells' shading (and flag the row as a
        // header), and the fill path must be consumed by the table instead of
        // being re-emitted as a page shape. Before fix V3b-6 the borderless
        // planner had no access to fills at all.
        let tint = [0.9, 0.9, 0.5];
        let mut fill = fill_rect(60.0, 695.0, 340.0, 17.0, tint);
        fill.index = 7;
        let paths = vec![fill];
        let runs = vec![
            run("Name", 72.0, 700.0, 50.0),
            run("Role", 300.0, 700.0, 50.0),
            run("Alice", 72.0, 684.0, 50.0),
            run("Engineer", 300.0, 684.0, 70.0),
            run("Bob", 72.0, 668.0, 50.0),
            run("Designer", 300.0, 668.0, 70.0),
        ];
        let lines = group_into_lines(&runs);
        let plan = plan_tables(&lines, &paths, &BTreeSet::new());
        let tbl = plan.take_if_starts_at(0).expect("borderless table");
        assert!(
            plan.uses_path(7),
            "the header fill is consumed by the table"
        );
        let mut ids = IdGen::default();
        let BlockKind::Table(t) = build_table(&tbl, &lines, &mut ids, Rect::new)
            .expect("table block")
            .kind
        else {
            panic!("expected table");
        };
        assert!(t.rows[0].is_header, "shaded leading row reads as a header");
        for cell in &t.rows[0].cells {
            assert_eq!(cell.shading, Some(tint), "header cell carries the tint");
        }
        for cell in &t.rows[1].cells {
            assert_eq!(cell.shading, None, "body cells carry no shading");
        }
    }

    // ── fix V3b-7: the last column's edge hugs the content ───────────────────

    #[test]
    fn borderless_outer_edges_hug_the_content() {
        // Right edge: the old `last centre + 4 × col_gap` pushed the grid ~80 pt
        // past the rightmost amount; the edge must now sit half a column gap
        // after the real content. (col_gap here = max(2 × 10, 16) = 20.)
        let runs = vec![
            run("Libelle", 72.0, 700.0, 40.0),
            run("Montant", 490.0, 700.0, 50.0), // right = 540
            run("Consulting", 72.0, 684.0, 80.0),
            run("1.234,00", 480.0, 684.0, 60.0), // right = 540
            run("Travel", 72.0, 668.0, 40.0),
            run("99,50", 505.0, 668.0, 35.0), // right = 540
        ];
        let lines = group_into_lines(&runs);
        let plan = plan_tables(&lines, &[], &BTreeSet::new());
        let tbl = plan.take_if_starts_at(0).expect("borderless table");
        let mut ids = IdGen::default();
        let block = build_table(&tbl, &lines, &mut ids, Rect::new).expect("table block");
        let frame = block.frame.expect("table frame");
        let right = frame.x + frame.w;
        assert!(
            right <= 540.0 + 20.0 + 1e-6,
            "right edge ≤ content + half-gap margin (≤ 560), got {right}"
        );
        assert!(
            right >= 540.0,
            "the content itself stays covered, got {right}"
        );
        // Left edge: content-true too (min run x − half gap), so a left-aligned
        // first column whose centre-of-mass sits right of its runs cannot lose
        // them off-grid.
        assert!(
            frame.x <= 72.0 && frame.x >= 72.0 - 20.0 - 1e-6,
            "left edge within half a gap of the content, got {}",
            frame.x
        );
    }

    // ── #5(b): borderless merged (spanning) cells ────────────────────────────

    #[test]
    fn borderless_cell_spanning_two_columns_gets_col_span_2() {
        // A borderless 3-column table whose header row spans the first two columns:
        // "Contact details" is one wide run reaching across columns 0+1 (both empty
        // beneath the header in that row), with "Notes" alone in column 2. The data
        // rows populate all three columns. The header cell must get col_span 2, the
        // grid must stay aligned (no phantom empty cell where the span sits), and the
        // body rows must keep three 1×1 cells.
        let runs = vec![
            // Header: a wide run over columns 0+1 (x 72..250), then a column-2 run.
            run("Contact details", 72.0, 700.0, 178.0), // right 250, centre ~161 → col 0
            run("Notes", 380.0, 700.0, 50.0),           // col 2
            // Row 1.
            run("Alice", 72.0, 684.0, 50.0),     // col 0
            run("Engineer", 230.0, 684.0, 70.0), // col 1
            run("OK", 380.0, 684.0, 20.0),       // col 2
            // Row 2.
            run("Bob", 72.0, 668.0, 40.0),       // col 0
            run("Designer", 230.0, 668.0, 70.0), // col 1
            run("Hold", 380.0, 668.0, 35.0),     // col 2
        ];
        let lines = group_into_lines(&runs);
        let table = borderless_table(&lines).expect("borderless spanning-header table");
        assert_eq!(table.rows.len(), 3, "header + two data rows");

        // Header row: a col_span-2 cell ("Contact details") then the col-2 cell
        // ("Notes") ⇒ exactly 2 cells, and NO phantom empty cell under the span.
        assert_eq!(
            table.rows[0].cells.len(),
            2,
            "header row merges columns 0+1 → 2 cells, got {}",
            table.rows[0].cells.len()
        );
        assert_eq!(
            table.rows[0].cells[0].col_span, 2,
            "header cell spans two columns"
        );
        assert_eq!(table.rows[0].cells[0].row_span, 1);
        assert_eq!(cell_text(&table.rows[0].cells[0]), "Contact details");
        assert_eq!(
            table.rows[0].cells[1].col_span, 1,
            "Notes column not merged"
        );
        assert_eq!(cell_text(&table.rows[0].cells[1]), "Notes");

        // Body rows: three plain 1×1 cells each (every column populated → no merge).
        for ri in 1..=2 {
            assert_eq!(
                table.rows[ri].cells.len(),
                3,
                "body row {ri} keeps three cells"
            );
            assert!(
                table.rows[ri]
                    .cells
                    .iter()
                    .all(|c| c.col_span == 1 && c.row_span == 1),
                "body row {ri} has no spans"
            );
        }
        assert_eq!(cell_text(&table.rows[1].cells[1]), "Engineer");
    }

    #[test]
    fn borderless_wide_label_beside_a_populated_column_does_not_merge() {
        // The guard for #5(b): a wide label whose right edge overlaps a *populated*
        // neighbour column must NOT swallow it. "Materiel divers tres long" (a long
        // label) sits beside an amount in every row; each row must stay two distinct
        // cells (no col_span), because the amount column is populated.
        let runs = vec![
            run("Libelle", 72.0, 700.0, 40.0),
            run("Montant", 320.0, 700.0, 50.0),
            // A long label whose extent (≈ 72..250) stays clear of the amount column
            // gutter, yet still clearly wider than the others. The amount column is
            // populated, so no merge — each row keeps two distinct cells.
            run("Materiel divers long", 72.0, 684.0, 178.0), // right 250
            run("1250", 320.0, 684.0, 40.0),
            run("Service", 72.0, 668.0, 56.0),
            run("99", 320.0, 668.0, 20.0),
        ];
        let lines = group_into_lines(&runs);
        let table = borderless_table(&lines).expect("a two-column borderless table");
        for (ri, row) in table.rows.iter().enumerate() {
            assert_eq!(
                row.cells.len(),
                2,
                "row {ri} stays two cells (wide label must not merge the amount)"
            );
            assert!(
                row.cells.iter().all(|c| c.col_span == 1),
                "row {ri} has no col_span"
            );
        }
        assert_eq!(cell_text(&table.rows[1].cells[0]), "Materiel divers long");
        assert_eq!(cell_text(&table.rows[1].cells[1]), "1250");
    }

    // ── #5(c): large / sparse tables are no longer dropped ───────────────────

    #[test]
    fn large_sparse_but_aligned_ruled_table_is_kept() {
        // A legitimate 20-column financial sheet: 10 rows × 20 columns = 200 cells,
        // well past the OLD flat caps (14 cols / 160 cells). Each row populates many
        // columns *consistently* (a label + values across the whole width), so it is
        // structurally a table and must NOT be dropped. The previous flat caps killed
        // exactly this case.
        let n_cols = 20usize;
        let n_rows = 10usize;
        // Columns at x = 40, 70, …; rows at y = 100, 120, … (top→bottom built below).
        let xs: Vec<f64> = (0..=n_cols).map(|i| 40.0 + i as f64 * 28.0).collect();
        let ys: Vec<f64> = (0..=n_rows).map(|i| 100.0 + i as f64 * 20.0).collect();
        let mut paths: Vec<VectorPath> = Vec::new();
        for &x in &xs {
            paths.push(vrule(x, ys[0], *ys.last().unwrap()));
        }
        for &y in &ys {
            paths.push(hrule(y, xs[0], *xs.last().unwrap()));
        }
        for (i, p) in paths.iter_mut().enumerate() {
            p.index = i;
        }
        // Fill every cell of every row (a dense-but-wide real sheet): a short token in
        // each of the 20 columns, on each of the 10 rows.
        let mut runs: Vec<ReconRun> = Vec::new();
        for r in 0..n_rows {
            let y = 105.0 + r as f64 * 20.0;
            for &x_edge in xs.iter().take(n_cols) {
                runs.push(run("v", x_edge + 4.0, y, 10.0));
            }
        }
        let lines = group_into_lines(&runs);
        let plan = plan_tables(&lines, &paths, &BTreeSet::new());
        let tbl = plan
            .take_if_starts_at(*plan_first_line(&plan))
            .expect("a wide aligned sheet must stay a table (not dropped by size caps)");
        assert!(
            passes_table_sanity(&tbl, &lines),
            "a 20×200 consistently-aligned table passes the structural gate"
        );
        let mut ids = IdGen::default();
        let BlockKind::Table(t) = build_table(&tbl, &lines, &mut ids, Rect::new)
            .expect("table block")
            .kind
        else {
            panic!("expected table");
        };
        assert_eq!(t.rows.len(), n_rows, "all ten rows materialise");
        assert_eq!(
            t.rows[0].cells.len(),
            n_cols,
            "all twenty columns materialise"
        );
    }

    #[test]
    fn running_prose_block_is_still_not_a_table() {
        // The prose guard for #5(c): a block of full-measure running prose (a long
        // paragraph wrapped over many lines, every line one continuous run on the
        // same left edge) must NOT become a giant one-column "table". Even with the
        // relaxed size caps, single-column rows carry no structural evidence.
        let runs: Vec<ReconRun> = (0..12)
            .map(|i| {
                run(
                    "This is an ordinary sentence of body prose that wraps across the page",
                    72.0,
                    700.0 - i as f64 * 14.0,
                    420.0,
                )
            })
            .collect();
        let lines = group_into_lines(&runs);
        let plan = plan_tables(&lines, &[], &BTreeSet::new());
        assert!(
            (0..lines.len()).all(|i| plan.take_if_starts_at(i).is_none()),
            "running prose stays prose, never a table"
        );
        assert!(
            borderless_table(&lines).is_none(),
            "no borderless table is built from a prose block"
        );
    }

    // ── #5(d): rotated tables ────────────────────────────────────────────────

    /// A run rotated by `deg` degrees: same fields as [`run`] but with an explicit
    /// baseline rotation and an explicit box height (rotated text's PDF box has its
    /// long axis along Y, so the caller sets `w`/`h` to match).
    fn run_rot(text: &str, x: f64, y: f64, w: f64, h: f64, deg: f64) -> ReconRun {
        ReconRun {
            paint_index: None,
            text: text.to_string(),
            x,
            y,
            w,
            h,
            size: 10.0,
            style: TextStyle::default(),
            rotation: deg,
            source_index: None,
            underline: false,
            strike: false,
        }
    }

    #[test]
    fn rotated_90_borderless_table_is_detected_along_the_rotated_axis() {
        // A borderless 2×2 table drawn on a 90°-CCW page. Logically:
        //     Name | Age
        //     Alice| 30
        // For 90°-CCW text the reading axis is +Y (columns advance up the page) and
        // rows stack across +X. So each run's PDF box is tall (long axis along Y),
        // column 1 sits at a larger Y than column 0, and row 1 sits at a larger X
        // than row 0. The planner must detect the table along these rotated axes,
        // emit the cells in logical order, and tag the block `D90`.
        let runs = vec![
            // Row 0 strip (small X): Name @ Y≈100 (col 0), Age @ Y≈200 (col 1).
            run_rot("Name", 100.0, 100.0, 10.0, 40.0, 90.0),
            run_rot("Age", 100.0, 200.0, 10.0, 30.0, 90.0),
            // Row 1 strip (a normal line-pitch further along +X): Alice @ Y≈100,
            // 30 @ Y≈200. The 16 pt strip pitch projects to a 16 pt row gap, like an
            // ordinary line spacing (so the two rows are one table, not two regions).
            run_rot("Alice", 116.0, 100.0, 10.0, 40.0, 90.0),
            run_rot("30", 116.0, 200.0, 10.0, 20.0, 90.0),
        ];
        let lines = group_into_lines(&runs);
        let plan = plan_tables(&lines, &[], &BTreeSet::new());

        // The table must materialise (along the rotated axes) and be oriented D90.
        let mut ids = IdGen::default();
        let mut found: Option<(Table, Rotation)> = None;
        for li in 0..lines.len() {
            if let Some(tbl) = plan.take_if_starts_at(li) {
                if let Some(block) = build_table(&tbl, &lines, &mut ids, Rect::new) {
                    if let BlockKind::Table(t) = block.kind {
                        found = Some((t, block.rotation));
                        break;
                    }
                }
            }
        }
        let (t, rotation) = found.expect("a rotated borderless table is detected");
        assert_eq!(
            rotation,
            Rotation::D90,
            "the table is oriented along +Y (D90)"
        );
        assert_eq!(t.rows.len(), 2, "two logical rows");
        for row in &t.rows {
            assert_eq!(row.cells.len(), 2, "two logical columns per row");
        }
        // Cells in logical reading order: row 0 = Name | Age, row 1 = Alice | 30.
        assert_eq!(cell_text(&t.rows[0].cells[0]), "Name");
        assert_eq!(cell_text(&t.rows[0].cells[1]), "Age");
        assert_eq!(cell_text(&t.rows[1].cells[0]), "Alice");
        assert_eq!(cell_text(&t.rows[1].cells[1]), "30");
    }

    #[test]
    fn logical_frame_point_round_trips_for_every_cardinal() {
        // The projector is an exact inverse for each cardinal rotation, so a grid
        // un-projected back to PDF space lands where it started.
        for rot in [Rotation::D0, Rotation::D90, Rotation::D180, Rotation::D270] {
            let f = LogicalFrame::new(rot);
            for &(x, y) in &[(12.0, 34.0), (-5.0, 7.0), (0.0, 0.0), (100.0, -50.0)] {
                let (lx, ly) = f.point(x, y);
                let (rx, ry) = f.inv_point(lx, ly);
                assert!(
                    (rx - x).abs() < 1e-9 && (ry - y).abs() < 1e-9,
                    "{rot:?}: ({x},{y}) → ({lx},{ly}) → ({rx},{ry}) not a round-trip"
                );
            }
        }
        // A free-form angle degrades to the upright identity (never mis-projects).
        let f = LogicalFrame::new(Rotation::Deg(33.0));
        assert!(matches!(f.rotation, Rotation::D0));
    }

    /// The first line index any table in the plan starts at (test helper for grids
    /// whose start line is not line 0).
    fn plan_first_line(plan: &TablePlan) -> &usize {
        plan.tables
            .iter()
            .map(|t| &t.start_line)
            .min()
            .expect("at least one planned table")
    }
}
