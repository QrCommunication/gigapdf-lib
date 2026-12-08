//! Native renderer for `c:stockChart` — HLC and OHLC (candlestick) charts.
//!
//! Series roles are **positional** (the format encodes no role marker):
//! 3 series ⇒ High, Low, Close (HLC, close shown as a tick); 4 series ⇒ Open,
//! High, Low, Close (OHLC, open/close shown as a candle body via
//! `c:upDownBars`). Any other arity — including the Volume-* variants — and
//! series of unequal lengths stay an explicit fallback (decided in
//! `chart.rs`), never rendered here.
//!
//! Unlike every other chart type, the value axis is **not** pinned to zero:
//! stock prices live far from 0, so the range is the plain min/max of all
//! series (Excel's convention).

use super::chart::{
    data_label, draw_cat_axis_title, draw_category_labels, draw_legend, draw_value_axis,
    line_shape, map_value_y, plot_rect, push_data_label, rect_shape, Chart, AXIS_RGB,
    CHART_H, DATA_LABEL_SIZE, GRID_RGB,
};
use crate::model::{Align, Block, Rect};

/// The positional series roles a stock chart can take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StockRoles {
    /// 3 series: High, Low, Close.
    Hlc,
    /// 4 series: Open, High, Low, Close.
    Ohlc,
}

/// Map a series count to stock roles: `3 → HLC`, `4 → OHLC`, anything else
/// (1–2 series, or 5+ including the Volume-* variants) is not renderable.
pub(crate) fn detect_roles(n_series: usize) -> Option<StockRoles> {
    match n_series {
        3 => Some(StockRoles::Hlc),
        4 => Some(StockRoles::Ohlc),
        _ => None,
    }
}

