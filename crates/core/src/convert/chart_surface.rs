//! Native surface-chart renderer — OOXML `c:surfaceChart` (wireframe),
//! `c:surface3DChart` (filled) and the BIFF `Surf` record.
//!
//! The mesh is `categories × series × values`: category index along X, series
//! index along the depth axis (series 0 in front, the Excel convention), value
//! Z along the value axis — **signed, never pinned to zero** (surface values
//! are read against each other). Each fully-defined cell becomes one quad,
//! painter-sorted far → near by mean projected depth (deterministic: stable
//! sort over the enumeration order).
//!
//! # Honest limits (never faked)
//!
//! - **Colours**: Office paints Z bands from the theme (`c:bandFmt`,
//!   unresolved here) — a **fixed documented ramp** derived from the series
//!   palette's first colour is used instead (dark → light blue); `bandFmt` is
//!   parsed-tolerated but ignored.
//! - **Missing cells** (ragged rows): the quad is omitted — never a zero
//!   invented for an absent point.
//! - **Performance cap**: dense meshes are uniformly downsampled (same stride
//!   on both axes, the far edge always included) so at most about
//!   [`MAX_SURFACE_QUADS`] quads are emitted.
//! - No Phong shading, no lighting, no textures; the Z scale legend uses the
//!   fixed ramp, not the theme.

use super::chart::{
    fmt_num, label_block, plot_rect, rect_shape, shape_block, Chart, CHART_H, CHART_W, GRID_RGB,
};
use super::chart_3d::{draw_walls_and_axes, Projection};
use crate::content::vector::PathSeg;
use crate::model::{Align, Block};

/// Maximum number of mesh quads emitted for one surface (performance cap —
/// denser meshes are uniformly downsampled, see [`grid_stride`]).
pub(crate) const MAX_SURFACE_QUADS: usize = 2500;

/// Whether the chart carries a real mesh: at least two depth rows (series)
/// and two columns (points each) — an empty or single-point matrix keeps the
/// named fallback (see `chart.rs`'s dispatch).
pub(crate) fn is_renderable(chart: &Chart) -> bool {
    chart.series.len() >= 2 && chart.cat_count() >= 2
}

/// The signed `[min, max]` of every mesh value — NO forced zero baseline. A
/// flat mesh gets a unit span (no division by zero, no NaN).
fn z_range(chart: &Chart) -> (f64, f64) {
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for s in &chart.series {
        for &v in &s.values {
            lo = lo.min(v);
            hi = hi.max(v);
        }
    }
    if !lo.is_finite() || !hi.is_finite() {
        return (0.0, 1.0);
    }
    if (hi - lo).abs() < f64::EPSILON {
        hi = lo + 1.0;
    }
    (lo, hi)
}

/// The fixed Z-band colour ramp (documented — Office's theme-driven
/// `c:bandFmt` colours are NOT reproduced): dark blue → light blue, derived
/// from the series palette's first colour ([0.271, 0.471, 0.741] × 0.6 →
/// lightened by 0.8). `t` is clamped to [0, 1].
fn band_color(t: f64) -> [f64; 3] {
    const LO: [f64; 3] = [0.271 * 0.6, 0.471 * 0.6, 0.741 * 0.6];
    const HI: [f64; 3] = [
        0.271 + (1.0 - 0.271) * 0.8,
        0.471 + (1.0 - 0.471) * 0.8,
        0.741 + (1.0 - 0.741) * 0.8,
    ];
    let t = t.clamp(0.0, 1.0);
    [
        LO[0] + (HI[0] - LO[0]) * t,
        LO[1] + (HI[1] - LO[1]) * t,
        LO[2] + (HI[2] - LO[2]) * t,
    ]
}

/// The stride for a mesh of `n_x` × `n_y` grid points so the emitted quads
/// stay within [`MAX_SURFACE_QUADS`] (same stride on both axes).
fn grid_stride(n_x: usize, n_y: usize) -> usize {
    let cells = n_x.saturating_sub(1) * n_y.saturating_sub(1);
    if cells <= MAX_SURFACE_QUADS {
        return 1;
    }
    ((cells as f64 / MAX_SURFACE_QUADS as f64).sqrt().ceil() as usize).max(1)
}

/// Uniform grid indices `0..n−1` at `stride`, the far edge always included.
fn sampled_indices(n: usize, stride: usize) -> Vec<usize> {
    let mut v: Vec<usize> = (0..n).step_by(stride.max(1)).collect();
    if v.last().copied() != Some(n - 1) {
        v.push(n - 1);
    }
    v
}

