//! Native renderer for `c:ofPieChart` — pie-of-pie and bar-of-pie charts.
//!
//! An of-pie chart splits the points of a **single** series between a primary
//! pie (left) and a secondary plot (right): a smaller pie (`c:ofPieType
//! val="pie"`, the default) or a single stacked column (`val="bar"`). The
//! split rule comes from `c:splitType` + `c:splitPos` / `c:custSplit`, the
//! relative size of the secondary plot from `c:secondPieSize`, and optional
//! `c:serLines` draw connectors between the primary pie's aggregated
//! « Other » wedge and the secondary plot.
//!
//! Anything outside the single-series form (an of-pie with several series, or
//! mixed with another plot group) stays an explicit fallback — decided in
//! `chart.rs`, never rendered here.

use super::chart::{
    data_label, draw_legend_items, line_shape, plot_rect, push_data_label, rect_shape,
    series_color, shape_block, wedge_segments, Chart, AXIS_RGB, CHART_H, DATA_LABEL_SIZE,
};
use crate::model::{Align, Block, Rect};

/// Which secondary plot an `ofPieChart` draws (`c:ofPieType@val`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum OfPieKind {
    /// `pie` (the schema default): the split points form a second pie.
    #[default]
    Pie,
    /// `bar`: the split points stack into a single column.
    Bar,
}

/// How points are split between the primary and secondary plots
/// (`c:splitType@val`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SplitType {
    /// `auto` (the schema default): like [`SplitType::Pos`] with the default
    /// position (the last 3 points).
    #[default]
    Auto,
    /// `cust`: per-point indices from `c:custSplit/c:secondPiePt@idx`.
    Cust,
    /// `percent`: points below `c:splitPos` percent of the positive total.
    Percent,
    /// `pos`: the last `c:splitPos` points.
    Pos,
    /// `val`: points below the `c:splitPos` value.
    Val,
}

/// The resolved of-pie settings, with Office defaults already applied.
#[derive(Debug, Clone)]
pub(crate) struct OfPieConfig {
    /// Secondary plot kind (`c:ofPieType`, default `pie`).
    pub(crate) kind: OfPieKind,
    /// Split rule (`c:splitType`, default `auto`).
    pub(crate) split: SplitType,
    /// Split position/threshold (`c:splitPos`, default `3.0` — the last 3
    /// points, Excel's convention).
    pub(crate) split_pos: f64,
    /// Secondary plot size as a percentage of the primary (`c:secondPieSize`,
    /// default `75.0`, clamped to `[5, 100]`).
    pub(crate) second_pie_size: f64,
    /// Explicit secondary point indices (`c:custSplit`).
    pub(crate) cust_split: Vec<usize>,
    /// Whether `c:serLines` connectors are drawn.
    pub(crate) ser_lines: bool,
}

impl Default for OfPieConfig {
    fn default() -> Self {
        Self {
            kind: OfPieKind::Pie,
            split: SplitType::Auto,
            split_pos: 3.0,
            second_pie_size: 75.0,
            cust_split: Vec::new(),
            ser_lines: false,
        }
    }
}

impl OfPieConfig {
    /// Build the config from a parsed chart, applying the Office defaults and
    /// the `[5, 100]` clamp on `c:secondPieSize`.
    pub(crate) fn from_chart(chart: &Chart) -> Self {
        Self {
            kind: chart.of_pie_type.unwrap_or_default(),
            split: chart.split_type.unwrap_or_default(),
            split_pos: chart.split_pos.unwrap_or(3.0),
            second_pie_size: clamp_second_pie_size(chart.second_pie_size.unwrap_or(75.0)),
            cust_split: chart.cust_split.clone(),
            ser_lines: chart.has_ser_lines,
        }
    }
}

/// Clamp a `c:secondPieSize` percentage to the supported `[5, 100]` range.
fn clamp_second_pie_size(v: f64) -> f64 {
    v.clamp(5.0, 100.0)
}

