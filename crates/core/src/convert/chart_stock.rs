//! Native renderer for `c:stockChart` — HLC and OHLC (candlestick) charts —
//! and for Excel's Volume-* variants ([`ChartKind::StockVolume`]).
//!
//! Series roles are **positional** (the format encodes no role marker):
//! 3 series ⇒ High, Low, Close (HLC, close shown as a tick); 4 series ⇒ Open,
//! High, Low, Close (OHLC, open/close shown as a candle body via
//! `c:upDownBars`). Any other arity in a bare `c:stockChart` — 5 series is
//! schema-invalid, `CT_StockChart` allows only 3–4 `CT_LineSer` — and series
//! of unequal lengths stay an explicit fallback (decided in `chart.rs`),
//! never rendered here.
//!
//! The Volume-HLC / Volume-OHLC variants are NOT 5-series stock charts: they
//! combine a single-series sibling `c:barChart` (the volume) with a 3/4-series
//! `c:stockChart` in one plotArea. They render as **two panes** inside the
//! global plot rect: the volume columns in a bottom pane (a quarter of the
//! height after an 8-pt gutter, on their own zero-baseline axis whose ticks
//! sit at the right edge), the price candles in the top pane on a price-only
//! scale — the volume magnitude never widens the price axis.
//!
//! Unlike every other chart type, the value axis is **not** pinned to zero:
//! stock prices live far from 0, so the range is the plain min/max of all
//! series (Excel's convention).

use super::chart::{
    data_label, draw_cat_axis_title, draw_category_labels, draw_legend, draw_value_axis,
    draw_value_axis_in, line_shape, map_value_y, plot_rect, push_data_label, rect_shape,
    series_color, stock_volume_split, AxisLabelSide, Chart, ChartKind, AXIS_RGB, CHART_H,
    DATA_LABEL_SIZE, GRID_RGB,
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
/// (1–2 series, or 5+ in a bare `c:stockChart`) is not renderable. For a
/// Volume-* combo this counts only the stock subset (3 or 4), never the
/// volume column series.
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
    stock_value_range_of(chart, &(0..chart.series.len()).collect::<Vec<_>>())
}