/// The fixed-ramp Z scale legend: five swatches dark → light, with the range
/// ends labelled. It documents the ramp actually used (not the theme).
fn draw_band_legend(lo: f64, hi: f64, out: &mut Vec<Block>) {
    const SWATCH: f64 = 8.0;
    const GAP: f64 = 10.0;
    let n = 5;
    let labels_w = 44.0;
    let total_w = labels_w + n as f64 * SWATCH + (n as f64 - 1.0) * GAP + labels_w;
    let mut x = (CHART_W - total_w) / 2.0;
    let y_up = 11.0; // the legend strip midline (shared chart convention)
    out.push(label_block(
        &fmt_num(lo),
        x,
        CHART_H - y_up - 5.0,
        labels_w - 4.0,
        8.0,
        Align::Right,
    ));
    x += labels_w;
    for k in 0..n {
        let t = k as f64 / (n as f64 - 1.0);
        out.push(rect_shape(
            x,
            y_up - SWATCH / 2.0,
            SWATCH,
            SWATCH,
            Some(band_color(t)),
            None,
            0.0,
        ));
        x += SWATCH + GAP;
    }
    out.push(label_block(
        &fmt_num(hi),
        x - GAP + 4.0,
        CHART_H - y_up - 5.0,
        labels_w - 4.0,
        8.0,
        Align::Left,
    ));
}