/// The `[min, max]` over **all** series values, WITHOUT the zero baseline the
/// other chart types use — stock values are read against each other, not zero.
/// A flat dataset gets a unit span (same guard as the other ranges).
pub(crate) fn stock_value_range(chart: &Chart) -> (f64, f64) {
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

/// Render a stock chart: value axis (no zero baseline), per-category high-low
/// lines (`c:hiLowLines`), candle bodies (`c:upDownBars`, OHLC) or close ticks
/// (HLC), optional `c:dropLines`, data labels, legend, axis titles.
pub(crate) fn render_stock(chart: &Chart, out: &mut Vec<Block>) {
    let roles = match detect_roles(chart.series.len()) {
        Some(r) => r,
        // The arity/length validation in `chart.rs` already routed
        // non-canonical charts to the fallback; this is a second line.
        None => return,
    };
    let n = chart.series.first().map(|s| s.values.len()).unwrap_or(0);
    if n == 0 {
        return;
    }
    let cats = chart.categories();
    let (lo, hi) = stock_value_range(chart);
    let (x0, y0, w, h) = plot_rect();
    draw_value_axis(chart, out, lo, hi);
    draw_category_labels(&cats, out);

    // Category slots as in the column charts; the body width follows Excel's
    // `gapWidth` formula (150 % ⇒ the body takes 0.4 of the slot).
    let gap = chart.gap_width_pct.unwrap_or(150.0).max(0.0);
    let slot = w / n as f64;
    let bw = slot / (1.0 + gap / 100.0);

    let mut placed: Vec<Rect> = Vec::new();
    for i in 0..n {
        let cx = x0 + slot * (i as f64 + 0.5);
        let (open, high, low, close) = match roles {
            StockRoles::Hlc => (
                None,
                chart.series[0].values[i],
                chart.series[1].values[i],
                chart.series[2].values[i],
            ),
            StockRoles::Ohlc => (
                Some(chart.series[0].values[i]),
                chart.series[1].values[i],
                chart.series[2].values[i],
                chart.series[3].values[i],
            ),
        };
        let y_high = map_value_y(high, lo, hi, y0, h);
        let y_low = map_value_y(low, lo, hi, y0, h);
        // Drop lines hang from each high to the plot bottom, behind the rest.
        if chart.has_drop_lines {
            out.push(line_shape(cx, y_high, cx, y0, GRID_RGB, 0.5));
        }
        if chart.has_hi_low_lines {
            out.push(line_shape(cx, y_low, cx, y_high, AXIS_RGB, 1.0));
        }
        match roles {
            StockRoles::Ohlc if chart.has_up_down_bars => {
                let o = open.unwrap_or(close);
                let yo = map_value_y(o, lo, hi, y0, h);
                let yc = map_value_y(close, lo, hi, y0, h);
                if (yo - yc).abs() < f64::EPSILON {
                    // Doji (open == close): a horizontal tick — never a
                    // zero-height rect, which renderers can drop or distort.
                    out.push(line_shape(cx - bw / 2.0, yc, cx + bw / 2.0, yc, AXIS_RGB, 1.0));
                } else {
                    // Up days (close ≥ open) are white candles, down days dark.
                    let fill = if close >= o { [1.0, 1.0, 1.0] } else { AXIS_RGB };
                    out.push(rect_shape(
                        cx - bw / 2.0,
                        yo.min(yc),
                        bw,
                        (yo - yc).abs(),
                        Some(fill),
                        Some(AXIS_RGB),
                        1.0,
                    ));
                }
            }
            StockRoles::Hlc => {
                // The close is a half-width tick to the right of the centre.
                let yc = map_value_y(close, lo, hi, y0, h);
                out.push(line_shape(cx, yc, cx + bw / 2.0, yc, AXIS_RGB, 1.0));
            }
            StockRoles::Ohlc => {} // no upDownBars: the hi-low lines carry it
        }
        // Data labels (only when the file asks for them — no `c:dLbls` ⇒ none).
        for (si, s) in chart.series.iter().enumerate() {
            if let Some(text) = data_label(chart, si, i, s.values[i], &cats) {
                let yv = map_value_y(s.values[i], lo, hi, y0, h);
                push_data_label(
                    out,
                    &mut placed,
                    &text,
                    cx - 30.0,
                    CHART_H - yv - DATA_LABEL_SIZE * 0.7,
                    60.0,
                    Align::Center,
                );
            }
        }
    }
    draw_cat_axis_title(chart, out, false);
    draw_legend(chart, out, &cats);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::chart::{parse_chart, Series};
    use crate::content::vector::PathSeg;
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
                    if let (PathSeg::Move(x0, y0), PathSeg::Line(x1, _), PathSeg::Line(_, y2), ..) =
                        (&s.segments[0], &s.segments[1], &s.segments[2], &s.segments[3])
                    {
                        return Some((*x0, *y0, x1 - x0, y2 - y0, fill));
                    }
                }
                None
            })
            .collect()
    }

    // ── stock chartSpace builders ───────────────────────────────────────────

    fn stock_ser(name: &str, v0: f64, v1: f64) -> String {
        format!(
            r#"<c:ser>
        <c:tx><c:strRef><c:strCache><c:pt idx="0"><c:v>{name}</c:v></c:pt></c:strCache></c:strRef></c:tx>
        <c:cat><c:strRef><c:strCache>
          <c:pt idx="0"><c:v>A</c:v></c:pt><c:pt idx="1"><c:v>B</c:v></c:pt>
        </c:strCache></c:strRef></c:cat>
        <c:val><c:numRef><c:numCache>
          <c:pt idx="0"><c:v>{v0}</c:v></c:pt><c:pt idx="1"><c:v>{v1}</c:v></c:pt>
        </c:numCache></c:numRef></c:val>
      </c:ser>"#
        )
    }

    fn stock_xml(series: &[(f64, f64)], extras: &str) -> String {
        let names = ["Open", "High", "Low", "Close", "Volume"];
        let sers: String = series
            .iter()
            .enumerate()
            .map(|(i, (v0, v1))| stock_ser(names[i], *v0, *v1))
            .collect();
        format!(
            r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea>
    <c:stockChart>
      {sers}
      {extras}
    </c:stockChart>
  </c:plotArea></c:chart>
</c:chartSpace>"#
        )
    }

    // Canvas geometry: plot_rect = (46, 54, 422, 218); 2 categories ⇒
    // slot = 211, centres 151.5 / 362.5; gapWidth 150 ⇒ body width 84.4.
    const CX_A: f64 = 151.5;
    const CX_B: f64 = 362.5;
    const BW: f64 = 84.4;
    const Y0: f64 = 54.0;

    /// The plan's stock mapping: range [8, 14], no zero baseline.
    fn y(v: f64) -> f64 {
        map_value_y(v, 8.0, 14.0, Y0, 218.0)
    }

    // ── pure tests ──────────────────────────────────────────────────────────

    #[test]
    fn detect_roles_arities() {
        assert_eq!(detect_roles(3), Some(StockRoles::Hlc));
        assert_eq!(detect_roles(4), Some(StockRoles::Ohlc));
        for n in [0, 1, 2, 5, 6] {
            assert_eq!(detect_roles(n), None, "arity {n} is not renderable");
        }
    }

    #[test]
    fn stock_value_range_ignores_zero() {
        let mut chart = Chart::default();
        for vals in [[10.0, 12.0], [14.0, 13.0], [9.0, 8.0]] {
            let mut s = Series::default();
            s.values = vals.to_vec();
            chart.series.push(s);
        }
        assert_eq!(
            stock_value_range(&chart),
            (8.0, 14.0),
            "plain min/max — no forced zero baseline"
        );
        // A flat dataset still gets a non-degenerate span.
        let mut flat = Chart::default();
        let mut s = Series::default();
        s.values = vec![7.0, 7.0];
        flat.series.push(s);
        let (lo, hi) = stock_value_range(&flat);
        assert!((hi - lo).abs() > 0.0, "unit span guard: ({lo}, {hi})");
    }

    // ── integration tests ───────────────────────────────────────────────────

    #[test]
    fn stock_ohlc_candles_exact() {
        // A: open 10, high 14, low 9, close 12 (up); B: 12/13/8/11 (down).
        let blocks = parse_chart(&stock_xml(
            &[(10.0, 12.0), (14.0, 13.0), (9.0, 8.0), (12.0, 11.0)],
            r#"<c:hiLowLines/><c:upDownBars/><c:gapWidth val="150"/>"#,
        ));
        let texts = label_texts(&blocks);
        assert!(
            !texts.iter().any(|t| t.contains("not rendered")),
            "rendered natively: {texts:?}"
        );

        // Two high-low lines on the category centres, low → high.
        let lines = line_shapes(&blocks);
        for (cx, lo, hi) in [(CX_A, 9.0, 14.0), (CX_B, 8.0, 13.0)] {
            assert!(
                lines.iter().any(|l| (l.0 - cx).abs() < 1e-6
                    && (l.2 - cx).abs() < 1e-6
                    && (l.1 - y(lo)).abs() < 1e-6
                    && (l.3 - y(hi)).abs() < 1e-6),
                "hi-low line at x={cx} from {} to {}: {lines:?}",
                y(lo),
                y(hi)
            );
        }

        // Two candle bodies, gapWidth 150 ⇒ width 0.4 × slot = 84.4.
        let bodies: Vec<_> = filled_rect_shapes(&blocks)
            .into_iter()
            .filter(|(_, _, w, _, _)| (*w - BW).abs() < 1e-6)
            .collect();
        assert_eq!(bodies.len(), 2, "two candle bodies: {bodies:?}");
        // A is an UP day (close ≥ open): white body from y(open) to y(close).
        assert!(
            (bodies[0].0 - (CX_A - BW / 2.0)).abs() < 1e-6
                && (bodies[0].1 - y(10.0)).abs() < 1e-6
                && (bodies[0].3 - (y(12.0) - y(10.0))).abs() < 1e-6,
            "up body A: {:?} vs x={} y={} h={}",
            bodies[0],
            CX_A - BW / 2.0,
            y(10.0),
            y(12.0) - y(10.0)
        );
        assert_eq!(bodies[0].4, [1.0, 1.0, 1.0], "up body is white");
        // B is a DOWN day: dark body from y(close) to y(open).
        assert!(
            (bodies[1].0 - (CX_B - BW / 2.0)).abs() < 1e-6
                && (bodies[1].1 - y(11.0)).abs() < 1e-6
                && (bodies[1].3 - (y(12.0) - y(11.0))).abs() < 1e-6,
            "down body B: {:?}",
            bodies[1]
        );
        assert_eq!(bodies[1].4, AXIS_RGB, "down body is dark");

        // The Y mapping uses the [8, 14] range — y(8) is the plot bottom, so
        // the value axis carries no forced zero.
        assert!((y(8.0) - Y0).abs() < 1e-6);

        // Legend + accessible table carry the positional series names.
        for name in ["Open", "High", "Low", "Close"] {
            assert!(texts.iter().any(|t| t == name), "legend {name}: {texts:?}");
        }
        let cells = table_cell_texts(&blocks);
        for name in ["Open", "High", "Low", "Close"] {
            assert!(cells.iter().any(|c| c == name), "table header {name}: {cells:?}");
        }
        assert!(cells.iter().any(|c| c == "14"), "data preserved: {cells:?}");
    }

    #[test]
    fn stock_hlc_close_ticks() {
        // 3 series ⇒ HLC: high-low lines + close ticks, NO candle bodies.
        let blocks = parse_chart(&stock_xml(
            &[(14.0, 13.0), (9.0, 8.0), (12.0, 11.0)],
            r#"<c:hiLowLines/><c:gapWidth val="150"/>"#,
        ));
        let lines = line_shapes(&blocks);
        for (cx, lo, hi) in [(CX_A, 9.0, 14.0), (CX_B, 8.0, 13.0)] {
            assert!(
                lines.iter().any(|l| (l.0 - cx).abs() < 1e-6
                    && (l.2 - cx).abs() < 1e-6
                    && (l.1 - y(lo)).abs() < 1e-6
                    && (l.3 - y(hi)).abs() < 1e-6),
                "hi-low line at {cx}"
            );
        }
        // Close ticks: horizontal half-width ticks to the RIGHT of the centre.
        for (cx, close) in [(CX_A, 12.0), (CX_B, 11.0)] {
            assert!(
                lines.iter().any(|l| (l.0 - cx).abs() < 1e-6
                    && (l.1 - y(close)).abs() < 1e-6
                    && (l.2 - (cx + BW / 2.0)).abs() < 1e-6
                    && (l.3 - y(close)).abs() < 1e-6),
                "close tick at {cx} y={}: {lines:?}",
                y(close)
            );
        }
        assert!(
            filled_rect_shapes(&blocks)
                .iter()
                .all(|(_, _, w, _, _)| (*w - BW).abs() > 1e-6),
            "no candle bodies in HLC: {:?}",
            filled_rect_shapes(&blocks).len()
        );
    }

    #[test]
    fn stock_doji_draws_line_not_rect() {
        // A: open == close == 11 (doji) — never a zero-height rect; a line.
        let blocks = parse_chart(&stock_xml(
            &[(11.0, 10.0), (14.0, 13.0), (9.0, 8.0), (11.0, 12.0)],
            r#"<c:hiLowLines/><c:upDownBars/><c:gapWidth val="150"/>"#,
        ));
        let lines = line_shapes(&blocks);
        assert!(
            lines.iter().any(|l| (l.0 - (CX_A - BW / 2.0)).abs() < 1e-6
                && (l.1 - y(11.0)).abs() < 1e-6
                && (l.2 - (CX_A + BW / 2.0)).abs() < 1e-6
                && (l.3 - y(11.0)).abs() < 1e-6),
            "doji horizontal tick: {lines:?}"
        );
        // Exactly ONE real body (B, up) — the doji left no rect behind.
        let bodies: Vec<_> = filled_rect_shapes(&blocks)
            .into_iter()
            .filter(|(_, _, w, _, _)| (*w - BW).abs() < 1e-6)
            .collect();
        assert_eq!(bodies.len(), 1, "only B has a body: {bodies:?}");
    }

    #[test]
    fn stock_drop_lines() {
        let blocks = parse_chart(&stock_xml(
            &[(10.0, 12.0), (14.0, 13.0), (9.0, 8.0), (12.0, 11.0)],
            r#"<c:hiLowLines/><c:dropLines/><c:gapWidth val="150"/>"#,
        ));
        // Vertical GRID-coloured lines from each high down to the plot bottom.
        let lines = line_shapes(&blocks);
        for (cx, high) in [(CX_A, 14.0), (CX_B, 13.0)] {
            assert!(
                lines.iter().any(|l| (l.0 - cx).abs() < 1e-6
                    && (l.2 - cx).abs() < 1e-6
                    && (l.1 - y(high)).abs() < 1e-6
                    && (l.3 - Y0).abs() < 1e-6
                    && l.4 == GRID_RGB),
                "drop line at {cx} from y({high}) to plot bottom: {lines:?}"
            );
        }
    }

    #[test]
    fn stock_five_series_falls_back() {
        // Volume-* variants (≥ 5 series) are NOT rendered natively.
        let blocks = parse_chart(&stock_xml(
            &[(10.0, 12.0), (14.0, 13.0), (9.0, 8.0), (12.0, 11.0), (100.0, 90.0)],
            r#"<c:hiLowLines/>"#,
        ));
        let texts = label_texts(&blocks);
        assert!(
            texts.iter().any(|t| t.contains("stockChart")),
            "explicit signal: {texts:?}"
        );
        let cells = table_cell_texts(&blocks);
        assert!(cells.iter().any(|c| c == "14"), "data preserved: {cells:?}");
    }

    #[test]
    fn stock_two_series_falls_back() {
        let blocks = parse_chart(&stock_xml(&[(14.0, 13.0), (9.0, 8.0)], r#"<c:hiLowLines/>"#));
        let texts = label_texts(&blocks);
        assert!(
            texts.iter().any(|t| t.contains("stockChart")),
            "explicit signal: {texts:?}"
        );
    }
}