/// Which points go to the secondary plot (`true` per index). Pure: no XML, no
/// geometry — the rules are exactly `c:splitType`'s.
///
/// - `Auto` / `Pos`: the last `split_pos` points (clamped to `n − 1`, so the
///   primary pie always keeps at least one point);
/// - `Val`: points strictly below `split_pos`;
/// - `Percent`: points strictly below `split_pos / 100 × total` (the total of
///   positive values);
/// - `Cust`: the indices of `cust_split` (out-of-range indices ignored).
pub(crate) fn resolve_split(values: &[f64], cfg: &OfPieConfig) -> Vec<bool> {
    let n = values.len();
    let mut out = vec![false; n];
    match cfg.split {
        SplitType::Auto | SplitType::Pos => {
            if n == 0 {
                return out;
            }
            // The last `split_pos` points; clamped to `n − 1` so the primary
            // pie always keeps at least one point.
            let k = (cfg.split_pos.round().max(0.0) as usize).min(n - 1);
            for item in out.iter_mut().skip(n - k) {
                *item = true;
            }
        }
        SplitType::Val => {
            for (i, &v) in values.iter().enumerate() {
                out[i] = v < cfg.split_pos;
            }
        }
        SplitType::Percent => {
            let total: f64 = values.iter().map(|v| v.max(0.0)).sum();
            let threshold = cfg.split_pos / 100.0 * total;
            for (i, &v) in values.iter().enumerate() {
                out[i] = v < threshold;
            }
        }
        SplitType::Cust => {
            for &i in &cfg.cust_split {
                if i < n {
                    out[i] = true;
                }
            }
        }
    }
    out
}