/// [`stock_value_range`] restricted to a subset of series — the price series
/// of a Volume-* chart, so the volume magnitude never widens the price axis.
fn stock_value_range_of(chart: &Chart, idx: &[usize]) -> (f64, f64) {
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for &i in idx {
        for &v in &chart.series[i].values {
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
/// [`ChartKind::StockVolume`] takes the two-pane Volume-* path.
pub(crate) fn render_stock(chart: &Chart, out: &mut Vec<Block>) {
    if chart.kind == ChartKind::StockVolume {
        render_stock_volume(chart, out);
        return;
    }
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
    let (x0, y0, w, h) = plot_rect();
    let (lo, hi) = stock_value_range(chart);
    draw_value_axis(chart, out, lo, hi);
    draw_category_labels(&cats, out);
    let all: Vec<usize> = (0..chart.series.len()).collect();
    draw_stock_geometry(chart, out, roles, &all, (x0, y0, w, h), y0);
    draw_cat_axis_title(chart, out, false);
    draw_legend(chart, out, &cats);
}

/// The two-pane Volume-HLC / Volume-OHLC layout (a documented rendering
/// choice): the global plot rect splits into a bottom **volume pane** (a
/// quarter of the height left after an 8-pt gutter) and a top **price pane**
/// (the rest). Both panes share the same X slots, category centres and
/// `gapWidth`; the axes are independent (price ticks on the left, volume
/// ticks at the right edge), so no grid line crosses the gutter. Category
/// labels are drawn once, under the bottom pane; the legend and the
/// accessible table keep every series in its original order.
fn render_stock_volume(chart: &Chart, out: &mut Vec<Block>) {
    // `chart.rs` validated the split before routing here; recompute it (a
    // cheap second line) and bail out rather than guess if it ever drifts.
    let Some((vol_idx, stock_idx)) = stock_volume_split(chart) else {
        return;
    };
    let Some(roles) = detect_roles(stock_idx.len()) else {
        return;
    };
    let n = chart.series[stock_idx[0]].values.len();
    if n == 0 {
        return;
    }
    let cats = chart.categories();
    let (x0, y0, w, h) = plot_rect();
    const GUTTER: f64 = 8.0;
    let vol_h = (h - GUTTER) * 0.25;
    let price_y0 = y0 + vol_h + GUTTER;
    let price_h = h - vol_h - GUTTER;

    // Price axis (top pane, stock-series-only range) and volume axis (bottom
    // pane, zero baseline, own max — an all-zero volume gets a unit span and
    // draws nothing).
    let (lo, hi) = stock_value_range_of(chart, &stock_idx);
    draw_value_axis_in(
        chart,
        out,
        lo,
        hi,
        (x0, price_y0, w, price_h),
        AxisLabelSide::Left,
        true,
    );
    let vol_hi = chart.series[vol_idx]
        .values
        .iter()
        .copied()
        .fold(0.0_f64, f64::max);
    let vol_hi = if vol_hi > 0.0 { vol_hi } else { 1.0 };
    draw_value_axis_in(
        chart,
        out,
        0.0,
        vol_hi,
        (x0, y0, w, vol_h),
        AxisLabelSide::Right,
        true,
    );
    draw_category_labels(&cats, out);

    draw_stock_geometry(
        chart,
        out,
        roles,
        &stock_idx,
        (x0, price_y0, w, price_h),
        price_y0,
    );

    // Volume columns: same slots/width as the candles (shared `gapWidth`),
    // baseline zero, palette colour of the volume series' REAL global index.
    // A zero volume is valid and simply draws no degenerate rect.
    let gap = chart.gap_width_pct.unwrap_or(150.0).max(0.0);
    let slot = w / n as f64;
    let bw = slot / (1.0 + gap / 100.0);
    let vol = &chart.series[vol_idx];
    let mut placed: Vec<Rect> = Vec::new();
    for (i, &v) in vol.values.iter().enumerate() {
        let cx = x0 + slot * (i as f64 + 0.5);
        if v > 0.0 {
            let yv = map_value_y(v, 0.0, vol_hi, y0, vol_h);
            out.push(rect_shape(
                cx - bw / 2.0,
                y0,
                bw,
                yv - y0,
                Some(series_color(vol_idx)),
                None,
                0.0,
            ));
        }
        // Volume data labels (only when the file asks for them) sit in the
        // volume pane, on the volume scale.
        if let Some(text) = data_label(chart, vol_idx, i, v, &cats) {
            let yv = map_value_y(v, 0.0, vol_hi, y0, vol_h);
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
    draw_cat_axis_title(chart, out, false);
    draw_legend(chart, out, &cats);
}

/// Draw the price geometry of a stock chart inside `pane` — `(x0, y0, w, h)`
/// in canvas Y-up points — for the series at `stock_idx` (the roles are
/// positional over that subset): high-low lines (`c:hiLowLines`), candle
/// bodies (`c:upDownBars`, OHLC) or close ticks (HLC), and per-point data
/// labels. Drop lines stop at `drop_y` — the pane bottom: for Volume-* charts
/// the price pane's, never the volume pane's.
fn draw_stock_geometry(
    chart: &Chart,
    out: &mut Vec<Block>,
    roles: StockRoles,
    stock_idx: &[usize],
    pane: (f64, f64, f64, f64),
    drop_y: f64,
) {
    let (x0, y0, w, h) = pane;
    let (lo, hi) = stock_value_range_of(chart, stock_idx);
    let n = chart.series[stock_idx[0]].values.len();
    let cats = chart.categories();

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
                chart.series[stock_idx[0]].values[i],
                chart.series[stock_idx[1]].values[i],
                chart.series[stock_idx[2]].values[i],
            ),
            StockRoles::Ohlc => (
                Some(chart.series[stock_idx[0]].values[i]),
                chart.series[stock_idx[1]].values[i],
                chart.series[stock_idx[2]].values[i],
                chart.series[stock_idx[3]].values[i],
            ),
        };
        let y_high = map_value_y(high, lo, hi, y0, h);
        let y_low = map_value_y(low, lo, hi, y0, h);
        // Drop lines hang from each high to the pane bottom, behind the rest.
        if chart.has_drop_lines {
            out.push(line_shape(cx, y_high, cx, drop_y, GRID_RGB, 0.5));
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
                    out.push(line_shape(
                        cx - bw / 2.0,
                        yc,
                        cx + bw / 2.0,
                        yc,
                        AXIS_RGB,
                        1.0,
                    ));
                } else {
                    // Up days (close ≥ open) are white candles, down days dark.
                    let fill = if close >= o {
                        [1.0, 1.0, 1.0]
                    } else {
                        AXIS_RGB
                    };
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
        for &si in stock_idx {
            let s = &chart.series[si];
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::vector::PathSeg;
    use crate::convert::chart::{parse_chart, series_color, Series};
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
            assert!(
                cells.iter().any(|c| c == name),
                "table header {name}: {cells:?}"
            );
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
            &[
                (10.0, 12.0),
                (14.0, 13.0),
                (9.0, 8.0),
                (12.0, 11.0),
                (100.0, 90.0),
            ],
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
        let blocks = parse_chart(&stock_xml(
            &[(14.0, 13.0), (9.0, 8.0)],
            r#"<c:hiLowLines/>"#,
        ));
        let texts = label_texts(&blocks);
        assert!(
            texts.iter().any(|t| t.contains("stockChart")),
            "explicit signal: {texts:?}"
        );
    }

    #[test]
    fn stock_non_finite_gap_matches_omitted_option() {
        let series = [(10.0, 12.0), (14.0, 13.0), (9.0, 8.0), (12.0, 11.0)];
        let reference = parse_chart(&stock_xml(&series, r#"<c:hiLowLines/><c:upDownBars/>"#));
        for value in ["NaN", "inf", "-inf"] {
            let extras = format!(r#"<c:hiLowLines/><c:upDownBars/><c:gapWidth val="{value}"/>"#);
            assert_eq!(
                reference,
                parse_chart(&stock_xml(&series, &extras)),
                "non-finite gap {value} must retain the schema default"
            );
        }
    }

    // ── Volume-HLC / Volume-OHLC (sibling barChart + stockChart) ─────────────
    //
    // Excel's Volume-* stock charts are NOT 5-series `c:stockChart`s (the
    // schema allows only 3–4 `CT_LineSer`): they are a combination of a
    // single-series `c:barChart` (the Volume columns) and a 3/4-series
    // `c:stockChart` in the same plotArea. Detection must be STRUCTURAL
    // (exactly one Column series + 3|4 Stock series of equal lengths) —
    // the builders below deliberately use arbitrary names, never "Volume".

    /// Two-pane geometry: the volume pane is the bottom quarter of the plot
    /// rect (after an 8-pt gutter), the price pane the rest on top.
    const VOL_H: f64 = 52.5;
    const GUTTER_TOP: f64 = Y0 + VOL_H; // 106.5
    const PRICE_Y0: f64 = GUTTER_TOP + 8.0; // 114.5
    const PRICE_H: f64 = 218.0 - VOL_H - 8.0; // 157.5

    /// Price mapping in the TOP pane: the stock-only [8, 14] range.
    fn py(v: f64) -> f64 {
        map_value_y(v, 8.0, 14.0, PRICE_Y0, PRICE_H)
    }

    /// A Volume-* chartSpace: one `c:barChart` group (one series, arbitrary
    /// name "Q") and one `c:stockChart` group (`prices` series named
    /// Alpha…Epsilon), in either document order.
    fn volume_stock_xml(
        bar_first: bool,
        vol: (f64, f64),
        prices: &[(f64, f64)],
        extras: &str,
    ) -> String {
        let names = ["Alpha", "Beta", "Gamma", "Delta", "Epsilon"];
        let stock_sers: String = prices
            .iter()
            .enumerate()
            .map(|(i, (v0, v1))| stock_ser(names[i], *v0, *v1))
            .collect();
        let bar = format!(
            r#"<c:barChart><c:barDir val="col"/>{}</c:barChart>"#,
            stock_ser("Q", vol.0, vol.1)
        );
        let stock = format!("<c:stockChart>{stock_sers}{extras}</c:stockChart>");
        let groups = if bar_first {
            format!("{bar}{stock}")
        } else {
            format!("{stock}{bar}")
        };
        format!(
            r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea>
    {groups}
  </c:plotArea></c:chart>
</c:chartSpace>"#
        )
    }

    /// The standard VHLC fixture: prices in [8, 14], volumes 90/100.
    fn vhlc_xml(bar_first: bool) -> String {
        volume_stock_xml(
            bar_first,
            (90.0, 100.0),
            &[(14.0, 13.0), (9.0, 8.0), (12.0, 11.0)],
            r#"<c:hiLowLines/><c:gapWidth val="150"/>"#,
        )
    }

    /// The standard VOHLC fixture: A 10/14/9/12 (up), B 12/13/8/11 (down).
    fn vohlc_xml(bar_first: bool, extras: &str) -> String {
        volume_stock_xml(
            bar_first,
            (90.0, 100.0),
            &[(10.0, 12.0), (14.0, 13.0), (9.0, 8.0), (12.0, 11.0)],
            extras,
        )
    }

    #[test]
    fn vhlc_native_in_both_group_orders() {
        for bar_first in [true, false] {
            let blocks = parse_chart(&vhlc_xml(bar_first));
            let texts = label_texts(&blocks);
            assert!(
                !texts.iter().any(|t| t.contains("not rendered")),
                "rendered natively (bar_first={bar_first}): {texts:?}"
            );
            let lines = line_shapes(&blocks);
            // High-low lines in the top pane, on the stock-only [8, 14]
            // range — the 90/100 volumes must NOT widen the price scale.
            for (cx, lo, hi) in [(CX_A, 9.0, 14.0), (CX_B, 8.0, 13.0)] {
                assert!(
                    lines.iter().any(|l| (l.0 - cx).abs() < 1e-6
                        && (l.2 - cx).abs() < 1e-6
                        && (l.1 - py(lo)).abs() < 1e-6
                        && (l.3 - py(hi)).abs() < 1e-6),
                    "hi-low line at {cx} (bar_first={bar_first}): {lines:?}"
                );
            }
            // HLC close ticks: half-width, right of the centre, in the pane.
            for (cx, close) in [(CX_A, 12.0), (CX_B, 11.0)] {
                assert!(
                    lines.iter().any(|l| (l.0 - cx).abs() < 1e-6
                        && (l.1 - py(close)).abs() < 1e-6
                        && (l.2 - (cx + BW / 2.0)).abs() < 1e-6
                        && (l.3 - py(close)).abs() < 1e-6),
                    "close tick at {cx} (bar_first={bar_first}): {lines:?}"
                );
            }
            // No candle bodies for HLC (only the two volume columns).
            assert!(
                filled_rect_shapes(&blocks)
                    .iter()
                    .all(|r| r.4 != [1.0, 1.0, 1.0] && r.4 != AXIS_RGB),
                "no candle fills in VHLC"
            );
        }
    }

    #[test]
    fn vohlc_native_in_both_group_orders() {
        for bar_first in [true, false] {
            let blocks = parse_chart(&vohlc_xml(
                bar_first,
                r#"<c:hiLowLines/><c:upDownBars/><c:gapWidth val="150"/>"#,
            ));
            let texts = label_texts(&blocks);
            assert!(
                !texts.iter().any(|t| t.contains("not rendered")),
                "rendered natively (bar_first={bar_first}): {texts:?}"
            );
            // Candle bodies live in the TOP pane: white up body A, dark down
            // body B, width 84.4 (shared gapWidth 150).
            let bodies: Vec<_> = filled_rect_shapes(&blocks)
                .into_iter()
                .filter(|r| r.4 == [1.0, 1.0, 1.0] || r.4 == AXIS_RGB)
                .collect();
            assert_eq!(bodies.len(), 2, "two candle bodies: {bodies:?}");
            assert!(
                (bodies[0].0 - (CX_A - BW / 2.0)).abs() < 1e-6
                    && (bodies[0].1 - py(10.0)).abs() < 1e-6
                    && (bodies[0].3 - (py(12.0) - py(10.0))).abs() < 1e-6,
                "up body A: {:?}",
                bodies[0]
            );
            assert_eq!(bodies[0].4, [1.0, 1.0, 1.0], "up body is white");
            assert!(
                (bodies[1].0 - (CX_B - BW / 2.0)).abs() < 1e-6
                    && (bodies[1].1 - py(11.0)).abs() < 1e-6
                    && (bodies[1].3 - (py(12.0) - py(11.0))).abs() < 1e-6,
                "down body B: {:?}",
                bodies[1]
            );
        }
    }

    #[test]
    fn volume_columns_exact_in_bottom_pane() {
        // barChart first ⇒ the volume series is the global index 0.
        let blocks = parse_chart(&vhlc_xml(true));
        let bars: Vec<_> = filled_rect_shapes(&blocks)
            .into_iter()
            .filter(|r| (r.2 - BW).abs() < 1e-6)
            .collect();
        assert_eq!(bars.len(), 2, "two volume columns: {bars:?}");
        for (bar, cx, v) in [(bars[0], CX_A, 90.0), (bars[1], CX_B, 100.0)] {
            assert!(
                (bar.0 - (cx - BW / 2.0)).abs() < 1e-6
                    && (bar.1 - Y0).abs() < 1e-6
                    && (bar.3 - v / 100.0 * VOL_H).abs() < 1e-6,
                "column at {cx} height {}: {bar:?}",
                v / 100.0 * VOL_H
            );
        }
        assert_eq!(bars[0].4, series_color(0), "volume keeps its real index");
    }

    #[test]
    fn volume_column_colour_is_its_real_series_index() {
        // stockChart first ⇒ the volume series is the global index 3.
        let blocks = parse_chart(&vhlc_xml(false));
        let bars: Vec<_> = filled_rect_shapes(&blocks)
            .into_iter()
            .filter(|r| (r.2 - BW).abs() < 1e-6)
            .collect();
        assert_eq!(bars.len(), 2, "two volume columns: {bars:?}");
        for bar in &bars {
            assert_eq!(bar.4, series_color(3), "index 3 palette, not 0");
        }
    }

    #[test]
    fn no_grid_line_crosses_the_gutter() {
        let blocks = parse_chart(&vohlc_xml(
            true,
            r#"<c:hiLowLines/><c:upDownBars/><c:dropLines/><c:gapWidth val="150"/>"#,
        ));
        for l in line_shapes(&blocks) {
            let horizontal = (l.1 - l.3).abs() < 1e-9;
            if horizontal && l.4 == GRID_RGB {
                assert!(
                    l.1 <= GUTTER_TOP + 1e-9 || l.1 >= PRICE_Y0 - 1e-9,
                    "grid line inside the gutter: {l:?}"
                );
            }
        }
    }

    #[test]
    fn vohlc_drop_lines_stop_at_price_pane_bottom() {
        let blocks = parse_chart(&vohlc_xml(
            true,
            r#"<c:hiLowLines/><c:dropLines/><c:gapWidth val="150"/>"#,
        ));
        let lines = line_shapes(&blocks);
        for (cx, high) in [(CX_A, 14.0), (CX_B, 13.0)] {
            assert!(
                lines.iter().any(|l| (l.0 - cx).abs() < 1e-6
                    && (l.2 - cx).abs() < 1e-6
                    && (l.1 - py(high)).abs() < 1e-6
                    && (l.3 - PRICE_Y0).abs() < 1e-6
                    && l.4 == GRID_RGB),
                "drop line at {cx} stops at the price pane bottom, not the plot: {lines:?}"
            );
        }
    }

    #[test]
    fn vohlc_doji_draws_line_not_rect() {
        // A: open == close == 11 (doji); B up.
        let blocks = parse_chart(&volume_stock_xml(
            true,
            (90.0, 100.0),
            &[(11.0, 10.0), (14.0, 13.0), (9.0, 8.0), (11.0, 12.0)],
            r#"<c:hiLowLines/><c:upDownBars/><c:gapWidth val="150"/>"#,
        ));
        let lines = line_shapes(&blocks);
        assert!(
            lines.iter().any(|l| (l.0 - (CX_A - BW / 2.0)).abs() < 1e-6
                && (l.1 - py(11.0)).abs() < 1e-6
                && (l.2 - (CX_A + BW / 2.0)).abs() < 1e-6
                && (l.3 - py(11.0)).abs() < 1e-6),
            "doji horizontal tick in the price pane: {lines:?}"
        );
        // Exactly ONE candle body (B): the doji left no rect; volume columns
        // are palette-coloured, never white/dark.
        let bodies: Vec<_> = filled_rect_shapes(&blocks)
            .into_iter()
            .filter(|r| r.4 == [1.0, 1.0, 1.0] || r.4 == AXIS_RGB)
            .collect();
        assert_eq!(bodies.len(), 1, "only B has a body: {bodies:?}");
    }

    #[test]
    fn zero_volume_draws_no_degenerate_rect() {
        let blocks = parse_chart(&volume_stock_xml(
            true,
            (0.0, 100.0),
            &[(14.0, 13.0), (9.0, 8.0), (12.0, 11.0)],
            r#"<c:hiLowLines/><c:gapWidth val="150"/>"#,
        ));
        // Rendered natively; the zero volume is valid — just no rect.
        let texts = label_texts(&blocks);
        assert!(
            !texts.iter().any(|t| t.contains("not rendered")),
            "zero volume is valid: {texts:?}"
        );
        let bars: Vec<_> = filled_rect_shapes(&blocks)
            .into_iter()
            .filter(|r| r.4 == series_color(0) && (r.2 - BW).abs() < 1e-6)
            .collect();
        assert_eq!(bars.len(), 1, "only the B column: {bars:?}");
        assert!((bars[0].0 - (CX_B - BW / 2.0)).abs() < 1e-6);
        // No NaN/∞ coordinate anywhere.
        for s in shapes(&blocks) {
            for seg in &s.segments {
                if let PathSeg::Move(x, y) | PathSeg::Line(x, y) = seg {
                    assert!(x.is_finite() && y.is_finite(), "finite: ({x}, {y})");
                }
            }
        }
    }

    #[test]
    fn negative_volume_falls_back() {
        let blocks = parse_chart(&volume_stock_xml(
            true,
            (-5.0, 100.0),
            &[(14.0, 13.0), (9.0, 8.0), (12.0, 11.0)],
            r#"<c:hiLowLines/>"#,
        ));
        let texts = label_texts(&blocks);
        assert!(
            texts.iter().any(|t| t.contains("stockChart")),
            "explicit fallback, no negative-height rect: {texts:?}"
        );
    }

    #[test]
    fn canonical_non_finite_price_falls_back() {
        let blocks = parse_chart(&stock_xml(
            &[(14.0, 13.0), (9.0, 8.0), (f64::NAN, 11.0)],
            "",
        ));
        let texts = label_texts(&blocks);
        assert!(
            texts.iter().any(|t| t.contains("stockChart")),
            "canonical stock must reject non-finite prices: {texts:?}"
        );
    }

    #[test]
    fn non_finite_price_falls_back() {
        let blocks = parse_chart(&volume_stock_xml(
            true,
            (90.0, 100.0),
            &[(14.0, 13.0), (9.0, 8.0), (f64::NAN, 11.0)],
            r#"<c:hiLowLines/>"#,
        ));
        let texts = label_texts(&blocks);
        assert!(
            texts.iter().any(|t| t.contains("stockChart")),
            "explicit fallback, no NaN geometry: {texts:?}"
        );
    }

    #[test]
    fn volume_stock_unequal_lengths_fall_back() {
        // Volume series with a single point against 2-point price series.
        let xml = format!(
            r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea>
    <c:barChart><c:barDir val="col"/>
      <c:ser>
        <c:tx><c:strRef><c:strCache><c:pt idx="0"><c:v>Q</c:v></c:pt></c:strCache></c:strRef></c:tx>
        <c:cat><c:strRef><c:strCache><c:pt idx="0"><c:v>A</c:v></c:pt></c:strCache></c:strRef></c:cat>
        <c:val><c:numRef><c:numCache><c:pt idx="0"><c:v>90</c:v></c:pt></c:numCache></c:numRef></c:val>
      </c:ser>
    </c:barChart>
    <c:stockChart>{}{}{}<c:hiLowLines/></c:stockChart>
  </c:plotArea></c:chart>
</c:chartSpace>"#,
            stock_ser("Alpha", 14.0, 13.0),
            stock_ser("Beta", 9.0, 8.0),
            stock_ser("Gamma", 12.0, 11.0)
        );
        let texts = label_texts(&parse_chart(&xml));
        assert!(
            texts
                .iter()
                .any(|t| t.to_lowercase().contains("combination")),
            "explicit combination fallback: {texts:?}"
        );
    }

    #[test]
    fn other_volume_stock_arities_fall_back() {
        for prices in [
            &[(14.0, 13.0), (9.0, 8.0)][..], // 1 + 2
            &[
                (10.0, 12.0),
                (14.0, 13.0),
                (9.0, 8.0),
                (12.0, 11.0),
                (7.0, 6.0),
            ][..], // 1 + 5
        ] {
            let texts = label_texts(&parse_chart(&volume_stock_xml(
                true,
                (90.0, 100.0),
                prices,
                r#"<c:hiLowLines/>"#,
            )));
            assert!(
                texts
                    .iter()
                    .any(|t| t.to_lowercase().contains("combination")),
                "arity 1+{} is not renderable: {texts:?}",
                prices.len()
            );
        }
    }

    #[test]
    fn two_column_series_fall_back() {
        // 2 Column + 3 Stock: not a Volume-* chart.
        let xml = format!(
            r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea>
    <c:barChart><c:barDir val="col"/>{}{}</c:barChart>
    <c:stockChart>{}{}{}<c:hiLowLines/></c:stockChart>
  </c:plotArea></c:chart>
</c:chartSpace>"#,
            stock_ser("Q", 90.0, 100.0),
            stock_ser("R", 80.0, 70.0),
            stock_ser("Alpha", 14.0, 13.0),
            stock_ser("Beta", 9.0, 8.0),
            stock_ser("Gamma", 12.0, 11.0)
        );
        let texts = label_texts(&parse_chart(&xml));
        assert!(
            texts
                .iter()
                .any(|t| t.to_lowercase().contains("combination")),
            "2 volume columns is not Volume-*: {texts:?}"
        );
    }

    #[test]
    fn vhlc_legend_and_table_keep_original_series_order() {
        for (bar_first, header) in [
            (true, vec!["", "Q", "Alpha", "Beta", "Gamma"]),
            (false, vec!["", "Alpha", "Beta", "Gamma", "Q"]),
        ] {
            let blocks = parse_chart(&vhlc_xml(bar_first));
            let table = first_table(&blocks).expect("accessible table");
            let got: Vec<String> = table.rows[0].cells.iter().map(cell_str).collect();
            assert_eq!(got, header, "header order (bar_first={bar_first})");
            let texts = label_texts(&blocks);
            for name in ["Q", "Alpha", "Beta", "Gamma"] {
                assert!(texts.iter().any(|t| t == name), "legend {name}: {texts:?}");
            }
            let cells = table_cell_texts(&blocks);
            for v in ["90", "100", "14", "8"] {
                assert!(
                    cells.iter().any(|c| c == v),
                    "data {v} preserved: {cells:?}"
                );
            }
        }
    }

    #[test]
    fn categories_drawn_once_under_the_bottom_pane() {
        let blocks = parse_chart(&vhlc_xml(true));
        let texts = label_texts(&blocks);
        for cat in ["A", "B"] {
            assert_eq!(
                texts.iter().filter(|t| t.as_str() == cat).count(),
                1,
                "category {cat} exactly once: {texts:?}"
            );
        }
    }

    #[test]
    fn pane_ticks_stay_inside_their_pane() {
        // Volume max 90 (step 20 ⇒ an unbounded 100 tick would overshoot the
        // pane top into the gutter); price range [8.6, 13.9] (step 2 ⇒ the
        // unbounded 8 and 14 ticks would land in the gutter / above the
        // plot). Pane ticks and their grid lines must stay within [lo, hi].
        let blocks = parse_chart(&volume_stock_xml(
            true,
            (90.0, 45.0),
            &[(13.9, 13.0), (8.6, 9.0), (12.0, 11.0)],
            r#"<c:hiLowLines/><c:gapWidth val="150"/>"#,
        ));
        let texts = label_texts(&blocks);
        assert!(
            !texts.iter().any(|t| t.contains("not rendered")),
            "rendered natively: {texts:?}"
        );
        let price_top = PRICE_Y0 + PRICE_H; // 272
        for l in line_shapes(&blocks) {
            let horizontal = (l.1 - l.3).abs() < 1e-9;
            if horizontal && l.4 == GRID_RGB {
                assert!(
                    (Y0..=GUTTER_TOP + 1e-9).contains(&l.1)
                        || (PRICE_Y0 - 1e-9..=price_top + 1e-9).contains(&l.1),
                    "grid line outside its pane / in the gutter: {l:?}"
                );
            }
        }
        // The out-of-range ticks are gone entirely — labels follow the
        // gridlines under the same condition.
        assert!(
            !texts.iter().any(|t| t == "100"),
            "no 100 tick above the volume pane: {texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t == "8"),
            "no 8 tick below the price pane: {texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t == "14"),
            "no 14 tick above the price pane: {texts:?}"
        );
        // In-range ticks are still drawn.
        for tick in ["80", "10", "12"] {
            assert!(
                texts.iter().any(|t| t == tick),
                "tick {tick} kept: {texts:?}"
            );
        }
    }

    #[test]
    fn volume_axis_ticks_on_the_right() {
        let blocks = parse_chart(&vhlc_xml(true));
        // The volume axis (0–100 here) labels sit at the RIGHT edge of the
        // pane so they never collide with the price ticks on the left.
        let (x0, _y0, w, _h) = plot_rect();
        let mut found = false;
        for b in &blocks {
            if let BlockKind::Paragraph(p) = &b.kind {
                let text: String = p
                    .runs
                    .iter()
                    .filter_map(|r| match r {
                        Inline::Run(run) => Some(run.text.as_str()),
                        _ => None,
                    })
                    .collect();
                if text == "100" {
                    let f = b.frame.expect("tick label frame");
                    assert!(
                        (f.x + f.w - (x0 + w - 4.0)).abs() < 1e-6,
                        "volume tick at the pane's right edge: {f:?}"
                    );
                    found = true;
                }
            }
        }
        assert!(found, "a volume tick label exists");
    }
}