/// Render the surface: walls/axes (shared with the 3D charts), the mesh
/// quads (filled by band, or wireframe strokes), series names along the depth
/// edge, and the fixed-ramp Z legend.
pub(crate) fn render_surface(chart: &Chart, out: &mut Vec<Block>) {
    let n_y = chart.series.len();
    let n_x = chart.cat_count();
    if n_y < 2 || n_x < 2 {
        return; // the dispatch guard (`is_renderable`) already fell back
    }
    let (lo, hi) = z_range(chart);
    let view = chart.view3d.unwrap_or_default();
    let (x0, y0, w, h) = plot_rect();
    let proj = Projection::new(&view, (x0, y0, w, h));
    draw_walls_and_axes(chart, &proj, lo, hi, out);

    let span = (hi - lo).max(f64::MIN_POSITIVE);
    let mapv = |v: f64| (v - lo) / span * proj.hh;
    let xl = |i: usize| proj.w * i as f64 / (n_x - 1) as f64;
    // Series 0 at the FRONT of the depth axis (the Excel convention), the
    // last series at the back wall.
    let zl = |j: usize| proj.zd * (n_y - 1 - j) as f64 / (n_y - 1) as f64;
    let stride = grid_stride(n_x, n_y);
    let xs = sampled_indices(n_x, stride);
    let ys = sampled_indices(n_y, stride);
    let z_at = |j: usize, i: usize| chart.series[j].values.get(i).copied();

    let mut quads: Vec<(f64, Block)> = Vec::new();
    for wj in ys.windows(2) {
        let (ja, jb) = (wj[0], wj[1]);
        for wi in xs.windows(2) {
            let (ia, ib) = (wi[0], wi[1]);
            // Cells touching a missing point are omitted — never zero-filled.
            let (Some(z00), Some(z10), Some(z11), Some(z01)) =
                (z_at(ja, ia), z_at(ja, ib), z_at(jb, ib), z_at(jb, ia))
            else {
                continue;
            };
            let corners = [(ia, z00, ja), (ib, z10, ja), (ib, z11, jb), (ia, z01, jb)];
            let mut segs = Vec::with_capacity(5);
            let mut key = 0.0;
            for (k, &(i, v, j)) in corners.iter().enumerate() {
                let (px, py) = proj.project(xl(i), mapv(v), zl(j));
                key += proj.raw_depth(xl(i), mapv(v), zl(j));
                if k == 0 {
                    segs.push(PathSeg::Move(px, py));
                } else {
                    segs.push(PathSeg::Line(px, py));
                }
            }
            segs.push(PathSeg::Close);
            key /= 4.0;
            let t = ((z00 + z10 + z11 + z01) / 4.0 - lo) / span;
            let block = if chart.surface_filled {
                shape_block(segs, Some(band_color(t)), Some(GRID_RGB), 0.5)
            } else {
                shape_block(segs, None, Some(band_color(t)), 0.75)
            };
            quads.push((key, block));
        }
    }
    // Painter's sort, far → near; the stable sort keeps ties deterministic.
    quads.sort_by(|a, b| a.0.total_cmp(&b.0));
    out.extend(quads.into_iter().map(|(_, b)| b));

    // Series (depth-row) names along the right depth edge of the floor.
    for (j, s) in chart.series.iter().enumerate() {
        if s.name.is_empty() {
            continue;
        }
        let (px, py) = proj.project(proj.w, 0.0, zl(j));
        out.push(label_block(
            &s.name,
            px + 3.0,
            CHART_H - py - 4.0,
            60.0,
            7.0,
            Align::Left,
        ));
    }
    draw_band_legend(lo, hi, out);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::chart::{parse_chart, ChartKind, Series};
    use crate::model::{BlockKind, Inline, Shape, Table};

    // ── local mini-helpers ──────────────────────────────────────────────────

    fn shapes(blocks: &[Block]) -> Vec<&Shape> {
        blocks
            .iter()
            .filter_map(|b| match &b.kind {
                BlockKind::Shape(s) => Some(s),
                _ => None,
            })
            .collect()
    }

    fn first_table(blocks: &[Block]) -> Option<&Table> {
        blocks.iter().find_map(|b| match &b.kind {
            BlockKind::Table(t) => Some(t),
            _ => None,
        })
    }

    fn cell_str(cell: &crate::model::Cell) -> String {
        let mut s = String::new();
        for b in &cell.blocks {
            if let BlockKind::Paragraph(p) = &b.kind {
                for run in &p.runs {
                    if let Inline::Run(r) = run {
                        s.push_str(&r.text);
                    }
                }
            }
        }
        s
    }

    fn table_cell_texts(blocks: &[Block]) -> Vec<String> {
        first_table(blocks)
            .map(|t| {
                t.rows
                    .iter()
                    .flat_map(|r| r.cells.iter().map(cell_str))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn label_texts(blocks: &[Block]) -> Vec<String> {
        let mut out = Vec::new();
        for b in blocks {
            if let BlockKind::Paragraph(p) = &b.kind {
                let mut s = String::new();
                for run in &p.runs {
                    if let Inline::Run(r) = run {
                        s.push_str(&r.text);
                    }
                }
                if !s.is_empty() {
                    out.push(s);
                }
            }
        }
        out
    }

    fn shape_extent(s: &Shape) -> (f64, f64) {
        let (mut xmin, mut ymin) = (f64::INFINITY, f64::INFINITY);
        let (mut xmax, mut ymax) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
        for seg in &s.segments {
            let (x, y) = match seg {
                PathSeg::Move(x, y) | PathSeg::Line(x, y) => (*x, *y),
                PathSeg::Cubic(.., x, y) => (*x, *y),
                PathSeg::Close => continue,
            };
            xmin = xmin.min(x);
            xmax = xmax.max(x);
            ymin = ymin.min(y);
            ymax = ymax.max(y);
        }
        (xmax - xmin, ymax - ymin)
    }

    /// Data-sized filled mesh quads: large enough to not be a swatch, and not
    /// a flat grey wall (the ramp colours are blue, walls are grey).
    fn filled_quads(blocks: &[Block]) -> Vec<&Shape> {
        shapes(blocks)
            .into_iter()
            .filter(|s| {
                s.fill.is_some_and(|f| (f[2] - f[0]).abs() > 0.05) && {
                    let (w, h) = shape_extent(s);
                    w > 12.0 && h > 12.0
                }
            })
            .collect()
    }

    /// Unfilled stroked shapes (wireframe mesh lines).
    fn stroked_open(blocks: &[Block]) -> Vec<&Shape> {
        shapes(blocks)
            .into_iter()
            .filter(|s| s.fill.is_none() && s.stroke.is_some())
            .collect()
    }

    /// A surface chart from plain rows (the from-cells shape of a Chart).
    fn mesh_chart(rows: &[&[f64]], filled: bool) -> Chart {
        let mut chart = Chart::default();
        chart.kind = ChartKind::Surface;
        chart.surface_filled = filled;
        for (j, row) in rows.iter().enumerate() {
            let mut s = Series::default();
            s.name = format!("R{j}");
            s.categories = (1..=row.len()).map(|i| i.to_string()).collect();
            s.values = row.to_vec();
            chart.series.push(s);
        }
        chart
    }

    /// An OOXML surface chartSpace: series R1/R2 over cats A/B/C with values
    /// 10/30/20 and 40/0/15, inside `tag` (surfaceChart/surface3DChart), with
    /// plot-level `extras` and a chart-level `view3d` fragment.
    fn surface_xml(tag: &str, extras: &str, view3d: &str) -> String {
        let ser = |name: &str, v0: f64, v1: f64, v2: f64| {
            format!(
                r#"<c:ser>
        <c:tx><c:strRef><c:strCache><c:pt idx="0"><c:v>{name}</c:v></c:pt></c:strCache></c:strRef></c:tx>
        <c:cat><c:strRef><c:strCache>
          <c:pt idx="0"><c:v>A</c:v></c:pt><c:pt idx="1"><c:v>B</c:v></c:pt><c:pt idx="2"><c:v>C</c:v></c:pt>
        </c:strCache></c:strRef></c:cat>
        <c:val><c:numRef><c:numCache>
          <c:pt idx="0"><c:v>{v0}</c:v></c:pt><c:pt idx="1"><c:v>{v1}</c:v></c:pt><c:pt idx="2"><c:v>{v2}</c:v></c:pt>
        </c:numCache></c:numRef></c:val>
      </c:ser>"#
            )
        };
        format!(
            r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea>
    <c:{tag}>
      {s0}
      {s1}
      {extras}
    </c:{tag}>
  </c:plotArea>{view3d}</c:chart>
</c:chartSpace>"#,
            s0 = ser("R1", 10.0, 30.0, 20.0),
            s1 = ser("R2", 40.0, 0.0, 15.0),
        )
    }

    fn first_quad_points(blocks: &[Block]) -> Vec<(f64, f64)> {
        let q = filled_quads(blocks)
            .into_iter()
            .chain(stroked_open(blocks))
            .next()
            .expect("a mesh quad");
        q.segments
            .iter()
            .filter_map(|seg| match seg {
                PathSeg::Move(x, y) | PathSeg::Line(x, y) => Some((*x, *y)),
                _ => None,
            })
            .collect()
    }

    // ── pure tests ──────────────────────────────────────────────────────────

    #[test]
    fn band_color_endpoints_and_monotone_luminance() {
        // Fixed ramp endpoints (documented constants): palette[0] × 0.6 →
        // palette[0] lightened by 0.8.
        let lo = band_color(0.0);
        let hi = band_color(1.0);
        for (got, want) in lo.into_iter().zip([0.271 * 0.6, 0.471 * 0.6, 0.741 * 0.6]) {
            assert!((got - want).abs() < 1e-9, "dark end: {lo:?}");
        }
        for (got, want) in hi.into_iter().zip([
            0.271 + 0.729 * 0.8,
            0.471 + 0.529 * 0.8,
            0.741 + 0.259 * 0.8,
        ]) {
            assert!((got - want).abs() < 1e-9, "light end: {hi:?}");
        }
        // Strictly monotone luminance along the ramp.
        let lum = |t: f64| band_color(t).iter().sum::<f64>();
        for pair in [(0.0, 0.25), (0.25, 0.5), (0.5, 0.75), (0.75, 1.0)] {
            assert!(lum(pair.0) < lum(pair.1), "monotone: {pair:?}");
        }
        // Out-of-range inputs clamp, never panic.
        assert_eq!(band_color(-1.0), band_color(0.0));
        assert_eq!(band_color(2.0), band_color(1.0));
    }

    #[test]
    fn z_range_signed_no_zero_baseline() {
        let chart = mesh_chart(&[&[-5.0, 3.0], &[15.0, 0.0]], true);
        assert_eq!(z_range(&chart), (-5.0, 15.0), "signed range, no forced 0");
        let flat = mesh_chart(&[&[7.0, 7.0], &[7.0, 7.0]], true);
        let (lo, hi) = z_range(&flat);
        assert!(
            (hi - lo).abs() > 0.0,
            "flat mesh: unit span guard ({lo}, {hi})"
        );
    }

    #[test]
    fn grid_stride_caps_dense_meshes() {
        assert_eq!(grid_stride(50, 50), 1, "49² cells fit the cap");
        assert_eq!(grid_stride(60, 60), 2, "59² cells need stride 2");
        assert_eq!(grid_stride(200, 200), 4, "huge mesh stays bounded");
    }

    #[test]
    fn painter_far_to_near_deterministic() {
        // A high ridge on the FRONT row (series 0): its quads must be emitted
        // LAST (nearest), and the whole order must be deterministic.
        let chart = mesh_chart(
            &[&[100.0, 100.0, 100.0], &[0.0, 0.0, 0.0], &[0.0, 0.0, 0.0]],
            true,
        );
        let render = || {
            let mut out = Vec::new();
            render_surface(&chart, &mut out);
            out
        };
        let a = render();
        let b = render();
        let quads_a = filled_quads(&a);
        let quads_b = filled_quads(&b);
        assert_eq!(quads_a.len(), 4, "3×3 mesh ⇒ 2×2 quads");
        assert_eq!(quads_a.len(), quads_b.len(), "deterministic count");
        for (qa, qb) in quads_a.iter().zip(quads_b.iter()) {
            assert_eq!(qa.segments.len(), qb.segments.len());
            for (sa, sb) in qa.segments.iter().zip(qb.segments.iter()) {
                let same = match (sa, sb) {
                    (PathSeg::Move(x1, y1), PathSeg::Move(x2, y2))
                    | (PathSeg::Line(x1, y1), PathSeg::Line(x2, y2)) => {
                        (x1 - x2).abs() < 1e-12 && (y1 - y2).abs() < 1e-12
                    }
                    (PathSeg::Close, PathSeg::Close) => true,
                    _ => false,
                };
                assert!(same, "deterministic order: {sa:?} vs {sb:?}");
            }
        }
        // The high front ridge is painted last: the mean screen-Y of the LAST
        // quad exceeds the FIRST one's (Y-up ⇒ higher = larger y).
        let mean_y = |s: &Shape| {
            s.segments
                .iter()
                .filter_map(|seg| match seg {
                    PathSeg::Move(_, y) | PathSeg::Line(_, y) => Some(*y),
                    _ => None,
                })
                .sum::<f64>()
                / 4.0
        };
        let last = quads_a.last().unwrap();
        let first = quads_a.first().unwrap();
        assert!(
            mean_y(last) > mean_y(first),
            "high front ridge painted last: {} vs {}",
            mean_y(last),
            mean_y(first)
        );
    }

    #[test]
    fn wireframe_emits_no_filled_quads() {
        let chart = mesh_chart(&[&[1.0, 2.0, 3.0], &[4.0, 5.0, 6.0]], false);
        let mut out = Vec::new();
        render_surface(&chart, &mut out);
        assert!(
            filled_quads(&out).is_empty(),
            "wireframe: no filled mesh quads: {}",
            filled_quads(&out).len()
        );
        // Two cells ⇒ two stroked mesh quads.
        let wires: Vec<_> = stroked_open(&out)
            .into_iter()
            .filter(|s| s.segments.len() == 5)
            .collect();
        assert_eq!(wires.len(), 2, "wireframe quad strokes");
    }

    #[test]
    fn ragged_rows_omit_incomplete_quads() {
        // Row R2 is short: only the first column pair forms a complete cell.
        let chart = mesh_chart(&[&[1.0, 2.0, 3.0], &[4.0, 5.0]], true);
        let mut out = Vec::new();
        render_surface(&chart, &mut out);
        assert_eq!(
            filled_quads(&out).len(),
            1,
            "cells touching a missing point are omitted, never zero-filled"
        );
    }

    #[test]
    fn constant_z_renders_without_nan() {
        let chart = mesh_chart(&[&[7.0, 7.0, 7.0], &[7.0, 7.0, 7.0]], true);
        let mut out = Vec::new();
        render_surface(&chart, &mut out);
        assert_eq!(filled_quads(&out).len(), 2);
        for s in filled_quads(&out) {
            for seg in &s.segments {
                match seg {
                    PathSeg::Move(x, y) | PathSeg::Line(x, y) => {
                        assert!(x.is_finite() && y.is_finite(), "no NaN: ({x}, {y})");
                    }
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn dense_mesh_is_downsampled_under_the_cap() {
        let rows: Vec<Vec<f64>> = (0..60)
            .map(|j| (0..60).map(|i| ((i * j) % 7) as f64).collect())
            .collect();
        let refs: Vec<&[f64]> = rows.iter().map(Vec::as_slice).collect();
        let chart = mesh_chart(&refs, true);
        let mut out = Vec::new();
        render_surface(&chart, &mut out);
        let n = filled_quads(&out).len();
        assert!(n > 0 && n <= MAX_SURFACE_QUADS + 100, "capped: {n}");
    }

    // ── integration: OOXML XML → blocks ─────────────────────────────────────

    #[test]
    fn surface3dchart_renders_filled_quads() {
        let blocks = parse_chart(&surface_xml("surface3DChart", "", ""));
        let texts = label_texts(&blocks);
        assert!(
            !texts.iter().any(|t| t.contains("not rendered")),
            "rendered natively: {texts:?}"
        );
        // 2 series × 3 categories ⇒ (2−1)·(3−1) = 2 filled mesh quads.
        assert_eq!(filled_quads(&blocks).len(), 2, "two mesh cells");
        // The fixed-ramp Z scale legend carries the range ends (0 and 40).
        assert!(texts.iter().any(|t| t == "0"), "ramp min label: {texts:?}");
        assert!(texts.iter().any(|t| t == "40"), "ramp max label: {texts:?}");
        // Series names along the depth axis; the table keeps the values.
        assert!(texts.iter().any(|t| t == "R1"), "depth axis row name");
        assert!(texts.iter().any(|t| t == "R2"), "depth axis row name");
        let cells = table_cell_texts(&blocks);
        assert!(cells.iter().any(|c| c == "40"), "data preserved: {cells:?}");
    }

    #[test]
    fn surfacechart_is_wireframe_by_default() {
        let blocks = parse_chart(&surface_xml("surfaceChart", "", ""));
        assert!(
            filled_quads(&blocks).is_empty(),
            "surfaceChart = wireframe: no filled quads"
        );
        let wires: Vec<_> = stroked_open(&blocks)
            .into_iter()
            .filter(|s| s.segments.len() == 5)
            .collect();
        assert_eq!(wires.len(), 2, "two wireframe cells");
    }

    #[test]
    fn wireframe_val0_forces_filled() {
        let blocks = parse_chart(&surface_xml(
            "surfaceChart",
            r#"<c:wireframe val="0"/>"#,
            "",
        ));
        assert_eq!(
            filled_quads(&blocks).len(),
            2,
            "wireframe=0 overrides the surfaceChart default"
        );
    }

    #[test]
    fn surface_view3d_rot_y_changes_projection() {
        let default = parse_chart(&surface_xml("surface3DChart", "", ""));
        let rotated = parse_chart(&surface_xml(
            "surface3DChart",
            "",
            r#"<c:view3D><c:rotY val="90"/></c:view3D>"#,
        ));
        assert_ne!(
            first_quad_points(&default),
            first_quad_points(&rotated),
            "the declared view3D drives the projection"
        );
    }

    #[test]
    fn surface_single_row_keeps_fallback() {
        // One series only ⇒ a 1×n matrix: no invented geometry, the honest
        // named fallback carries the data.
        let xml = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea>
    <c:surface3DChart>
      <c:ser>
        <c:cat><c:strRef><c:strCache>
          <c:pt idx="0"><c:v>A</c:v></c:pt><c:pt idx="1"><c:v>B</c:v></c:pt>
        </c:strCache></c:strRef></c:cat>
        <c:val><c:numRef><c:numCache>
          <c:pt idx="0"><c:v>50</c:v></c:pt><c:pt idx="1"><c:v>95</c:v></c:pt>
        </c:numCache></c:numRef></c:val>
      </c:ser>
    </c:surface3DChart>
  </c:plotArea></c:chart>
</c:chartSpace>"#;
        let blocks = parse_chart(xml);
        assert!(
            filled_quads(&blocks).is_empty(),
            "no invented geometry for a 1-row matrix"
        );
        let texts = label_texts(&blocks);
        assert!(
            texts.iter().any(|t| t.contains("Surface")),
            "explicit signal: {texts:?}"
        );
        let cells = table_cell_texts(&blocks);
        assert!(cells.iter().any(|c| c == "95"), "data preserved: {cells:?}");
    }

    #[test]
    fn is_renderable_requires_a_real_matrix() {
        assert!(!is_renderable(&mesh_chart(&[&[1.0, 2.0]], true)), "one row");
        assert!(
            !is_renderable(&mesh_chart(&[&[1.0], &[2.0]], true)),
            "one point per row"
        );
        assert!(is_renderable(&mesh_chart(
            &[&[1.0, 2.0], &[3.0, 4.0]],
            true
        )));
    }
}