/// Render an of-pie chart: primary pie + aggregated « Other » wedge, secondary
/// pie or stacked column, optional `serLines` connectors, data labels, legend.
///
/// Layout (canvas Y-up): primary pie centred at `(x0 + 0.25w, cy)`, secondary
/// plot at `(x0 + 0.75w, cy)`; `R1 = min(0.5w, h)/2 × 0.9`, `R2 = R1 ×
/// secondPieSize/100`. No axes (same convention as [`super::chart`] pies).
pub(crate) fn render_of_pie(chart: &Chart, out: &mut Vec<Block>) {
    let series = match chart.series.first() {
        Some(s) if !s.values.is_empty() => s,
        _ => return,
    };
    let values = &series.values;
    let n = values.len();
    let total: f64 = values.iter().map(|v| v.max(0.0)).sum();
    if total <= 0.0 {
        return;
    }
    let cfg = OfPieConfig::from_chart(chart);
    let split = resolve_split(values, &cfg);
    let kept: Vec<usize> = (0..n).filter(|&i| !split[i]).collect();
    let moved: Vec<usize> = (0..n).filter(|&i| split[i]).collect();
    let other_total: f64 = moved.iter().map(|&i| values[i].max(0.0)).sum();

    let (x0, y0, w, h) = plot_rect();
    let cx1 = x0 + 0.25 * w;
    let cx2 = x0 + 0.75 * w;
    let cy = y0 + h / 2.0;
    let r1 = (0.5 * w).min(h) / 2.0 * 0.9;
    let r2 = r1 * cfg.second_pie_size / 100.0;

    // Slice names (data labels + legend): the categories, or 1..n fallbacks.
    let cats: Vec<String> = if !series.categories.is_empty() {
        series.categories.clone()
    } else {
        (1..=n).map(|i| i.to_string()).collect()
    };

    // Wedges sweep clockwise from the top (12 o'clock), as Office draws them.
    let mut placed: Vec<Rect> = Vec::new();
    let mut a0 = std::f64::consts::FRAC_PI_2;
    let pie_label = |out: &mut Vec<Block>,
                         placed: &mut Vec<Rect>,
                         i: usize,
                         cx: f64,
                         r: f64,
                         a0: f64,
                         a1: f64| {
        if let Some(text) = data_label(chart, 0, i, values[i], &cats) {
            let am = (a0 + a1) / 2.0;
            let lr = r * 0.7;
            let lx = cx + lr * am.cos();
            let ly = cy + lr * am.sin();
            push_data_label(
                out,
                placed,
                &text,
                lx - 30.0,
                CHART_H - ly - DATA_LABEL_SIZE * 0.7,
                60.0,
                Align::Center,
            );
        }
    };

    // Primary pie: the kept points, each in its original colour.
    for &i in &kept {
        let frac = values[i].max(0.0) / total;
        if frac <= 0.0 {
            continue;
        }
        let a1 = a0 - frac * std::f64::consts::TAU;
        out.push(shape_block(
            wedge_segments(cx1, cy, r1, 0.0, a0, a1),
            Some(series_color(i)),
            Some([1.0, 1.0, 1.0]),
            0.75,
        ));
        pie_label(out, &mut placed, i, cx1, r1, a0, a1);
        a0 = a1;
    }

    // The aggregated « Other » wedge: the sum of the split points, drawn last,
    // in the first free palette slot. No data label (it is not a data point).
    let other_a0 = a0;
    let mut other_a1 = a0;
    if other_total > 0.0 {
        other_a1 = a0 - other_total / total * std::f64::consts::TAU;
        out.push(shape_block(
            wedge_segments(cx1, cy, r1, 0.0, other_a0, other_a1),
            Some(series_color(kept.len())),
            Some([1.0, 1.0, 1.0]),
            0.75,
        ));
    }

    // Secondary plot — only when the split actually moved points.
    if !moved.is_empty() && other_total > 0.0 {
        // The bar variant's column: a third of the right zone's half-width.
        let bw = 0.35 * (w / 4.0);
        match cfg.kind {
            OfPieKind::Pie => {
                let mut a = std::f64::consts::FRAC_PI_2;
                for &i in &moved {
                    let frac = values[i].max(0.0) / other_total;
                    if frac <= 0.0 {
                        continue;
                    }
                    let b = a - frac * std::f64::consts::TAU;
                    out.push(shape_block(
                        wedge_segments(cx2, cy, r2, 0.0, a, b),
                        Some(series_color(i)),
                        Some([1.0, 1.0, 1.0]),
                        0.75,
                    ));
                    pie_label(out, &mut placed, i, cx2, r2, a, b);
                    a = b;
                }
            }
            OfPieKind::Bar => {
                // One stacked column, 2 × R2 tall, segments from the bottom up.
                let mut y = cy - r2;
                for &i in &moved {
                    let seg_h = values[i].max(0.0) / other_total * 2.0 * r2;
                    if seg_h <= 0.0 {
                        continue;
                    }
                    out.push(rect_shape(
                        cx2 - bw / 2.0,
                        y,
                        bw,
                        seg_h,
                        Some(series_color(i)),
                        Some([1.0, 1.0, 1.0]),
                        0.75,
                    ));
                    if let Some(text) = data_label(chart, 0, i, values[i], &cats) {
                        push_data_label(
                            out,
                            &mut placed,
                            &text,
                            cx2 - 30.0,
                            CHART_H - (y + seg_h / 2.0) - DATA_LABEL_SIZE * 0.7,
                            60.0,
                            Align::Center,
                        );
                    }
                    y += seg_h;
                }
            }
        }

        // `c:serLines`: two connectors from the Other wedge's arc bounds to
        // the secondary plot's left edge (pie) or the column's left corners.
        if cfg.ser_lines {
            let tx = match cfg.kind {
                OfPieKind::Pie => cx2 - r2,
                OfPieKind::Bar => cx2 - bw / 2.0,
            };
            out.push(line_shape(
                cx1 + r1 * other_a0.cos(),
                cy + r1 * other_a0.sin(),
                tx,
                cy + r2,
                AXIS_RGB,
                0.75,
            ));
            out.push(line_shape(
                cx1 + r1 * other_a1.cos(),
                cy + r1 * other_a1.sin(),
                tx,
                cy - r2,
                AXIS_RGB,
                0.75,
            ));
        }
    }

    // The legend lists every original category, in order — no « Other » entry
    // (it is an aggregate, not a data point).
    draw_legend_items(&cats, out, series_color);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::chart::parse_chart;
    use crate::content::vector::PathSeg;
    use crate::model::{BlockKind, Inline, Shape, Table};

    // ── local mini-helpers (the chart.rs helpers stay private) ──────────────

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

    /// Filled wedge shapes (contain a cubic arc) whose path starts at `(cx, cy)`.
    fn wedges_at(blocks: &[Block], cx: f64, cy: f64) -> Vec<&Shape> {
        shapes(blocks)
            .into_iter()
            .filter(|s| {
                s.fill.is_some()
                    && s.segments
                        .iter()
                        .any(|seg| matches!(seg, PathSeg::Cubic(..)))
                    && matches!(s.segments.first(), Some(PathSeg::Move(x, y))
                        if (*x - cx).abs() < 1e-6 && (*y - cy).abs() < 1e-6)
            })
            .collect()
    }

    /// Standalone 2-point line shapes as `(x1, y1, x2, y2, stroke)`.
    fn line_shapes(blocks: &[Block]) -> Vec<(f64, f64, f64, f64, [f64; 3])> {
        shapes(blocks)
            .into_iter()
            .filter_map(|s| {
                if s.segments.len() == 2 && s.fill.is_none() {
                    if let (PathSeg::Move(x1, y1), PathSeg::Line(x2, y2)) =
                        (&s.segments[0], &s.segments[1])
                    {
                        return Some((*x1, *y1, *x2, *y2, s.stroke?));
                    }
                }
                None
            })
            .collect()
    }

    /// Filled axis-aligned rects as `(x, y, w, h, fill)` in canvas Y-up points.
    fn filled_rect_shapes(blocks: &[Block]) -> Vec<(f64, f64, f64, f64, [f64; 3])> {
        shapes(blocks)
            .into_iter()
            .filter_map(|s| {
                let fill = s.fill?;
                if s.segments.len() == 5 && matches!(s.segments.last(), Some(PathSeg::Close)) {
                    if let (
                        PathSeg::Move(x0, y0),
                        PathSeg::Line(x1, _),
                        PathSeg::Line(_, y2),
                        ..,
                    ) = (
                        &s.segments[0],
                        &s.segments[1],
                        &s.segments[2],
                        &s.segments[3],
                    ) {
                        return Some((*x0, *y0, x1 - x0, y2 - y0, fill));
                    }
                }
                None
            })
            .collect()
    }

    /// An of-pie chartSpace: one 5-point series (A..E = 40/30/15/8/7), with the
    /// plot-level extras injected (`ofPieType`, `splitType`, `splitPos`,
    /// `secondPieSize`, `serLines`, `custSplit`…).
    fn ofpie_xml(extras: &str, series_count: usize) -> String {
        let one_ser = r#"<c:ser>
        <c:cat><c:strRef><c:strCache>
          <c:pt idx="0"><c:v>A</c:v></c:pt><c:pt idx="1"><c:v>B</c:v></c:pt>
          <c:pt idx="2"><c:v>C</c:v></c:pt><c:pt idx="3"><c:v>D</c:v></c:pt>
          <c:pt idx="4"><c:v>E</c:v></c:pt>
        </c:strCache></c:strRef></c:cat>
        <c:val><c:numRef><c:numCache>
          <c:pt idx="0"><c:v>40</c:v></c:pt><c:pt idx="1"><c:v>30</c:v></c:pt>
          <c:pt idx="2"><c:v>15</c:v></c:pt><c:pt idx="3"><c:v>8</c:v></c:pt>
          <c:pt idx="4"><c:v>7</c:v></c:pt>
        </c:numCache></c:numRef></c:val>
      </c:ser>"#;
        let sers = one_ser.repeat(series_count);
        format!(
            r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea>
    <c:ofPieChart>
      {sers}
      {extras}
    </c:ofPieChart>
  </c:plotArea></c:chart>
</c:chartSpace>"#
        )
    }

    // Canvas geometry (plot_rect = (46, 54, 422, 218)).
    const CX1: f64 = 151.5; // 46 + 0.25 × 422
    const CX2: f64 = 362.5; // 46 + 0.75 × 422
    const CY: f64 = 163.0; // 54 + 218 / 2
    const R1: f64 = 94.95; // min(211, 218) / 2 × 0.9

    // ── pure split-rule tests ───────────────────────────────────────────────

    #[test]
    fn split_pos_counts_from_end() {
        let values = [40.0, 30.0, 15.0, 8.0, 7.0];
        let cfg = OfPieConfig {
            split: SplitType::Pos,
            split_pos: 2.0,
            ..Default::default()
        };
        assert_eq!(
            resolve_split(&values, &cfg),
            vec![false, false, false, true, true],
            "the last 2 points go to the second plot"
        );
        // Over-range positions clamp to n − 1 (the primary keeps one point).
        let cfg = OfPieConfig {
            split: SplitType::Pos,
            split_pos: 9.0,
            ..Default::default()
        };
        assert_eq!(
            resolve_split(&values, &cfg),
            vec![false, true, true, true, true]
        );
    }

    #[test]
    fn split_val_threshold() {
        let values = [40.0, 30.0, 15.0, 8.0, 7.0];
        let cfg = OfPieConfig {
            split: SplitType::Val,
            split_pos: 10.0,
            ..Default::default()
        };
        assert_eq!(
            resolve_split(&values, &cfg),
            vec![false, false, false, true, true],
            "points strictly below 10 split off"
        );
    }

    #[test]
    fn split_percent_threshold() {
        let values = [40.0, 30.0, 15.0, 8.0, 7.0]; // total 100
        let cfg = OfPieConfig {
            split: SplitType::Percent,
            split_pos: 10.0,
            ..Default::default()
        };
        assert_eq!(
            resolve_split(&values, &cfg),
            vec![false, false, false, true, true],
            "points below 10 % of the total split off"
        );
    }

    #[test]
    fn split_cust_indices() {
        let values = [40.0, 30.0, 15.0, 8.0, 7.0];
        let cfg = OfPieConfig {
            split: SplitType::Cust,
            cust_split: vec![1, 3, 99], // 99 is out of range: ignored
            ..Default::default()
        };
        assert_eq!(
            resolve_split(&values, &cfg),
            vec![false, true, false, true, false]
        );
    }

    #[test]
    fn split_auto_uses_default_position() {
        let values = [40.0, 30.0, 15.0, 8.0, 7.0];
        let cfg = OfPieConfig::default(); // Auto, split_pos = 3
        assert_eq!(
            resolve_split(&values, &cfg),
            vec![false, false, true, true, true],
            "auto = the last 3 points (Excel default)"
        );
    }

    #[test]
    fn second_pie_size_is_clamped() {
        assert_eq!(clamp_second_pie_size(50.0), 50.0);
        assert_eq!(clamp_second_pie_size(0.0), 5.0);
        assert_eq!(clamp_second_pie_size(250.0), 100.0);
    }

    // ── integration tests (parse_chart end to end) ──────────────────────────

    #[test]
    fn ofpie_pie_geometry_exact() {
        let blocks = parse_chart(&ofpie_xml(
            r#"<c:ofPieType val="pie"/><c:splitType val="pos"/><c:splitPos val="2"/>
               <c:secondPieSize val="50"/><c:serLines/>"#,
            1,
        ));
        let texts = label_texts(&blocks);
        assert!(
            !texts.iter().any(|t| t.contains("not rendered")),
            "rendered natively: {texts:?}"
        );

        // Primary pie: the 3 kept points + the aggregated « Other » wedge.
        let primary = wedges_at(&blocks, CX1, CY);
        assert_eq!(primary.len(), 4, "3 kept + Other: {:?}", primary.len());
        // Secondary pie: the 2 split points.
        let secondary = wedges_at(&blocks, CX2, CY);
        assert_eq!(secondary.len(), 2, "split points D and E");

        // The first wedge starts at the centre, arcs from 12 o'clock and
        // sweeps 0.4 × τ (40/100) clockwise.
        let w0 = &primary[0].segments;
        assert!(
            matches!(w0[0], PathSeg::Move(x, y) if (x - CX1).abs() < 1e-6 && (y - CY).abs() < 1e-6),
            "wedge from the centre: {:?}",
            w0[0]
        );
        assert!(
            matches!(w0[1], PathSeg::Line(x, y)
                if (x - CX1).abs() < 1e-6 && (y - (CY + R1)).abs() < 1e-6),
            "arc starts at 12 o'clock: {:?}",
            w0[1]
        );
        let end_angle = std::f64::consts::FRAC_PI_2 - 0.4 * std::f64::consts::TAU;
        let (ex, ey) = (CX1 + R1 * end_angle.cos(), CY + R1 * end_angle.sin());
        let last = w0.iter().rev().find(|s| matches!(s, PathSeg::Cubic(..)));
        assert!(
            matches!(last, Some(PathSeg::Cubic(.., x, y))
                if (*x - ex).abs() < 1e-6 && (*y - ey).abs() < 1e-6),
            "first wedge sweeps 0.4τ: last {last:?} vs ({ex}, {ey})"
        );

        // The « Other » wedge aggregates the split share (15 % of the total)
        // and takes the colour of the first free slot (index n − k = 3).
        assert_eq!(primary[3].fill, Some(series_color(3)), "Other wedge colour");

        // Secondary radius = 50 % of the primary (secondPieSize = 50): the
        // first secondary wedge leaves the centre for its arc start at
        // 12 o'clock, exactly one R2 above the centre.
        let r2 = R1 * 0.5;
        assert!(
            matches!(secondary[0].segments.get(1), Some(PathSeg::Line(x, y))
                if (*x - CX2).abs() < 1e-6 && (*y - (CY + r2)).abs() < 1e-6),
            "secondary radius {r2}: {:?}",
            secondary[0].segments.get(1)
        );

        // serLines: exactly 2 connectors, from the Other wedge's arc bounds to
        // the secondary pie's left edge top/bottom.
        let lines = line_shapes(&blocks);
        let a_start = std::f64::consts::FRAC_PI_2 - 0.85 * std::f64::consts::TAU;
        let a_end = std::f64::consts::FRAC_PI_2 - std::f64::consts::TAU;
        let p_start = (CX1 + R1 * a_start.cos(), CY + R1 * a_start.sin());
        let p_end = (CX1 + R1 * a_end.cos(), CY + R1 * a_end.sin());
        let target_top = (CX2 - r2, CY + r2);
        let target_bot = (CX2 - r2, CY - r2);
        let connectors: Vec<_> = lines
            .iter()
            .filter(|l| {
                let hits = |p: (f64, f64), q: (f64, f64)| {
                    ((l.0 - p.0).abs() < 1e-6 && (l.1 - p.1).abs() < 1e-6)
                        && ((l.2 - q.0).abs() < 1e-6 && (l.3 - q.1).abs() < 1e-6)
                };
                hits(p_start, target_top) || hits(p_end, target_bot)
            })
            .collect();
        assert_eq!(connectors.len(), 2, "two serLines connectors: {lines:?}");

        // Legend lists every original category (no « Other » entry), and the
        // accessible table carries the split points.
        for c in ["A", "B", "C", "D", "E"] {
            assert!(texts.iter().any(|t| t == c), "legend category {c}");
        }
        let cells = table_cell_texts(&blocks);
        assert!(cells.iter().any(|c| c == "8"), "table keeps D: {cells:?}");
        assert!(cells.iter().any(|c| c == "7"), "table keeps E: {cells:?}");
    }

    #[test]
    fn ofpie_bar_variant_stacked_column() {
        let blocks = parse_chart(&ofpie_xml(
            r#"<c:ofPieType val="bar"/><c:splitType val="pos"/><c:splitPos val="2"/>
               <c:secondPieSize val="50"/><c:serLines/>"#,
            1,
        ));
        // Primary pie unchanged: 4 wedges; NO secondary pie.
        assert_eq!(wedges_at(&blocks, CX1, CY).len(), 4);
        assert_eq!(wedges_at(&blocks, CX2, CY).len(), 0, "bar variant: no second pie");

        // The split points (8 and 7, total 15) stack into ONE column centred
        // on cx2, 0.35 × (plot-quarter-width) wide, 2 × R2 tall.
        let r2 = R1 * 0.5;
        let bw = 0.35 * (422.0 / 4.0);
        let col_x = CX2 - bw / 2.0;
        let rects: Vec<_> = filled_rect_shapes(&blocks)
            .into_iter()
            .filter(|(_, _, w, _, _)| (*w - bw).abs() < 1e-6)
            .collect();
        assert_eq!(rects.len(), 2, "two stacked segments: {rects:?}");
        let (h_d, h_e) = (8.0 / 15.0 * 2.0 * r2, 7.0 / 15.0 * 2.0 * r2);
        // Bottom segment = D (first split point), stacked from cy − R2 upward.
        assert!(
            (rects[0].0 - col_x).abs() < 1e-6
                && (rects[0].1 - (CY - r2)).abs() < 1e-6
                && (rects[0].3 - h_d).abs() < 1e-6,
            "bottom segment D: {:?} vs x={col_x} y={} h={h_d}",
            rects[0],
            CY - r2
        );
        assert!(
            (rects[1].1 - (CY - r2 + h_d)).abs() < 1e-6 && (rects[1].3 - h_e).abs() < 1e-6,
            "top segment E stacks on D: {:?}",
            rects[1]
        );
        assert_eq!(rects[0].4, series_color(3));
        assert_eq!(rects[1].4, series_color(4));

        // Connectors land on the column's left corners (not the pie edge).
        let lines = line_shapes(&blocks);
        let to_column = lines
            .iter()
            .filter(|l| (l.2 - col_x).abs() < 1e-6)
            .count();
        assert_eq!(to_column, 2, "connectors to the column: {lines:?}");
    }

    #[test]
    fn ofpie_cust_split_uses_indices() {
        let blocks = parse_chart(&ofpie_xml(
            r#"<c:splitType val="cust"/><c:custSplit>
                 <c:secondPiePt idx="1"/><c:secondPiePt idx="3"/>
               </c:custSplit>"#,
            1,
        ));
        // Points 1 and 3 split off: 3 kept + Other = 4 primary, 2 secondary.
        assert_eq!(wedges_at(&blocks, CX1, CY).len(), 4);
        assert_eq!(wedges_at(&blocks, CX2, CY).len(), 2);
    }

    #[test]
    fn ofpie_no_serlines_no_connectors() {
        let blocks = parse_chart(&ofpie_xml(
            r#"<c:splitType val="pos"/><c:splitPos val="2"/>"#,
            1,
        ));
        assert_eq!(wedges_at(&blocks, CX1, CY).len(), 4);
        assert!(
            line_shapes(&blocks).is_empty(),
            "no connectors without c:serLines: {:?}",
            line_shapes(&blocks).len()
        );
    }

    #[test]
    fn ofpie_multi_series_still_fallback() {
        let blocks = parse_chart(&ofpie_xml(r#"<c:splitPos val="2"/>"#, 2));
        assert!(
            wedges_at(&blocks, CX1, CY).is_empty() && wedges_at(&blocks, CX2, CY).is_empty(),
            "no invented of-pie geometry for 2 series"
        );
        let texts = label_texts(&blocks);
        assert!(
            texts.iter().any(|t| t.contains("ofPieChart")),
            "explicit signal: {texts:?}"
        );
        let cells = table_cell_texts(&blocks);
        assert!(cells.iter().any(|c| c == "40"), "data preserved: {cells:?}");
    }
}
