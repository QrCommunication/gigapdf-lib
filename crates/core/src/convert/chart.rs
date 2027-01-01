//! From-scratch OOXML **chart** and **SmartArt** lowering — a self-contained
//! mini charting engine plus a diagram-data-model reader, both producing nodes of
//! the unified editable [`model`](crate::model).
//!
//! ## Why this exists
//!
//! A DrawingML chart (`c:chartSpace`) and a SmartArt diagram (`dgm:dataModel`)
//! carry their *data* (series, categories, hierarchy) but their *picture* is laid
//! out by the consuming app, not stored as ready-made geometry. Dropping them, or
//! keeping only a flat list of numbers, loses the visual. This module instead
//! **renders the chart itself** into real model [`Shape`](crate::model::Shape)s
//! (bars, wedges, polylines, axes, a legend) plus text labels, and lowers the
//! chart's numbers to a [`Table`](crate::model::Table) so both the figure *and*
//! the data survive. SmartArt becomes a nested bullet [`List`](crate::model::List)
//! (its hierarchy) and, when the laid-out drawing part is present, its
//! [`Shape`](crate::model::Shape)s too.
//!
//! ## Public API
//!
//! - [`parse_chart`] — a `c:chartSpace` XML string → `Vec<Block>` (a vector
//!   rendering block group followed by a data-`Table` block).
//! - [`parse_smartart`] — a `dgm:dataModel` XML string (+ an optional
//!   `dsp:drawing` XML) → `Vec<Block>` (a nested `List`, then any drawing shapes).
//!
//! Both are **pure parsers**: the Office importer wires them to the OOXML parts.
//! Malformed XML or missing pieces yield `Vec::new()` (or whatever parsed) —
//! never a panic.
//!
//! ## Coordinate convention
//!
//! Identical to the rest of the model: a [`Block::frame`](crate::model::Block) is
//! a top-left / Y-down [`Rect`](crate::model::Rect) in **PDF points**, while a
//! [`Shape`](crate::model::Shape)'s `segments` are **box-local, Y-up** (origin at
//! the frame's bottom-left, `0..w` × `0..h`) — exactly what the ODF/PPTX shape
//! lowering emits and what every exporter ([`web`](super::web),
//! [`export_model`](super::export_model)) flips back. Every chart shape here uses
//! the shared canvas [`Rect::new(0.0, 0.0, CHART_W, CHART_H)`] as its frame and
//! draws in that canvas's Y-up space.

use crate::content::vector::PathSeg;
use crate::model::style::Align;
use crate::model::{
    Block, BlockKind, CharStyle, Inline, InlineRun, List, ListItem, ListMarker, Paragraph,
    ParagraphStyle, Rect, Row, Shape, Table,
};

// ─────────────────────────────── canvas geometry ──────────────────────────────

/// Overall chart canvas width in points (a sensible default figure size).
/// Shared with the Office importers so anchored charts can be uniformly
/// scaled to their graphic frame.
pub(crate) const CHART_W: f64 = 480.0;
/// Overall chart canvas height in points.
pub(crate) const CHART_H: f64 = 300.0;

/// Left margin of the plot area (room for the value-axis tick labels).
const MARGIN_LEFT: f64 = 46.0;
/// Right margin of the plot area.
const MARGIN_RIGHT: f64 = 12.0;
/// Top margin of the plot area (room for the title).
const MARGIN_TOP: f64 = 28.0;
/// Bottom margin of the plot area (room for the category labels + the legend).
const MARGIN_BOTTOM: f64 = 54.0;

/// Height reserved at the very bottom for the legend strip.
const LEGEND_H: f64 = 22.0;

/// Default qualitative palette (Office-like). Series `i` uses `PALETTE[i % len]`.
/// Components are RGB in `0.0..=1.0`.
const PALETTE: [[f64; 3]; 10] = [
    [0.271, 0.471, 0.741], // blue
    [0.918, 0.486, 0.196], // orange
    [0.643, 0.643, 0.643], // grey
    [1.000, 0.753, 0.000], // gold
    [0.357, 0.608, 0.835], // light blue
    [0.439, 0.678, 0.278], // green
    [0.498, 0.310, 0.612], // purple
    [0.749, 0.349, 0.357], // brick
    [0.388, 0.706, 0.804], // teal
    [0.918, 0.682, 0.220], // amber
];

/// A near-black for axis lines and labels.
pub(crate) const AXIS_RGB: [f64; 3] = [0.20, 0.20, 0.20];
/// A light grey for the plot grid lines.
pub(crate) const GRID_RGB: [f64; 3] = [0.80, 0.80, 0.80];

/// The palette colour for series index `i`.
pub(crate) fn series_color(i: usize) -> [f64; 3] {
    PALETTE[i % PALETTE.len()]
}

// ───────────────────────────── parsed chart model ─────────────────────────────

/// The kind of plot detected in a `c:plotArea`, or chosen by a from-cells
/// importer (e.g. the legacy BIFF reader) via [`chart_from_cells`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ChartKind {
    /// `c:barChart` with `c:barDir` = `col` (vertical columns).
    Column,
    /// `c:barChart` with `c:barDir` = `bar` (horizontal bars).
    Bar,
    #[default]
    /// `c:lineChart`.
    Line,
    /// `c:pieChart` / `c:doughnutChart` (doughnut sets `inner > 0`).
    Pie,
    /// `c:ofPieChart` — pie-of-pie / bar-of-pie (rendered by `chart_ofpie`).
    OfPie,
    /// `c:stockChart` — HLC / OHLC candlesticks (rendered by `chart_stock`).
    Stock,
    /// Excel's Volume-HLC / Volume-OHLC: a single-series `c:barChart` (the
    /// volume columns) combined with a 3/4-series `c:stockChart` in the same
    /// plotArea — rendered by `chart_stock` as two panes (price over volume).
    StockVolume,
    /// `c:bar3DChart` — 3D bars (rendered by `chart_3d`). Both directions
    /// (`barDir=col` and `barDir=bar`) render natively, in every `c:shape`.
    Bar3D,
    /// `c:line3DChart` — per-series line planes in depth (by `chart_3d`).
    Line3D,
    /// `c:area3DChart` — per-series area planes in depth (by `chart_3d`).
    Area3D,
    /// `c:pie3DChart` — extruded pie (rendered by `chart_3d`).
    Pie3D,
    /// `c:areaChart`.
    Area,
    /// `c:scatterChart`.
    Scatter,
    /// `c:radarChart`.
    Radar,
    /// `c:radarChart` with `c:radarStyle val="filled"` (BIFF `RadarArea`):
    /// same radar scaffold, but the series polygons are filled.
    RadarArea,
    /// `c:surfaceChart` (wireframe default) / `c:surface3DChart` (filled) —
    /// rendered by `chart_surface` as a projected Z-mesh; an empty or
    /// single-point matrix keeps the named fallback.
    Surface,
    /// A plot element this engine does not know (`sunburstChart`, 3D
    /// variants, future types): never silently rendered as another type —
    /// the visible fallback names the element ([`Chart::unsupported_tag`]).
    Unsupported,
    /// Several DIFFERENT recognized plot groups in one chart (a combination
    /// chart): never fused into the first type — the visible fallback says
    /// so. (BIFF combinations are handled separately in `ole_xls`.)
    Combination,
    /// `c:bubbleChart` — a scatter layout with per-point size values.
    Bubble,
}

/// Grouping of a bar/area chart (`c:grouping`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Grouping {
    #[default]
    Clustered,
    Stacked,
    /// `percentStacked` — treated like stacked but normalised per category.
    PercentStacked,
}

/// Which pieces a data label shows (`c:showVal` & friends inside a
/// `c:dLbls` group or a per-point `c:dLbl`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct LabelFlags {
    /// `c:showLegendKey` — the series colour swatch beside the label.
    show_legend_key: bool,
    /// `c:showVal` — the point's numeric value.
    show_val: bool,
    /// `c:showCatName` — the point's category text.
    show_cat_name: bool,
    /// `c:showSerName` — the series display name.
    show_ser_name: bool,
    /// `c:showPercent` — the point's share of the series total (pies).
    show_percent: bool,
    /// `c:showBubbleSize` — the point's bubble-size value.
    show_bubble_size: bool,
}

impl LabelFlags {
    /// Whether anything at all is shown.
    fn any(self) -> bool {
        self.show_val
            || self.show_cat_name
            || self.show_ser_name
            || self.show_percent
            || self.show_bubble_size
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DataLabelPosition {
    Center,
    BestFit,
    Left,
    Right,
    Top,
    Bottom,
    InsideEnd,
    InsideBase,
    OutsideEnd,
}

/// One per-point `c:dLbl` override inside a `c:dLbls` group.
#[derive(Debug, Clone, Default)]
struct PointLabel {
    /// `c:delete val="1"` — this point's label is suppressed.
    deleted: bool,
    /// Point-level show flags; only meaningful when [`Self::has_flags`].
    flags: LabelFlags,
    /// Whether the `c:dLbl` stated its own show flags (else the group's apply).
    has_flags: bool,
    /// Point-level `c:numFmt@formatCode`, if any.
    format: Option<String>,
    /// Point-level `c:separator`, if any.
    separator: Option<String>,
    /// Point-level `c:dLblPos`, if supported for the chart type.
    position: Option<DataLabelPosition>,
}

/// Data-label settings from one `c:dLbls` group (series- or chart-group-level).
/// Absent `c:dLbls` ⇒ **no** labels, matching Office's default.
#[derive(Debug, Clone, Default)]
struct DataLabels {
    /// Group-level `c:delete val="1"` — labels explicitly off for the group.
    deleted: bool,
    /// Group-level show flags (the default for every point).
    flags: LabelFlags,
    /// Group-level `c:numFmt@formatCode`, if any.
    format: Option<String>,
    /// Group-level `c:separator` used between label parts.
    separator: Option<String>,
    /// Group-level `c:dLblPos`, if supported for the chart type.
    position: Option<DataLabelPosition>,
    /// Group-level `c:showLeaderLines` for outside pie labels.
    leader_lines: bool,
    /// Per-point `c:dLbl` overrides keyed by their `c:idx@val`.
    points: std::collections::BTreeMap<usize, PointLabel>,
}

/// One data series.
#[derive(Debug, Clone, Default)]
pub(crate) struct Series {
    /// Series display name (`c:tx`), if any.
    pub(crate) name: String,
    /// Category labels (`c:cat`) — may be empty (then indices are used).
    pub(crate) categories: Vec<String>,
    /// Y / value numbers (`c:val` or, for scatter, `c:yVal`).
    pub(crate) values: Vec<f64>,
    /// X numbers for a scatter series (`c:xVal`); empty for non-scatter.
    x_values: Vec<f64>,
    /// Bubble size values (`c:bubbleSize`); empty for non-bubble charts.
    sizes: Vec<f64>,
    /// The series' own `c:dLbls` data-label settings, if present.
    labels: Option<DataLabels>,
    /// The plot group this series belongs to in a combination chart
    /// (`c:barChart` → [`ChartKind::Column`]/[`ChartKind::Bar`],
    /// `c:lineChart` → [`ChartKind::Line`]); `None` for single-type charts
    /// and for from-cells construction (the chart-level `kind` applies).
    combo_kind: Option<ChartKind>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TickMark {
    In,
    Out,
    Cross,
}

/// The fully-parsed chart.
#[derive(Debug, Clone, Default)]
pub(crate) struct Chart {
    pub(crate) kind: ChartKind,
    pub(crate) grouping: Grouping,
    /// Doughnut inner-radius fraction (`0.0` = a solid pie).
    inner_fraction: f64,
    pub(crate) series: Vec<Series>,
    /// Optional chart title text.
    title: String,
    /// Whether a `c:legend` element was present.
    has_legend: bool,
    /// Category-axis title text, if any.
    cat_axis_title: String,
    cat_axis_count: usize,
    cat_axis_deleted: bool,
    cat_axis_label_skip: Option<usize>,
    cat_axis_label_offset: Option<u16>,
    cat_axis_tick_mark_skip: Option<usize>,
    cat_axis_major_tick_mark: Option<TickMark>,
    cat_axis_tick_labels_hidden: bool,
    /// Value-axis title text, if any.
    pub(crate) val_axis_title: String,
    /// Explicit 2D bar value-axis bounds from `c:valAx/c:scaling`.
    value_axis_min: Option<f64>,
    value_axis_max: Option<f64>,
    value_axis_scaling_invalid: bool,
    value_axis_count: usize,
    value_axis_deleted: bool,
    value_axis_tick_labels_hidden: bool,
    value_axis_major_tick_mark: Option<TickMark>,
    value_axis_major_unit: Option<f64>,
    /// Chart-group-level `c:dLbls` (the default for series without their own).
    default_labels: Option<DataLabels>,
    /// `c:sizeRepresents` — `true` when the file maps bubble size to *width*
    /// (diameter) rather than the default area: the radius then grows
    /// linearly with the size ratio instead of its square root.
    size_is_width: bool,
    /// `c:bubbleScale` percentage (`None` = the default 100) — a diameter
    /// factor applied to every bubble, clamped to the spec range 0–300.
    bubble_scale_pct: Option<f64>,
    /// `c:ofPieType` of an of-pie chart (`None` = the schema default `pie`).
    pub(crate) of_pie_type: Option<super::chart_ofpie::OfPieKind>,
    /// `c:splitType` of an of-pie chart (`None` = the schema default `auto`).
    pub(crate) split_type: Option<super::chart_ofpie::SplitType>,
    /// `c:splitPos` of an of-pie chart (`None` = the Excel default: 3 points).
    pub(crate) split_pos: Option<f64>,
    /// `c:secondPieSize` percentage of an of-pie chart (`None` = 75).
    pub(crate) second_pie_size: Option<f64>,
    /// `c:custSplit/c:secondPiePt@idx` point indices of an of-pie chart.
    pub(crate) cust_split: Vec<usize>,
    /// Presence of `c:serLines` (connectors between the two of-pie plots).
    pub(crate) has_ser_lines: bool,
    /// Presence of `c:hiLowLines` (stock charts).
    pub(crate) has_hi_low_lines: bool,
    /// Presence of `c:upDownBars` (OHLC candle bodies).
    pub(crate) has_up_down_bars: bool,
    /// Presence of `c:dropLines` (stock charts).
    pub(crate) has_drop_lines: bool,
    /// `c:gapWidth` of a stock chart (`None` = the Excel default 150 %).
    pub(crate) gap_width_pct: Option<f64>,
    /// `c:view3D` camera settings of a 3D chart (`None` = the OOXML defaults).
    pub(crate) view3d: Option<super::chart_3d::View3D>,
    /// `c:shape` of a `c:bar3DChart` (`None` = the schema default `box`).
    pub(crate) bar3d_shape: Option<super::chart_3d::Bar3DShape>,
    /// `c:barDir` of a `c:bar3DChart` (`None` = the schema default `col`).
    pub(crate) bar3d_dir: Option<super::chart_3d::Bar3DDir>,
    /// `c:gapDepth` percentage of a 3D chart (`None` = the default 150).
    pub(crate) gap_depth_pct: Option<f64>,
    /// `c:overlap` percentage of a `c:bar3DChart` (`None` = the schema default).
    pub(crate) overlap_pct: Option<f64>,
    /// `c:firstSliceAng` of a `c:pie3DChart`, in degrees (`None` = 0).
    pub(crate) first_slice_ang: Option<f64>,
    /// Filled vs wireframe surface: `true` for `c:surface3DChart`, `false`
    /// for `c:surfaceChart`; `c:wireframe` overrides (`val="1"` ⇒ wireframe).
    pub(crate) surface_filled: bool,
    /// The local name of an unrecognized `*Chart` plot element
    /// (`ofPieChart`, `bar3DChart`, …), carried into the fallback signal when
    /// `kind` is [`ChartKind::Unsupported`].
    unsupported_tag: Option<String>,
}

impl Chart {
    /// Category labels for the chart: the longest series' categories, falling back
    /// to `1..=n` strings when none are cached.
    pub(crate) fn categories(&self) -> Vec<String> {
        let cats = self
            .series
            .iter()
            .map(|s| &s.categories)
            .max_by_key(|c| c.len())
            .cloned()
            .unwrap_or_default();
        if !cats.is_empty() {
            return cats;
        }
        let n = self
            .series
            .iter()
            .map(|s| s.values.len())
            .max()
            .unwrap_or(0);
        (1..=n).map(|i| i.to_string()).collect()
    }

    /// Number of category slots.
    pub(crate) fn cat_count(&self) -> usize {
        self.series
            .iter()
            .map(|s| s.values.len())
            .max()
            .unwrap_or(0)
    }

    /// The effective data-label settings for point `idx` of series `si`: the
    /// series' own `c:dLbls` (falling back to the chart-group default), then
    /// any matching per-point `c:dLbl` override. `None` ⇒ no label for that
    /// point — which is also the Office default when no `c:dLbls` exists.
    fn point_label(
        &self,
        si: usize,
        idx: usize,
    ) -> Option<(LabelFlags, Option<&str>, &str, Option<DataLabelPosition>)> {
        let base = self
            .series
            .get(si)
            .and_then(|s| s.labels.as_ref())
            .or(self.default_labels.as_ref())?;
        if base.deleted {
            return None;
        }
        let mut flags = base.flags;
        let mut format = base.format.as_deref();
        let mut separator = base.separator.as_deref().unwrap_or(", ");
        let mut position = base.position;
        if let Some(p) = base.points.get(&idx) {
            if p.deleted {
                return None;
            }
            if p.has_flags {
                flags = p.flags;
            }
            if let Some(f) = p.format.as_deref() {
                format = Some(f);
            }
            if let Some(s) = p.separator.as_deref() {
                separator = s;
            }
            if p.position.is_some() {
                position = p.position;
            }
        }
        flags.any().then_some((flags, format, separator, position))
    }
}

// ──────────────────────────────── public API ─────────────────────────────────

/// Parse a DrawingML `c:chartSpace` document and lower it to model blocks: a
/// **native vector rendering** of the chart (axes, plotted series, legend) as a
/// group of [`Shape`](crate::model::Shape)/text blocks, followed by a
/// [`Table`](crate::model::Table) of the underlying numbers. Returns `Vec::new()`
/// when nothing parses (no series, malformed XML).
pub fn parse_chart(chart_xml: &str) -> Vec<Block> {
    chart_blocks(parse_chart_xml(chart_xml))
}

/// The chart-reference resolver signature (see [`parse_chart_with_resolver`]):
/// a `c:f` formula in, the referenced typed cells (row-major) out, or `None`.
type ChartRefResolver<'a> = dyn FnMut(&str) -> Option<Vec<crate::model::CellValue>> + 'a;

/// [`parse_chart`] plus a bounded reference resolver: each series field's
/// `c:f` formula is captured while parsing, and when the field's cache is
/// absent or empty at the field's close, the formula is handed to `resolver`,
/// which returns the referenced typed cells in row-major order (or `None` —
/// external links, invalid formulas, non-numeric content: nothing is
/// invented). Caches keep absolute priority: the resolver only fires for
/// fields with no cached values. Used by the XLSX importer; the plain
/// [`parse_chart`] path (PPTX) is unchanged.
pub(crate) fn parse_chart_with_resolver(
    chart_xml: &str,
    resolver: &mut ChartRefResolver,
) -> Vec<Block> {
    chart_blocks(parse_chart_xml_inner(chart_xml, Some(resolver)))
}

pub(crate) fn column_chart_from_cells(
    title: String,
    categories: Vec<String>,
    series: Vec<(String, Vec<f64>)>,
) -> Vec<Block> {
    chart_from_cells(ChartKind::Column, title, categories, series)
}

/// Construct and render a chart of any supported `kind` from plain cell data —
/// categories plus named series of values — the from-cells counterpart of
/// [`parse_chart`], used by legacy (BIFF) importers that read cell ranges
/// rather than DrawingML. Scatter series fall back to index X positions (this
/// input carries no `xVal`; see [`chart_from_cells_xy`] when it does); pies
/// render their first series, as usual.
pub(crate) fn chart_from_cells(
    kind: ChartKind,
    title: String,
    categories: Vec<String>,
    series: Vec<(String, Vec<f64>)>,
) -> Vec<Block> {
    chart_from_cells_xy(
        kind,
        title,
        categories,
        series
            .into_iter()
            .map(|(name, values)| (name, values, Vec::new()))
            .collect(),
    )
}

/// [`chart_from_cells`] with explicit per-series X values (scatter `xVal`):
/// each series is `(name, values, x_values)`; an empty `x_values` keeps the
/// index-1..n fallback. Renderers other than scatter ignore the X values, so
/// the shared structure stays safe for line/area/etc.
pub(crate) fn chart_from_cells_xy(
    kind: ChartKind,
    title: String,
    categories: Vec<String>,
    series: Vec<(String, Vec<f64>, Vec<f64>)>,
) -> Vec<Block> {
    chart_from_cells_xyz(
        kind,
        title,
        categories,
        series
            .into_iter()
            .map(|(name, values, x_values)| CellSeries {
                name,
                values,
                x_values,
                ..CellSeries::default()
            })
            .collect(),
    )
}

/// A from-cells chart series: its name, values (Y), explicit X values
/// (scatter/bubble; empty ⇒ the index-1..n fallback) and bubble sizes (bubble
/// charts only; empty/invalid sizes stay undrawn rather than invented).
#[derive(Default)]
pub(crate) struct CellSeries {
    pub name: String,
    pub values: Vec<f64>,
    pub x_values: Vec<f64>,
    pub sizes: Vec<f64>,
}

/// Construct and render a **surface** chart from plain cell data — the BIFF
/// counterpart of the OOXML surface path: each series is one depth row of
/// the Z mesh, `filled` is the SURF record's `fFillSurface`, `view` the
/// camera from the `3D` record (absent ⇒ the OOXML defaults). The accessible
/// data table is emitted as usual.
pub(crate) fn surface_chart_from_cells(
    title: String,
    categories: Vec<String>,
    series: Vec<(String, Vec<f64>)>,
    filled: bool,
    view: Option<super::chart_3d::View3D>,
) -> Vec<Block> {
    let chart = Chart {
        kind: ChartKind::Surface,
        title,
        surface_filled: filled,
        view3d: view,
        series: series
            .into_iter()
            .map(|(name, values)| Series {
                name,
                categories: categories.clone(),
                values,
                ..Series::default()
            })
            .collect(),
        ..Chart::default()
    };
    chart_blocks(chart)
}

/// Construct and render a **3D bar** chart from plain cell data — the BIFF
/// counterpart of the OOXML `c:bar3DChart` path: a Bar/Column group whose
/// substream carries a `3D` record. `view` is the camera from that record
/// (`None` ⇒ the OOXML defaults), `shape` the group shape from the first
/// `Chart3DBarShape` record (`box` when absent or invalid), `direction`
/// the Bar record's `fTranspose`, and `grouping`/`gap_width_pct`/
/// `overlap_pct` the Bar record's `fStacked`/`f100`/`pcGap`/`pcOverlap`
/// transposed onto their OOXML counterparts. The accessible data table is
/// emitted as usual.
#[allow(clippy::too_many_arguments)]
pub(crate) fn bar3d_chart_from_cells(
    title: String,
    categories: Vec<String>,
    series: Vec<(String, Vec<f64>)>,
    view: Option<super::chart_3d::View3D>,
    shape: super::chart_3d::Bar3DShape,
    direction: super::chart_3d::Bar3DDir,
    grouping: Grouping,
    gap_width_pct: Option<f64>,
    overlap_pct: Option<f64>,
) -> Vec<Block> {
    let chart = Chart {
        kind: ChartKind::Bar3D,
        title,
        view3d: view,
        bar3d_shape: Some(shape),
        bar3d_dir: Some(direction),
        grouping,
        gap_width_pct,
        overlap_pct,
        series: series
            .into_iter()
            .map(|(name, values)| Series {
                name,
                categories: categories.clone(),
                values,
                ..Series::default()
            })
            .collect(),
        ..Chart::default()
    };
    chart_blocks(chart)
}

/// [`chart_from_cells_xy`] with per-series bubble sizes (used by bubble
/// charts), as [`CellSeries`] records.
pub(crate) fn chart_from_cells_xyz(
    kind: ChartKind,
    title: String,
    categories: Vec<String>,
    series: Vec<CellSeries>,
) -> Vec<Block> {
    let chart = Chart {
        kind,
        title,
        series: series
            .into_iter()
            .map(|s| Series {
                name: s.name,
                categories: categories.clone(),
                values: s.values,
                x_values: s.x_values,
                sizes: s.sizes,
                ..Series::default()
            })
            .collect(),
        ..Chart::default()
    };
    chart_blocks(chart)
}

fn chart_blocks(chart: Chart) -> Vec<Block> {
    if chart.series.is_empty() || chart.cat_count() == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    render_chart(&chart, &mut out);
    if let Some(table) = chart_data_table(&chart) {
        out.push(table_block(table));
    }
    out
}

/// Parse a SmartArt diagram **data model** (`dgm:dataModel`) into a nested bullet
/// [`List`](crate::model::List) reflecting the point hierarchy (depth from the
/// `dgm:cxnLst` parent/child connections). When `drawing_xml` (the laid-out
/// `dsp:drawing` part) is given, its `dsp:sp` shapes + text are **also** lowered
/// to [`Shape`](crate::model::Shape)/text blocks so the visual survives. Returns
/// whatever parsed (possibly empty) — never panics.
pub fn parse_smartart(data_xml: &str, drawing_xml: Option<&str>) -> Vec<Block> {
    let mut out = Vec::new();
    if let Some(list) = smartart_list(data_xml) {
        out.push(Block {
            kind: BlockKind::List(list),
            ..Block::default()
        });
    }
    if let Some(dxml) = drawing_xml {
        smartart_drawing_shapes(dxml, &mut out);
    }
    out
}

// ───────────────────────────────── XML reader ─────────────────────────────────
//
// A minimal, self-contained streaming XML tokenizer (this module must not reach
// into `office_import.rs`'s private parser). Handles start/end/self-closing tags,
// attributes, text, and skips comments / PIs / declarations / CDATA framing.

/// An XML token.
#[derive(Debug, Clone)]
enum Tok {
    /// `<name …>` — `(name, attrs, self_closing)`.
    Open(String, Vec<(String, String)>, bool),
    /// `</name>`.
    Close(String),
    /// Character data between tags (entity-decoded).
    Text(String),
}

/// A tiny pull parser over an XML string.
struct Xml<'a> {
    src: &'a str,
    b: &'a [u8],
    i: usize,
}

impl<'a> Xml<'a> {
    fn new(src: &'a str) -> Xml<'a> {
        Xml {
            src,
            b: src.as_bytes(),
            i: 0,
        }
    }

    fn next(&mut self) -> Option<Tok> {
        if self.i >= self.b.len() {
            return None;
        }
        if self.b[self.i] == b'<' {
            // Comment.
            if self.src[self.i..].starts_with("<!--") {
                self.i = self.src[self.i..]
                    .find("-->")
                    .map(|j| self.i + j + 3)
                    .unwrap_or(self.b.len());
                return self.next();
            }
            // CDATA — surface its contents as text.
            if self.src[self.i..].starts_with("<![CDATA[") {
                let start = self.i + 9;
                let end = self.src[start..]
                    .find("]]>")
                    .map(|j| start + j)
                    .unwrap_or(self.b.len());
                let text = self.src[start..end].to_string();
                self.i = (end + 3).min(self.b.len());
                if text.is_empty() {
                    return self.next();
                }
                return Some(Tok::Text(text));
            }
            // Declaration / PI / doctype.
            if matches!(self.b.get(self.i + 1), Some(b'!') | Some(b'?')) {
                self.i = self.src[self.i..]
                    .find('>')
                    .map(|j| self.i + j + 1)
                    .unwrap_or(self.b.len());
                return self.next();
            }
            // End tag.
            if self.b.get(self.i + 1) == Some(&b'/') {
                let end = self.src[self.i..]
                    .find('>')
                    .map(|j| self.i + j)
                    .unwrap_or(self.b.len());
                let name = self.src[self.i + 2..end].trim().to_string();
                self.i = (end + 1).min(self.b.len());
                return Some(Tok::Close(name));
            }
            // Start tag.
            let end = match self.src[self.i..].find('>') {
                Some(j) => self.i + j,
                None => {
                    self.i = self.b.len();
                    return None;
                }
            };
            let raw = &self.src[self.i + 1..end];
            self.i = end + 1;
            let self_closing = raw.trim_end().ends_with('/');
            let raw = raw.trim_end().trim_end_matches('/');
            let (name, attrs) = parse_start(raw);
            if name.is_empty() {
                return self.next();
            }
            Some(Tok::Open(name, attrs, self_closing))
        } else {
            let end = self.src[self.i..]
                .find('<')
                .map(|j| self.i + j)
                .unwrap_or(self.b.len());
            let text = unescape(&self.src[self.i..end]);
            self.i = end;
            if text.is_empty() {
                return self.next();
            }
            Some(Tok::Text(text))
        }
    }
}

/// Split a start-tag body into `(name, attrs)`.
fn parse_start(raw: &str) -> (String, Vec<(String, String)>) {
    let raw = raw.trim();
    let mut name_end = raw.len();
    for (i, c) in raw.char_indices() {
        if c.is_whitespace() {
            name_end = i;
            break;
        }
    }
    let name = raw[..name_end].to_string();
    let mut attrs = Vec::new();
    let b = raw.as_bytes();
    let mut i = name_end;
    while i < b.len() {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        let ns = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'=' {
            i += 1;
        }
        let an = raw[ns..i].to_string();
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut av = String::new();
        if i < b.len() && b[i] == b'=' {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
                let q = b[i];
                i += 1;
                let vs = i;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                av = unescape(&raw[vs..i.min(raw.len())]);
                i = (i + 1).min(b.len());
            } else {
                let vs = i;
                while i < b.len() && !b[i].is_ascii_whitespace() {
                    i += 1;
                }
                av = unescape(&raw[vs..i]);
            }
        }
        if !an.is_empty() {
            attrs.push((an, av));
        }
    }
    (name, attrs)
}

/// The local name of a namespaced tag (`c:barChart` → `barChart`).
fn local(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

/// Look up an attribute by local name (namespace prefix ignored).
fn attr<'b>(attrs: &'b [(String, String)], name: &str) -> Option<&'b str> {
    attrs
        .iter()
        .find(|(k, _)| local(k).eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Decode the five predefined XML entities plus numeric (`&#NN;` / `&#xHH;`)
/// references. Self-contained so the module has no cross-file coupling.
fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        if let Some(semi) = tail.find(';') {
            let ent = &tail[1..semi];
            let decoded = match ent {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                    u32::from_str_radix(&ent[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if ent.starts_with('#') => ent[1..].parse::<u32>().ok().and_then(char::from_u32),
                _ => None,
            };
            match decoded {
                Some(c) => {
                    out.push(c);
                    rest = &tail[semi + 1..];
                }
                None => {
                    out.push('&');
                    rest = &tail[1..];
                }
            }
        } else {
            out.push('&');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}

// ─────────────────────────────── chart XML → model ────────────────────────────

/// Walk a `c:chartSpace` and build the [`Chart`]. Tolerant: unknown elements are
/// ignored, and a partial document yields a partial chart.
/// Which field of a series the current reference/cache feeds.
#[derive(PartialEq, Clone, Copy)]
enum Field {
    None,
    SerTx,
    Cat,
    Val,
    YVal,
    XVal,
    Size,
}

/// Typed cells as chart field text (categories, series name).
fn resolved_text(cells: &[crate::model::CellValue]) -> Vec<String> {
    cells
        .iter()
        .map(|c| match c {
            crate::model::CellValue::Text(t) => t.clone(),
            crate::model::CellValue::Number(n) => fmt_num(*n),
            crate::model::CellValue::Bool(b) => b.to_string(),
            crate::model::CellValue::Empty => String::new(),
        })
        .collect()
}

/// Typed cells as chart numbers: only real `Number` cells convert (an empty
/// cell reads as 0, Excel's gap convention); any non-numeric content fails
/// the whole field — nothing is invented from text or errors.
fn resolved_numbers(cells: &[crate::model::CellValue]) -> Option<Vec<f64>> {
    let mut out = Vec::with_capacity(cells.len());
    for c in cells {
        match c {
            crate::model::CellValue::Number(n) => out.push(*n),
            crate::model::CellValue::Empty => out.push(0.0),
            _ => return None,
        }
    }
    Some(out)
}

/// Apply resolver-returned cells to the matching series field.
fn apply_resolved_cells(ser: &mut Series, field: Field, cells: &[crate::model::CellValue]) {
    match field {
        Field::SerTx => {
            ser.name = resolved_text(cells)
                .into_iter()
                .find(|t| !t.is_empty())
                .unwrap_or_default();
        }
        Field::Cat => ser.categories = resolved_text(cells),
        Field::Val | Field::YVal => {
            if let Some(v) = resolved_numbers(cells) {
                ser.values = v;
            }
        }
        Field::XVal => {
            if let Some(v) = resolved_numbers(cells) {
                ser.x_values = v;
            }
        }
        Field::Size => {
            if let Some(v) = resolved_numbers(cells) {
                ser.sizes = v;
            }
        }
        Field::None => {}
    }
}

/// The [`ChartKind`] for a `*Chart` plot element's local name, or `None` for
/// elements this engine does not know (`sunburstChart`, future types).
fn known_plot_kind(ln: &str) -> Option<ChartKind> {
    Some(match ln {
        "barChart" => ChartKind::Column,
        "lineChart" => ChartKind::Line,
        "pieChart" | "doughnutChart" => ChartKind::Pie,
        "ofPieChart" => ChartKind::OfPie,
        "stockChart" => ChartKind::Stock,
        "areaChart" => ChartKind::Area,
        "scatterChart" => ChartKind::Scatter,
        "bubbleChart" => ChartKind::Bubble,
        "radarChart" => ChartKind::Radar,
        "bar3DChart" => ChartKind::Bar3D,
        "line3DChart" => ChartKind::Line3D,
        "area3DChart" => ChartKind::Area3D,
        "pie3DChart" => ChartKind::Pie3D,
        "surfaceChart" | "surface3DChart" => ChartKind::Surface,
        _ => return None,
    })
}

fn cached_number(raw: &str) -> f64 {
    raw.parse::<f64>().unwrap_or(0.0)
}

fn parse_chart_xml(xml: &str) -> Chart {
    parse_chart_xml_inner(xml, None)
}

fn parse_chart_xml_inner(xml: &str, mut resolver: Option<&mut ChartRefResolver>) -> Chart {
    let mut chart = Chart::default();
    let mut x = Xml::new(xml);

    // Streaming context. `first_plot` is the first *recognized* plot-type
    // element seen; `current_plot` is the plot group currently open (its
    // kind is recorded onto every series closed inside it, for combination
    // charts). An unrecognized `*Chart` element marks the chart Unsupported.
    let mut first_plot: Option<ChartKind> = None;
    let mut current_plot: Option<ChartKind> = None;

    // Title accumulation (`c:title` … `a:t` text). We only keep the chart title,
    // and axis titles, distinguished by which container we are inside.
    #[derive(PartialEq, Clone, Copy)]
    enum TitleScope {
        None,
        Chart,
        CatAxis,
        ValAxis,
    }
    let mut title_scope = TitleScope::None;
    let mut in_title = false; // inside any `c:title`
    let mut title_buf = String::new();

    // Axis discrimination: we are inside a `c:catAx` or `c:valAx` block.
    let mut axis_scope = TitleScope::None;

    // Series accumulation.
    let mut in_ser = false;
    let mut ser = Series::default();
    let mut field = Field::None;
    // `c:tx` may wrap a `c:strRef/c:v` (series name) — track to avoid treating its
    // inner `c:v` as a value.
    let mut depth_in_v = false;
    let mut v_buf = String::new();
    // The current field's `c:f` formula text, captured for the resolver path:
    // used only when the field ends with no cached values.
    let mut in_formula = false;
    let mut formula_buf = String::new();
    let mut field_formula = String::new();
    // Number of strRef/numRef nesting for the current field (so a stray `c:v`
    // outside cat/val isn't captured).

    // Data-label (`c:dLbls`) accumulation: the group being read, plus a
    // per-point `c:dLbl` override in progress inside it.
    let mut in_dlbls = false;
    let mut dlbls = DataLabels::default();
    let mut in_dlbl = false;
    let mut dlbl = PointLabel::default();
    let mut dlbl_idx: Option<usize> = None;
    let mut in_separator = false;
    let mut separator_buf = String::new();

    // Inside a chart-level `c:view3D` element (3D camera settings).
    let mut in_view3d = false;

    while let Some(tok) = x.next() {
        match tok {
            Tok::Open(name, attrs, sc) => {
                let ln = local(&name);
                match ln {
                    // Plot type — any `*Chart` element: the first recognized
                    // type sets the chart-level kind; each group also records
                    // its own kind onto its series (combination charts). An
                    // unknown element marks the whole chart Unsupported.
                    _ if ln.ends_with("Chart") => {
                        if let Some(kind) = known_plot_kind(ln) {
                            current_plot = Some(kind);
                            if first_plot.is_none() && chart.kind != ChartKind::Unsupported {
                                first_plot = Some(kind);
                                chart.kind = kind;
                                if ln == "doughnutChart" {
                                    chart.inner_fraction = 0.5;
                                }
                                if ln == "surface3DChart" {
                                    chart.surface_filled = true;
                                }
                            }
                        } else {
                            // An unknown plot element anywhere: the chart is
                            // not understood well enough to render any of it.
                            chart.kind = ChartKind::Unsupported;
                            if chart.unsupported_tag.is_none() {
                                chart.unsupported_tag = Some(ln.to_string());
                            }
                        }
                    }
                    // `c:bubble3D` is accepted and ignored: the bubble
                    // renderer is 2D-only (the genuine 3D chart types —
                    // bar/line/area/pie 3D — have their own perspective
                    // renderer in `chart_3d`; a bubble's "3D" flag is styling
                    // only, so positions and sizes stay true).
                    "sizeRepresents" => {
                        if let Some(v) = attr(&attrs, "val") {
                            chart.size_is_width = v.eq_ignore_ascii_case("w");
                        }
                    }
                    "bubbleScale" => {
                        chart.bubble_scale_pct =
                            attr(&attrs, "val").and_then(|v| v.parse::<f64>().ok());
                    }
                    // `c:radarStyle val="filled"` upgrades the radar to a
                    // filled RadarArea; "standard"/"marker" keep plain Radar.
                    "radarStyle" => {
                        if chart.kind == ChartKind::Radar
                            && attr(&attrs, "val").is_some_and(|v| v.eq_ignore_ascii_case("filled"))
                        {
                            chart.kind = ChartKind::RadarArea;
                        }
                    }
                    "barDir" => {
                        if current_plot == Some(ChartKind::Bar3D) {
                            // Both directions render natively; an unrecognized
                            // value keeps the schema default `col`.
                            chart.bar3d_dir = Some(
                                if attr(&attrs, "val")
                                    .is_some_and(|v| v.eq_ignore_ascii_case("bar"))
                                {
                                    super::chart_3d::Bar3DDir::Bar
                                } else {
                                    super::chart_3d::Bar3DDir::Col
                                },
                            );
                        } else if let Some(v) = attr(&attrs, "val") {
                            let bar_kind = if v.eq_ignore_ascii_case("bar") {
                                ChartKind::Bar
                            } else {
                                ChartKind::Column
                            };
                            chart.kind = bar_kind;
                            // The current group is a barChart: its series
                            // inherit the direction too.
                            if matches!(current_plot, Some(ChartKind::Column | ChartKind::Bar)) {
                                current_plot = Some(bar_kind);
                            }
                        }
                    }
                    "grouping" => {
                        if let Some(v) = attr(&attrs, "val") {
                            chart.grouping = match v {
                                "stacked" => Grouping::Stacked,
                                "percentStacked" => Grouping::PercentStacked,
                                _ => Grouping::Clustered,
                            };
                        }
                    }
                    "holeSize" => {
                        if let Some(v) = attr(&attrs, "val")
                            .and_then(|s| s.parse::<f64>().ok())
                            .filter(|v| v.is_finite())
                        {
                            chart.inner_fraction = (v / 100.0).clamp(0.0, 0.95);
                        }
                    }
                    // ── of-pie group settings (`c:ofPieChart`) ─────────────
                    "ofPieType" => {
                        if current_plot == Some(ChartKind::OfPie) {
                            chart.of_pie_type = Some(match attr(&attrs, "val") {
                                Some(v) if v.eq_ignore_ascii_case("bar") => {
                                    super::chart_ofpie::OfPieKind::Bar
                                }
                                _ => super::chart_ofpie::OfPieKind::Pie,
                            });
                        }
                    }
                    "splitType" => {
                        if current_plot == Some(ChartKind::OfPie) {
                            chart.split_type = attr(&attrs, "val").map(|v| match v {
                                "cust" => super::chart_ofpie::SplitType::Cust,
                                "percent" => super::chart_ofpie::SplitType::Percent,
                                "pos" => super::chart_ofpie::SplitType::Pos,
                                "val" => super::chart_ofpie::SplitType::Val,
                                _ => super::chart_ofpie::SplitType::Auto,
                            });
                        }
                    }
                    "splitPos" => {
                        if current_plot == Some(ChartKind::OfPie) {
                            chart.split_pos = attr(&attrs, "val")
                                .and_then(|v| v.parse::<f64>().ok())
                                .filter(|v| v.is_finite());
                        }
                    }
                    "secondPieSize" => {
                        if current_plot == Some(ChartKind::OfPie) {
                            chart.second_pie_size = attr(&attrs, "val")
                                .and_then(|v| v.parse::<f64>().ok())
                                .filter(|v| v.is_finite());
                        }
                    }
                    "secondPiePt" => {
                        if current_plot == Some(ChartKind::OfPie) {
                            if let Some(i) =
                                attr(&attrs, "idx").and_then(|v| v.parse::<usize>().ok())
                            {
                                chart.cust_split.push(i);
                            }
                        }
                    }
                    // ── of-pie / stock group decorations ───────────────────
                    "serLines" => chart.has_ser_lines = true,
                    "hiLowLines" => chart.has_hi_low_lines = true,
                    "upDownBars" => chart.has_up_down_bars = true,
                    "dropLines" => chart.has_drop_lines = true,
                    // `c:gapWidth` is only honoured for stock and 3D bar
                    // charts (the 2D bar charts' own gapWidth stays ignored,
                    // as before).
                    "gapWidth" => {
                        if matches!(current_plot, Some(ChartKind::Stock | ChartKind::Bar3D)) {
                            chart.gap_width_pct = attr(&attrs, "val")
                                .and_then(|v| v.parse::<f64>().ok())
                                .filter(|v| v.is_finite());
                        }
                    }
                    // ── 3D group settings ──────────────────────────────────
                    "shape" => {
                        // `c:shape` is only meaningful inside a `c:bar3DChart`
                        // group (the name could collide with other elements).
                        if current_plot == Some(ChartKind::Bar3D) {
                            if let Some(v) = attr(&attrs, "val") {
                                use super::chart_3d::Bar3DShape;
                                chart.bar3d_shape = Some(match v {
                                    "cylinder" => Bar3DShape::Cylinder,
                                    "cone" => Bar3DShape::Cone,
                                    "coneToMax" => Bar3DShape::ConeToMax,
                                    "pyramid" => Bar3DShape::Pyramid,
                                    "pyramidToMax" => Bar3DShape::PyramidToMax,
                                    "box" => Bar3DShape::Box,
                                    // An unknown shape cannot be rendered
                                    // correctly: explicit named fallback.
                                    other => {
                                        chart.kind = ChartKind::Unsupported;
                                        chart.unsupported_tag =
                                            Some(format!("bar3DChart (shape={other})"));
                                        Bar3DShape::Box
                                    }
                                });
                            }
                        }
                    }
                    "gapDepth" => {
                        if matches!(
                            current_plot,
                            Some(ChartKind::Bar3D | ChartKind::Line3D | ChartKind::Area3D)
                        ) {
                            chart.gap_depth_pct = attr(&attrs, "val")
                                .and_then(|v| v.parse::<f64>().ok())
                                .filter(|v| v.is_finite());
                        }
                    }
                    "overlap" => {
                        if current_plot == Some(ChartKind::Bar3D) {
                            chart.overlap_pct =
                                attr(&attrs, "val").and_then(|v| v.parse::<f64>().ok());
                        }
                    }
                    "firstSliceAng" => {
                        if current_plot == Some(ChartKind::Pie3D) {
                            chart.first_slice_ang = attr(&attrs, "val")
                                .and_then(|v| v.parse::<f64>().ok())
                                .filter(|v| v.is_finite());
                        }
                    }
                    // `c:wireframe val="1"` forces a wireframe surface;
                    // `val="0"` forces the filled form (it overrides the
                    // surfaceChart/surface3DChart default).
                    "wireframe" => {
                        if current_plot == Some(ChartKind::Surface) {
                            chart.surface_filled = !xml_bool(attr(&attrs, "val"));
                        }
                    }
                    // `c:view3D` is a chart-level element (sibling of the plot
                    // area): parsed wherever it appears; its children carry
                    // the camera parameters.
                    "view3D" => {
                        chart
                            .view3d
                            .get_or_insert_with(super::chart_3d::View3D::default);
                        if !sc {
                            in_view3d = true;
                        }
                    }
                    "rotX" if in_view3d => {
                        if let (Some(view), Some(v)) = (
                            chart.view3d.as_mut(),
                            attr(&attrs, "val")
                                .and_then(|v| v.parse::<f64>().ok())
                                .filter(|v| v.is_finite()),
                        ) {
                            view.rot_x = v;
                        }
                    }
                    "rotY" if in_view3d => {
                        if let (Some(view), Some(v)) = (
                            chart.view3d.as_mut(),
                            attr(&attrs, "val")
                                .and_then(|v| v.parse::<f64>().ok())
                                .filter(|v| v.is_finite()),
                        ) {
                            view.rot_y = v;
                        }
                    }
                    "hPercent" if in_view3d => {
                        if let (Some(view), Some(v)) = (
                            chart.view3d.as_mut(),
                            attr(&attrs, "val")
                                .and_then(|v| v.parse::<f64>().ok())
                                .filter(|v| v.is_finite()),
                        ) {
                            view.h_percent = v;
                        }
                    }
                    "depthPercent" if in_view3d => {
                        if let (Some(view), Some(v)) = (
                            chart.view3d.as_mut(),
                            attr(&attrs, "val")
                                .and_then(|v| v.parse::<f64>().ok())
                                .filter(|v| v.is_finite()),
                        ) {
                            view.depth_percent = v;
                        }
                    }
                    "rAngAx" if in_view3d => {
                        if let Some(view) = chart.view3d.as_mut() {
                            view.r_ang_ax = xml_bool(attr(&attrs, "val"));
                        }
                    }
                    "perspective" if in_view3d => {
                        if let (Some(view), Some(v)) = (
                            chart.view3d.as_mut(),
                            attr(&attrs, "val")
                                .and_then(|v| v.parse::<f64>().ok())
                                .filter(|v| v.is_finite()),
                        ) {
                            view.perspective = v;
                        }
                    }
                    "legend" => chart.has_legend = true,
                    "min" if axis_scope == TitleScope::ValAxis => {
                        if let Some(raw) = attr(&attrs, "val") {
                            if let Some(value) = raw.parse::<f64>().ok().filter(|v| v.is_finite()) {
                                chart.value_axis_min = Some(value);
                            } else {
                                chart.value_axis_scaling_invalid = true;
                            }
                        } else {
                            chart.value_axis_scaling_invalid = true;
                        }
                    }
                    "max" if axis_scope == TitleScope::ValAxis => {
                        if let Some(raw) = attr(&attrs, "val") {
                            if let Some(value) = raw.parse::<f64>().ok().filter(|v| v.is_finite()) {
                                chart.value_axis_max = Some(value);
                            } else {
                                chart.value_axis_scaling_invalid = true;
                            }
                        } else {
                            chart.value_axis_scaling_invalid = true;
                        }
                    }
                    "tickLblPos" if axis_scope == TitleScope::CatAxis => {
                        chart.cat_axis_tick_labels_hidden =
                            attr(&attrs, "val").is_some_and(|value| value == "none");
                    }
                    "tickLblPos" if axis_scope == TitleScope::ValAxis => {
                        chart.value_axis_tick_labels_hidden =
                            attr(&attrs, "val").is_some_and(|value| value == "none");
                    }
                    "tickLblSkip" if axis_scope == TitleScope::CatAxis => {
                        chart.cat_axis_label_skip = attr(&attrs, "val")
                            .and_then(|value| value.parse::<usize>().ok())
                            .filter(|value| *value > 0);
                    }
                    "lblOffset" if axis_scope == TitleScope::CatAxis => {
                        chart.cat_axis_label_offset = attr(&attrs, "val")
                            .and_then(|value| value.parse::<u16>().ok())
                            .filter(|value| *value <= 1000);
                    }
                    "majorTickMark"
                        if matches!(axis_scope, TitleScope::CatAxis | TitleScope::ValAxis) =>
                    {
                        let mode = match attr(&attrs, "val") {
                            None => Some(TickMark::Out),
                            Some("in") => Some(TickMark::In),
                            Some("out") => Some(TickMark::Out),
                            Some("cross") => Some(TickMark::Cross),
                            _ => None,
                        };
                        match axis_scope {
                            TitleScope::CatAxis => chart.cat_axis_major_tick_mark = mode,
                            TitleScope::ValAxis => chart.value_axis_major_tick_mark = mode,
                            _ => unreachable!(),
                        }
                    }
                    "tickMarkSkip" if axis_scope == TitleScope::CatAxis => {
                        chart.cat_axis_tick_mark_skip = attr(&attrs, "val")
                            .and_then(|value| value.parse::<usize>().ok())
                            .filter(|value| *value > 0);
                    }
                    "delete" if axis_scope == TitleScope::CatAxis && !in_dlbls => {
                        chart.cat_axis_deleted = xml_bool(attr(&attrs, "val"));
                    }
                    "delete" if axis_scope == TitleScope::ValAxis && !in_dlbls => {
                        chart.value_axis_deleted = xml_bool(attr(&attrs, "val"));
                    }
                    "majorUnit" if axis_scope == TitleScope::ValAxis => {
                        chart.value_axis_major_unit = attr(&attrs, "val")
                            .and_then(|v| v.parse::<f64>().ok())
                            .filter(|v| v.is_finite() && *v > 0.0);
                    }
                    "catAx" if !sc => {
                        axis_scope = TitleScope::CatAxis;
                        chart.cat_axis_count = chart.cat_axis_count.saturating_add(1);
                    }
                    "valAx" if !sc => {
                        axis_scope = TitleScope::ValAxis;
                        chart.value_axis_count = chart.value_axis_count.saturating_add(1);
                    }
                    "title" if !sc => {
                        in_title = true;
                        title_buf.clear();
                        title_scope = match axis_scope {
                            TitleScope::CatAxis => TitleScope::CatAxis,
                            TitleScope::ValAxis => TitleScope::ValAxis,
                            _ => TitleScope::Chart,
                        };
                    }
                    "ser" if !sc => {
                        in_ser = true;
                        ser = Series::default();
                    }
                    // A `c:dLbl/c:tx` holds custom rich label text, not the
                    // series name — keep the SerTx capture out of `c:dLbls`.
                    "tx" if in_ser && !in_dlbls => {
                        field = Field::SerTx;
                        field_formula.clear();
                    }
                    "cat" if in_ser => {
                        field = Field::Cat;
                        field_formula.clear();
                    }
                    "val" if in_ser => {
                        field = Field::Val;
                        field_formula.clear();
                    }
                    "xVal" if in_ser => {
                        field = Field::XVal;
                        field_formula.clear();
                    }
                    "yVal" if in_ser => {
                        field = Field::YVal;
                        field_formula.clear();
                    }
                    "bubbleSize" if in_ser => {
                        field = Field::Size;
                        field_formula.clear();
                    }
                    "f" if !sc => {
                        in_formula = true;
                        formula_buf.clear();
                    }
                    "v" if !sc => {
                        depth_in_v = true;
                        v_buf.clear();
                    }
                    // Data labels: a `c:dLbls` group (series- or chart-level)
                    // and its per-point `c:dLbl` overrides.
                    "dLbls" if !sc => {
                        in_dlbls = true;
                        dlbls = DataLabels::default();
                    }
                    "dLbl" if in_dlbls && !sc => {
                        in_dlbl = true;
                        dlbl = PointLabel::default();
                        dlbl_idx = None;
                    }
                    "idx" if in_dlbl => {
                        dlbl_idx = attr(&attrs, "val").and_then(|v| v.parse::<usize>().ok());
                    }
                    "delete" if in_dlbls => {
                        let on = xml_bool(attr(&attrs, "val"));
                        if in_dlbl {
                            dlbl.deleted = on;
                        } else {
                            dlbls.deleted = on;
                        }
                    }
                    "showLegendKey" | "showVal" | "showCatName" | "showSerName" | "showPercent"
                    | "showBubbleSize"
                        if in_dlbls =>
                    {
                        let on = xml_bool(attr(&attrs, "val"));
                        let flags = if in_dlbl {
                            dlbl.has_flags = true;
                            &mut dlbl.flags
                        } else {
                            &mut dlbls.flags
                        };
                        match ln {
                            "showLegendKey" => flags.show_legend_key = on,
                            "showVal" => flags.show_val = on,
                            "showCatName" => flags.show_cat_name = on,
                            "showSerName" => flags.show_ser_name = on,
                            "showPercent" => flags.show_percent = on,
                            _ => flags.show_bubble_size = on,
                        }
                    }
                    "showLeaderLines" if in_dlbls && !in_dlbl => {
                        dlbls.leader_lines = xml_bool(attr(&attrs, "val"));
                    }
                    "dLblPos" if in_dlbls => {
                        let position = match attr(&attrs, "val") {
                            Some("ctr") => Some(DataLabelPosition::Center),
                            Some("bestFit") => Some(DataLabelPosition::BestFit),
                            Some("l") => Some(DataLabelPosition::Left),
                            Some("r") => Some(DataLabelPosition::Right),
                            Some("t") => Some(DataLabelPosition::Top),
                            Some("b") => Some(DataLabelPosition::Bottom),
                            Some("inEnd") => Some(DataLabelPosition::InsideEnd),
                            Some("inBase") => Some(DataLabelPosition::InsideBase),
                            Some("outEnd") => Some(DataLabelPosition::OutsideEnd),
                            _ => None,
                        };
                        if in_dlbl {
                            dlbl.position = position;
                        } else {
                            dlbls.position = position;
                        }
                    }
                    "separator" if in_dlbls => {
                        in_separator = true;
                        separator_buf.clear();
                    }
                    "numFmt" if in_dlbls => {
                        if let Some(f) = attr(&attrs, "formatCode") {
                            let f = Some(f.to_string());
                            if in_dlbl {
                                dlbl.format = f;
                            } else {
                                dlbls.format = f;
                            }
                        }
                    }
                    _ => {}
                }
            }
            Tok::Text(t) => {
                if in_formula {
                    formula_buf.push_str(&t);
                } else if depth_in_v {
                    v_buf.push_str(&t);
                } else if in_separator {
                    separator_buf.push_str(&t);
                } else if in_title {
                    title_buf.push_str(&t);
                }
            }
            Tok::Close(name) => {
                let ln = local(&name);
                match ln {
                    "v" => {
                        depth_in_v = false;
                        let raw = v_buf.trim();
                        if !raw.is_empty() {
                            match field {
                                Field::SerTx => {
                                    if ser.name.is_empty() {
                                        ser.name = raw.to_string();
                                    }
                                }
                                Field::Cat => ser.categories.push(raw.to_string()),
                                Field::Val | Field::YVal => ser.values.push(cached_number(raw)),
                                Field::XVal => ser.x_values.push(cached_number(raw)),
                                Field::Size => ser.sizes.push(cached_number(raw)),
                                Field::None => {}
                            }
                        }
                    }
                    "f" => {
                        in_formula = false;
                        field_formula = formula_buf.trim().to_string();
                    }
                    "tx" | "cat" | "val" | "xVal" | "yVal" | "bubbleSize" => {
                        // The field closes: when it carried no cached values at
                        // all, give its `c:f` formula to the resolver (caches
                        // keep absolute priority — the resolver never
                        // overwrites parsed values).
                        let uncached = match field {
                            Field::SerTx => ser.name.is_empty(),
                            Field::Cat => ser.categories.is_empty(),
                            Field::Val | Field::YVal => ser.values.is_empty(),
                            Field::XVal => ser.x_values.is_empty(),
                            Field::Size => ser.sizes.is_empty(),
                            Field::None => true,
                        };
                        if uncached && !field_formula.is_empty() {
                            if let Some(resolver) = resolver.as_deref_mut() {
                                if let Some(cells) = resolver(&field_formula) {
                                    apply_resolved_cells(&mut ser, field, &cells);
                                }
                            }
                        }
                        field = Field::None;
                        field_formula.clear();
                    }
                    "separator" if in_separator => {
                        in_separator = false;
                        let separator = Some(std::mem::take(&mut separator_buf));
                        if in_dlbl {
                            dlbl.separator = separator;
                        } else {
                            dlbls.separator = separator;
                        }
                    }
                    "dLbl" if in_dlbl => {
                        in_dlbl = false;
                        if let Some(i) = dlbl_idx.take() {
                            dlbls.points.insert(i, std::mem::take(&mut dlbl));
                        }
                    }
                    "dLbls" if in_dlbls => {
                        in_dlbls = false;
                        in_dlbl = false;
                        in_separator = false;
                        separator_buf.clear();
                        let d = std::mem::take(&mut dlbls);
                        if in_ser {
                            ser.labels = Some(d);
                        } else if chart.default_labels.is_none() {
                            // A chart-group `c:dLbls` (sibling of the `c:ser`s):
                            // the default for series without their own group.
                            chart.default_labels = Some(d);
                        }
                    }
                    "ser" => {
                        in_ser = false;
                        // Tolerance: an unclosed `c:dLbls` must not leak into
                        // the next series.
                        in_dlbls = false;
                        in_dlbl = false;
                        in_separator = false;
                        separator_buf.clear();
                        // The series belongs to the plot group it was read in.
                        ser.combo_kind = current_plot;
                        chart.series.push(std::mem::take(&mut ser));
                    }
                    // A plot group closes: the next series belongs to another.
                    _ if ln.ends_with("Chart") => {
                        current_plot = None;
                    }
                    "catAx" => axis_scope = TitleScope::None,
                    "valAx" => axis_scope = TitleScope::None,
                    "view3D" => in_view3d = false,
                    "title" => {
                        in_title = false;
                        let t = title_buf.trim().to_string();
                        if !t.is_empty() {
                            match title_scope {
                                TitleScope::Chart => {
                                    if chart.title.is_empty() {
                                        chart.title = t;
                                    }
                                }
                                TitleScope::CatAxis => {
                                    if chart.cat_axis_title.is_empty() {
                                        chart.cat_axis_title = t;
                                    }
                                }
                                TitleScope::ValAxis => {
                                    if chart.val_axis_title.is_empty() {
                                        chart.val_axis_title = t;
                                    }
                                }
                                TitleScope::None => {}
                            }
                        }
                        title_scope = TitleScope::None;
                        title_buf.clear();
                    }
                    _ => {}
                }
            }
        }
    }
    // Final combination decision from the series' plot groups: Column+Line
    // (see [`render_combo_column_line`]) and the Volume-* stock combo (one
    // Column series + 3/4 Stock series — see [`stock_volume_split`]) are the
    // mixes this engine renders natively; every other mix of DISTINCT
    // plot-group kinds falls back explicitly. An unknown plot element
    // anywhere already marked the chart Unsupported and dominates.
    if chart.kind != ChartKind::Unsupported {
        let kinds = combo_plot_kinds(&chart);
        if kinds.len() > 1 && !is_column_line_combo(&kinds) {
            match stock_volume_split(&chart) {
                Some((vol, stock)) if stock_volume_values_valid(&chart, vol, &stock) => {
                    chart.kind = ChartKind::StockVolume;
                }
                // Structurally a Volume-* combo but with corrupt values
                // (non-finite price/volume, negative volume): never invent
                // NaN geometry — the named fallback keeps the failure explicit;
                // cached numeric zero fallback applies after classification.
                Some(_) => {
                    chart.kind = ChartKind::Unsupported;
                    chart.unsupported_tag =
                        Some("stockChart (invalid volume/price values)".to_string());
                }
                None => chart.kind = ChartKind::Combination,
            }
        }
    }
    // Of-pie and stock charts only render natively in their canonical forms
    // (one series for of-pie; 3/4 equal-length series for stock — the Volume-*
    // variants are sibling combos, detected above as [`ChartKind::StockVolume`]).
    // Anything else keeps the honest named fallback instead of invented geometry.
    match chart.kind {
        ChartKind::OfPie if chart.series.len() != 1 => {
            chart.kind = ChartKind::Unsupported;
            chart.unsupported_tag = Some("ofPieChart".to_string());
        }
        ChartKind::Stock => {
            let n = chart.series.first().map(|s| s.values.len()).unwrap_or(0);
            let canonical = matches!(chart.series.len(), 3 | 4)
                && n > 0
                && chart.series.iter().all(|s| s.values.len() == n)
                && chart
                    .series
                    .iter()
                    .all(|s| s.values.iter().all(|v| v.is_finite()));
            if !canonical {
                chart.kind = ChartKind::Unsupported;
                chart.unsupported_tag = Some("stockChart".to_string());
            }
        }
        _ => {}
    }
    if !matches!(chart.kind, ChartKind::Stock | ChartKind::StockVolume) {
        for series in &mut chart.series {
            for value in series
                .values
                .iter_mut()
                .chain(series.x_values.iter_mut())
                .chain(series.sizes.iter_mut())
            {
                if !value.is_finite() {
                    *value = 0.0;
                }
            }
        }
    }
    chart
}

/// The distinct plot-group kinds the series belong to, in first-appearance
/// order (a series without a group kind counts as the chart-level kind).
fn combo_plot_kinds(chart: &Chart) -> Vec<ChartKind> {
    let mut kinds: Vec<ChartKind> = Vec::new();
    for s in &chart.series {
        let k = s.combo_kind.unwrap_or(chart.kind);
        if !kinds.contains(&k) {
            kinds.push(k);
        }
    }
    kinds
}

/// `true` for the one combination this engine renders natively: vertical
/// **Column** bars + **Line** polylines over shared axes.
fn is_column_line_combo(kinds: &[ChartKind]) -> bool {
    kinds.len() == 2 && kinds.contains(&ChartKind::Column) && kinds.contains(&ChartKind::Line)
}

/// Split a Volume-HLC / Volume-OHLC combination into `(volume_idx, stock_idx)`:
/// **structurally**, from the series' plot groups — exactly ONE Column series
/// (the volume) and 3 or 4 Stock series (the prices), ALL of equal non-zero
/// length, in either document order. Series names are never consulted (the
/// volume role comes from the `c:barChart` group, not from a "Volume" label).
/// Any other shape (2+ column series, a horizontal `barDir=bar` group, 2 or
/// 5+ stock series, unequal lengths) returns `None` → the caller keeps the
/// explicit fallback.
pub(crate) fn stock_volume_split(chart: &Chart) -> Option<(usize, Vec<usize>)> {
    let mut vol = None;
    let mut stock = Vec::new();
    for (i, s) in chart.series.iter().enumerate() {
        match s.combo_kind {
            Some(ChartKind::Column) if vol.is_none() => vol = Some(i),
            Some(ChartKind::Stock) => stock.push(i),
            _ => return None,
        }
    }
    let vol = vol?;
    if !matches!(stock.len(), 3 | 4) {
        return None;
    }
    let n = chart.series[vol].values.len();
    if n == 0 || !stock.iter().all(|&i| chart.series[i].values.len() == n) {
        return None;
    }
    Some((vol, stock))
}

/// Value sanity for a Volume-* combo: every price and volume value must be
/// finite and the volumes non-negative (zero stays valid — it simply draws
/// no column). Anything else must fall back explicitly rather than emit NaN
/// geometry or a negative-height rectangle.
fn stock_volume_values_valid(chart: &Chart, vol: usize, stock: &[usize]) -> bool {
    let vol_ok = chart.series[vol]
        .values
        .iter()
        .all(|v| v.is_finite() && *v >= 0.0);
    let price_ok = stock
        .iter()
        .all(|&i| chart.series[i].values.iter().all(|v| v.is_finite()));
    vol_ok && price_ok
}

// ─────────────────────────────── value scaling ────────────────────────────────

fn explicit_bar_value_range(chart: &Chart, automatic: (f64, f64)) -> Option<(f64, f64)> {
    if chart.value_axis_scaling_invalid
        || (chart.value_axis_min.is_none() && chart.value_axis_max.is_none())
        || chart.value_axis_count != 1
        || !matches!(chart.kind, ChartKind::Column | ChartKind::Bar)
        || combo_plot_kinds(chart).len() != 1
    {
        return None;
    }
    let lo = chart.value_axis_min.unwrap_or(automatic.0);
    let hi = chart.value_axis_max.unwrap_or(automatic.1);
    (lo < hi).then_some((lo, hi))
}

fn explicit_value_axis_major_unit(chart: &Chart, range: (f64, f64)) -> Option<f64> {
    if chart.value_axis_count != 1
        || !matches!(
            chart.kind,
            ChartKind::Column | ChartKind::Bar | ChartKind::Line | ChartKind::Area
        )
        || combo_plot_kinds(chart).len() != 1
    {
        return None;
    }
    let span = (range.1 - range.0).abs();
    let magnitude_step = range.0.abs().max(range.1.abs()) * f64::EPSILON * 2.0;
    chart
        .value_axis_major_unit
        .filter(|unit| unit.is_finite() && *unit > 0.0)
        .map(|unit| {
            unit.max(span / 1000.0)
                .max(magnitude_step)
                .max(f64::MIN_POSITIVE)
        })
}

fn value_axis_is_deleted(chart: &Chart) -> bool {
    chart.value_axis_deleted && chart.value_axis_count == 1 && combo_plot_kinds(chart).len() == 1
}

fn value_tick_labels_hidden(chart: &Chart) -> bool {
    chart.value_axis_tick_labels_hidden
        && chart.value_axis_count == 1
        && combo_plot_kinds(chart).len() == 1
}

fn value_tick_mark(chart: &Chart) -> Option<TickMark> {
    let mode = chart.value_axis_major_tick_mark?;
    (!value_axis_is_deleted(chart)
        && chart.value_axis_count == 1
        && matches!(
            chart.kind,
            ChartKind::Column | ChartKind::Bar | ChartKind::Line | ChartKind::Area
        )
        && combo_plot_kinds(chart).len() == 1)
        .then_some(mode)
}

fn category_axis_is_deleted(chart: &Chart) -> bool {
    chart.cat_axis_deleted && chart.cat_axis_count == 1 && combo_plot_kinds(chart).len() == 1
}

fn category_tick_labels_hidden(chart: &Chart) -> bool {
    chart.cat_axis_tick_labels_hidden
        && chart.cat_axis_count == 1
        && combo_plot_kinds(chart).len() == 1
}

fn category_label_skip(chart: &Chart) -> usize {
    if chart.cat_axis_count == 1
        && matches!(
            chart.kind,
            ChartKind::Column | ChartKind::Bar | ChartKind::Line | ChartKind::Area
        )
        && combo_plot_kinds(chart).len() == 1
    {
        chart.cat_axis_label_skip.unwrap_or(1)
    } else {
        1
    }
}

fn category_label_offset(chart: &Chart) -> f64 {
    if chart.cat_axis_count == 1
        && matches!(
            chart.kind,
            ChartKind::Column | ChartKind::Bar | ChartKind::Line | ChartKind::Area
        )
        && combo_plot_kinds(chart).len() == 1
    {
        f64::from(chart.cat_axis_label_offset.unwrap_or(100)) / 100.0
    } else {
        1.0
    }
}

fn category_tick_mark(chart: &Chart) -> Option<(TickMark, usize)> {
    let mode = chart.cat_axis_major_tick_mark?;
    (!category_axis_is_deleted(chart)
        && chart.cat_axis_count == 1
        && matches!(
            chart.kind,
            ChartKind::Column | ChartKind::Bar | ChartKind::Line | ChartKind::Area
        )
        && combo_plot_kinds(chart).len() == 1)
        .then_some((mode, chart.cat_axis_tick_mark_skip.unwrap_or(1)))
}

/// The `[min, max]` of the plotted values, expanded so a baseline of `0` is
/// always included (charts read against zero). For stacked groupings the per-
/// category stack total is used as the maximum. Returns a non-degenerate range
/// (a flat dataset gets a unit span so axis ticks are still drawn).
pub(crate) fn value_range(chart: &Chart) -> (f64, f64) {
    let mut lo = 0.0_f64;
    let mut hi = 0.0_f64;
    match chart.grouping {
        Grouping::Stacked | Grouping::PercentStacked
            if matches!(
                chart.kind,
                ChartKind::Column
                    | ChartKind::Bar
                    | ChartKind::Area
                    | ChartKind::Bar3D
                    | ChartKind::Area3D
            ) =>
        {
            let n = chart.cat_count();
            for c in 0..n {
                let mut pos = 0.0;
                let mut neg = 0.0;
                for s in &chart.series {
                    let v = s.values.get(c).copied().unwrap_or(0.0);
                    if v >= 0.0 {
                        pos += v;
                    } else {
                        neg += v;
                    }
                }
                hi = hi.max(pos);
                lo = lo.min(neg);
            }
            if matches!(chart.grouping, Grouping::PercentStacked) {
                // Normalised: each category sums to 1.0 (100%).
                hi = hi.max(1.0);
            }
        }
        _ => {
            for s in &chart.series {
                for &v in &s.values {
                    hi = hi.max(v);
                    lo = lo.min(v);
                }
            }
        }
    }
    if (hi - lo).abs() < f64::EPSILON {
        hi = lo + 1.0;
    }
    if let Some(explicit) = explicit_bar_value_range(chart, (lo, hi)) {
        return explicit;
    }
    (lo, hi)
}

/// A "nice" axis step for a value span and an approximate desired tick count.
/// Rounds the raw step up to the nearest 1/2/5 × 10ⁿ. Always `> 0`.
pub(crate) fn nice_step(span: f64, target_ticks: usize) -> f64 {
    let target = target_ticks.max(1) as f64;
    let raw = (span / target).abs().max(f64::MIN_POSITIVE);
    let mag = 10f64.powf(raw.log10().floor());
    let norm = raw / mag;
    let step = if norm <= 1.0 {
        1.0
    } else if norm <= 2.0 {
        2.0
    } else if norm <= 5.0 {
        5.0
    } else {
        10.0
    };
    (step * mag).max(f64::MIN_POSITIVE)
}

/// Format a numeric tick label compactly: integers print without a fractional
/// part; non-integers keep up to two decimals, trailing zeros trimmed.
pub(crate) fn fmt_num(v: f64) -> String {
    if v == 0.0 {
        return "0".to_string();
    }
    if (v - v.round()).abs() < 1e-9 {
        return format!("{}", v.round() as i64);
    }
    let mut s = format!("{v:.2}");
    while s.ends_with('0') {
        s.pop();
    }
    if s.ends_with('.') {
        s.pop();
    }
    s
}

/// An OOXML boolean attribute: absent ⇒ `true` (the CT_Boolean default),
/// otherwise `"1"` / `"true"`.
fn xml_bool(v: Option<&str>) -> bool {
    match v {
        None => true,
        Some(s) => s == "1" || s.eq_ignore_ascii_case("true"),
    }
}

/// Format `v` following a **simple** spreadsheet `formatCode`: the common
/// numeric shapes — `0`, `0.0`, `#,##0`, `#,##0.00`, `0%`, `0.0%`, … — i.e.
/// codes built solely from `0 # , . %` (and spaces). A `%` code scales by 100
/// and appends the sign; `,` before a digit groups thousands. Anything fancier
/// (dates, currencies, colours, conditions) falls back to the compact default
/// [`fmt_num`] rather than printing something wrong.
fn fmt_with_code(v: f64, code: Option<&str>) -> String {
    let Some(code) = code.map(str::trim).filter(|c| !c.is_empty()) else {
        return fmt_num(v);
    };
    if code.eq_ignore_ascii_case("general") {
        return fmt_num(v);
    }
    // Only the positive section of a `pos;neg;zero` code is interpreted.
    let sect = code.split(';').next().unwrap_or(code).trim();
    if sect.is_empty()
        || !sect
            .bytes()
            .all(|b| matches!(b, b'0' | b'#' | b',' | b'.' | b'%' | b' '))
    {
        return fmt_num(v);
    }
    let percent = sect.contains('%');
    let decimals = match sect.find('.') {
        Some(dot) => sect[dot + 1..]
            .bytes()
            .take_while(|b| matches!(b, b'0' | b'#'))
            .count(),
        None => 0,
    };
    let grouped = sect.contains(",#") || sect.contains(",0");
    let scaled = if percent { v * 100.0 } else { v };
    let mut s = format!("{scaled:.decimals$}");
    if grouped {
        let neg = s.starts_with('-');
        let body = if neg { &s[1..] } else { s.as_str() };
        let (int_part, frac_part) = match body.find('.') {
            Some(d) => (&body[..d], &body[d..]),
            None => (body, ""),
        };
        let mut out = String::with_capacity(s.len() + int_part.len() / 3 + 1);
        if neg {
            out.push('-');
        }
        let digits = int_part.as_bytes();
        for (i, b) in digits.iter().enumerate() {
            if i > 0 && (digits.len() - i) % 3 == 0 {
                out.push(',');
            }
            out.push(*b as char);
        }
        out.push_str(frac_part);
        s = out;
    }
    if percent {
        s.push('%');
    }
    s
}

// ─────────────────────────── shape & text block helpers ───────────────────────

/// A `Shape` block spanning the chart canvas, with `segments` in canvas-local
/// Y-up space, an optional `fill`, and an optional `stroke`/`width`.
pub(crate) fn shape_block(
    segments: Vec<PathSeg>,
    fill: Option<[f64; 3]>,
    stroke: Option<[f64; 3]>,
    stroke_width: f64,
) -> Block {
    Block {
        frame: Some(Rect::new(0.0, 0.0, CHART_W, CHART_H)),
        kind: BlockKind::Shape(Shape {
            segments,
            fill,
            stroke,
            stroke_width,
            ..Default::default()
        }),
        ..Block::default()
    }
}

/// A filled rectangle `Shape` block in **canvas Y-up** coordinates: `(x, y)` is
/// the lower-left corner, `w`×`h` the size. An optional `stroke` outlines it.
pub(crate) fn rect_shape(
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    fill: Option<[f64; 3]>,
    stroke: Option<[f64; 3]>,
    stroke_width: f64,
) -> Block {
    let segs = vec![
        PathSeg::Move(x, y),
        PathSeg::Line(x + w, y),
        PathSeg::Line(x + w, y + h),
        PathSeg::Line(x, y + h),
        PathSeg::Close,
    ];
    shape_block(segs, fill, stroke, stroke_width)
}

/// A straight line `Shape` block from `(x1, y1)` to `(x2, y2)` (canvas Y-up).
pub(crate) fn line_shape(x1: f64, y1: f64, x2: f64, y2: f64, stroke: [f64; 3], w: f64) -> Block {
    shape_block(
        vec![PathSeg::Move(x1, y1), PathSeg::Line(x2, y2)],
        None,
        Some(stroke),
        w,
    )
}

/// A small text label as a positioned [`Paragraph`] block. `(x, y_top)` is the
/// top-left of the label box in **top-left / Y-down** canvas points (the block
/// frame convention); `align` sets the in-box horizontal alignment.
pub(crate) fn label_block(
    text: &str,
    x: f64,
    y_top: f64,
    w: f64,
    size_pt: f64,
    align: Align,
) -> Block {
    let h = size_pt * 1.4;
    Block {
        frame: Some(Rect::new(x, y_top, w, h)),
        kind: BlockKind::Paragraph(Paragraph {
            style: ParagraphStyle {
                align,
                ..ParagraphStyle::default()
            },
            runs: vec![Inline::Run(InlineRun {
                text: text.to_string(),
                style: CharStyle {
                    size_pt,
                    color: Some(AXIS_RGB),
                    ..CharStyle::default()
                },
                source_index: None,
                width_pt: None,
            })],
            ..Paragraph::default()
        }),
        ..Block::default()
    }
}

/// Font size (points) of the per-point data-value labels (`c:dLbls`) — a step
/// smaller than the 8 pt axis/legend text, as Office draws them.
pub(crate) const DATA_LABEL_SIZE: f64 = 7.0;

fn data_label_coordinates(x: f64, y_up: f64, position: DataLabelPosition) -> (f64, f64) {
    data_label_coordinates_with_gap(x, y_up, position, 4.0)
}

fn data_label_coordinates_with_gap(
    x: f64,
    y_up: f64,
    position: DataLabelPosition,
    gap: f64,
) -> (f64, f64) {
    let label_h = DATA_LABEL_SIZE * 1.4;
    let point_y = CHART_H - y_up;
    match position {
        DataLabelPosition::Top
        | DataLabelPosition::BestFit
        | DataLabelPosition::InsideEnd
        | DataLabelPosition::InsideBase
        | DataLabelPosition::OutsideEnd => (x - 20.0, point_y - gap - label_h),
        DataLabelPosition::Bottom => (x - 20.0, point_y + gap),
        DataLabelPosition::Left => (x - gap - 40.0, point_y - label_h / 2.0),
        DataLabelPosition::Right => (x + gap, point_y - label_h / 2.0),
        DataLabelPosition::Center => (x - 20.0, point_y - label_h / 2.0),
    }
}

/// The finished label text for point `ci` of series `si` (raw value `v`), or
/// `None` when the chart's `c:dLbls` settings show nothing there. Parts join
/// Office-style — series name, category name, value, percentage and bubble size
/// — with the effective group or point separator, defaulting to `", "`. The
/// percentage is the point's share of the series' positive total (the pie
/// convention), formatted by the label's `numFmt` when that is a `%` code, else
/// as a rounded integer + `%`. Bubble sizes use the same number format as values.
pub(crate) fn data_label(
    chart: &Chart,
    si: usize,
    ci: usize,
    v: f64,
    cats: &[String],
) -> Option<String> {
    let (flags, format, separator, _) = chart.point_label(si, ci)?;
    let mut parts: Vec<String> = Vec::new();
    if flags.show_ser_name {
        if let Some(s) = chart.series.get(si) {
            parts.push(if s.name.is_empty() {
                format!("Series {}", si + 1)
            } else {
                s.name.clone()
            });
        }
    }
    if flags.show_cat_name {
        if let Some(c) = cats.get(ci) {
            parts.push(c.clone());
        }
    }
    if flags.show_val {
        parts.push(fmt_with_code(v, format));
    }
    if flags.show_percent {
        let total: f64 = chart
            .series
            .get(si)
            .map(|s| s.values.iter().map(|x| x.max(0.0)).sum())
            .unwrap_or(0.0);
        if total > 0.0 {
            let frac = v.max(0.0) / total;
            parts.push(match format {
                Some(code) if code.contains('%') => fmt_with_code(frac, Some(code)),
                _ => format!("{}%", (frac * 100.0).round() as i64),
            });
        }
    }
    if flags.show_bubble_size {
        if let Some(size) = chart
            .series
            .get(si)
            .and_then(|s| s.sizes.get(ci))
            .filter(|size| size.is_finite())
        {
            parts.push(fmt_with_code(*size, format));
        }
    }
    (!parts.is_empty()).then(|| parts.join(separator))
}

/// Push one data label at `(x, y_top, w)` (top-left / Y-down canvas frame) and
/// return its final frame after best-effort de-collision: overlapping labels hop
/// above their blocker, never sideways, and give up after a few hops (no full
/// avoidance engine).
pub(crate) fn push_data_label(
    out: &mut Vec<Block>,
    placed: &mut Vec<Rect>,
    text: &str,
    x: f64,
    mut y_top: f64,
    w: f64,
    align: Align,
) -> Rect {
    let h = DATA_LABEL_SIZE * 1.4;
    if text.is_empty() {
        return Rect::new(x, y_top, w, h);
    }
    for _ in 0..8 {
        let mut moved = false;
        for r in placed.iter() {
            let ox = (x + w).min(r.x + r.w) - x.max(r.x);
            let oy = (y_top + h).min(r.y + r.h) - y_top.max(r.y);
            if ox > 0.0 && oy > h.min(r.h) * 0.5 {
                y_top = r.y - h; // hop just above the blocker
                moved = true;
            }
        }
        if !moved {
            break;
        }
    }
    let frame = Rect::new(x, y_top, w, h);
    placed.push(frame);
    out.push(label_block(text, x, y_top, w, DATA_LABEL_SIZE, align));
    frame
}

/// Push a centred data label and, when requested, its series-colour legend key.
/// The key follows the final text frame produced by the de-collision pass.
fn push_centered_data_label_with_key(
    out: &mut Vec<Block>,
    placed: &mut Vec<Rect>,
    text: &str,
    x: f64,
    y_top: f64,
    w: f64,
    legend_key: Option<[f64; 3]>,
) -> Rect {
    let frame = push_data_label(out, placed, text, x, y_top, w, Align::Center);
    if let Some(color) = legend_key.filter(|_| !text.is_empty()) {
        let label = out.pop().expect("the data label was just pushed");
        out.push(rect_shape(
            frame.x - 7.0,
            CHART_H - frame.y - frame.h / 2.0 - 2.5,
            5.0,
            5.0,
            Some(color),
            None,
            0.0,
        ));
        out.push(label);
    }
    frame
}

/// Wrap a [`Table`] in a block.
fn table_block(table: Table) -> Block {
    Block {
        kind: BlockKind::Table(table),
        ..Block::default()
    }
}

// ───────────────────────── stroke-font (rotated text paths) ────────────────────
//
// `Paragraph` blocks carry a `frame` but the model has no per-paragraph text
// rotation that the flow exporters honour, so a rotated axis title is drawn as a
// **vector text path**: each glyph is a handful of polylines on a unit cell that
// scale, advance along a baseline, and rotate by an arbitrary angle — rendering
// identically everywhere a `Shape` does. The font is a minimal single-stroke set
// (uppercase A–Z, 0–9, space, and a few separators) sufficient for axis titles
// and ring labels; unknown characters advance as a blank cell.

/// One glyph as a list of polylines (strokes). Each point is on the unit cell
/// `0.0..=1.0` in X (advance) and Y (baseline at `0`, cap height at `1`).
type Glyph = &'static [&'static [(f64, f64)]];

/// The advance width of a glyph cell as a fraction of the cap height.
const GLYPH_ADVANCE: f64 = 0.62;
/// Extra gap between glyph cells, as a fraction of the cap height.
const GLYPH_GAP: f64 = 0.16;

/// Fold a character to the nearest glyph the stroke font can draw: Latin
/// diacritics collapse onto their base letter (`é`→`E`, `ç`→`C`, `ü`→`U`, …)
/// and typographic dashes / quotes onto their ASCII kin, so a French/German/
/// Spanish axis title renders every letter instead of leaving holes. Characters
/// with no fold pass through unchanged.
fn fold_glyph_char(c: char) -> char {
    match c {
        'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' | 'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => 'A',
        'Æ' | 'æ' => 'A',
        'Ç' | 'ç' => 'C',
        'È' | 'É' | 'Ê' | 'Ë' | 'è' | 'é' | 'ê' | 'ë' => 'E',
        'Ì' | 'Í' | 'Î' | 'Ï' | 'ì' | 'í' | 'î' | 'ï' => 'I',
        'Ñ' | 'ñ' => 'N',
        'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' | 'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' => 'O',
        'Œ' | 'œ' => 'O',
        'Ù' | 'Ú' | 'Û' | 'Ü' | 'ù' | 'ú' | 'û' | 'ü' => 'U',
        'Ý' | 'ý' | 'ÿ' => 'Y',
        'Š' | 'š' => 'S',
        'Ž' | 'ž' => 'Z',
        // Dashes (en/em/minus) → hyphen; curly quotes / backtick → apostrophe.
        '–' | '—' | '−' => '-',
        '’' | '‘' | '`' => '\'',
        other => other,
    }
}

/// Strokes for a character (diacritic-folded, then uppercased). Unknown ⇒ an
/// empty glyph (blank cell).
fn glyph(c: char) -> Glyph {
    match fold_glyph_char(c).to_ascii_uppercase() {
        'A' => &[
            &[(0.0, 0.0), (0.5, 1.0), (1.0, 0.0)],
            &[(0.18, 0.36), (0.82, 0.36)],
        ],
        'B' => &[
            &[
                (0.0, 0.0),
                (0.0, 1.0),
                (0.7, 1.0),
                (0.9, 0.82),
                (0.7, 0.5),
                (0.0, 0.5),
            ],
            &[(0.7, 0.5), (0.95, 0.28), (0.7, 0.0), (0.0, 0.0)],
        ],
        'C' => &[&[(1.0, 0.85), (0.5, 1.0), (0.0, 0.5), (0.5, 0.0), (1.0, 0.15)]],
        'D' => &[&[
            (0.0, 0.0),
            (0.0, 1.0),
            (0.6, 1.0),
            (1.0, 0.5),
            (0.6, 0.0),
            (0.0, 0.0),
        ]],
        'E' => &[
            &[(1.0, 1.0), (0.0, 1.0), (0.0, 0.0), (1.0, 0.0)],
            &[(0.0, 0.5), (0.75, 0.5)],
        ],
        'F' => &[
            &[(1.0, 1.0), (0.0, 1.0), (0.0, 0.0)],
            &[(0.0, 0.5), (0.75, 0.5)],
        ],
        'G' => &[&[
            (1.0, 0.85),
            (0.5, 1.0),
            (0.0, 0.5),
            (0.5, 0.0),
            (1.0, 0.15),
            (1.0, 0.45),
            (0.6, 0.45),
        ]],
        'H' => &[
            &[(0.0, 1.0), (0.0, 0.0)],
            &[(1.0, 1.0), (1.0, 0.0)],
            &[(0.0, 0.5), (1.0, 0.5)],
        ],
        'I' => &[
            &[(0.5, 0.0), (0.5, 1.0)],
            &[(0.2, 1.0), (0.8, 1.0)],
            &[(0.2, 0.0), (0.8, 0.0)],
        ],
        'J' => &[&[(1.0, 1.0), (1.0, 0.2), (0.7, 0.0), (0.3, 0.0), (0.05, 0.25)]],
        'K' => &[
            &[(0.0, 1.0), (0.0, 0.0)],
            &[(1.0, 1.0), (0.0, 0.5), (1.0, 0.0)],
        ],
        'L' => &[&[(0.0, 1.0), (0.0, 0.0), (1.0, 0.0)]],
        'M' => &[&[(0.0, 0.0), (0.0, 1.0), (0.5, 0.4), (1.0, 1.0), (1.0, 0.0)]],
        'N' => &[&[(0.0, 0.0), (0.0, 1.0), (1.0, 0.0), (1.0, 1.0)]],
        'O' => &[&[(0.5, 1.0), (0.0, 0.5), (0.5, 0.0), (1.0, 0.5), (0.5, 1.0)]],
        'P' => &[&[
            (0.0, 0.0),
            (0.0, 1.0),
            (0.8, 1.0),
            (1.0, 0.75),
            (0.8, 0.5),
            (0.0, 0.5),
        ]],
        'Q' => &[
            &[(0.5, 1.0), (0.0, 0.5), (0.5, 0.0), (1.0, 0.5), (0.5, 1.0)],
            &[(0.6, 0.3), (1.0, 0.0)],
        ],
        'R' => &[
            &[
                (0.0, 0.0),
                (0.0, 1.0),
                (0.8, 1.0),
                (1.0, 0.75),
                (0.8, 0.5),
                (0.0, 0.5),
            ],
            &[(0.4, 0.5), (1.0, 0.0)],
        ],
        'S' => &[&[
            (1.0, 0.85),
            (0.5, 1.0),
            (0.1, 0.78),
            (0.9, 0.32),
            (0.5, 0.0),
            (0.0, 0.15),
        ]],
        'T' => &[&[(0.0, 1.0), (1.0, 1.0)], &[(0.5, 1.0), (0.5, 0.0)]],
        'U' => &[&[(0.0, 1.0), (0.0, 0.2), (0.5, 0.0), (1.0, 0.2), (1.0, 1.0)]],
        'V' => &[&[(0.0, 1.0), (0.5, 0.0), (1.0, 1.0)]],
        'W' => &[&[(0.0, 1.0), (0.25, 0.0), (0.5, 0.6), (0.75, 0.0), (1.0, 1.0)]],
        'X' => &[&[(0.0, 1.0), (1.0, 0.0)], &[(0.0, 0.0), (1.0, 1.0)]],
        'Y' => &[
            &[(0.0, 1.0), (0.5, 0.5), (1.0, 1.0)],
            &[(0.5, 0.5), (0.5, 0.0)],
        ],
        'Z' => &[&[(0.0, 1.0), (1.0, 1.0), (0.0, 0.0), (1.0, 0.0)]],
        '0' => &[
            &[(0.5, 1.0), (0.0, 0.5), (0.5, 0.0), (1.0, 0.5), (0.5, 1.0)],
            &[(0.2, 0.2), (0.8, 0.8)],
        ],
        '1' => &[
            &[(0.25, 0.8), (0.5, 1.0), (0.5, 0.0)],
            &[(0.2, 0.0), (0.8, 0.0)],
        ],
        '2' => &[&[(0.0, 0.8), (0.5, 1.0), (0.95, 0.7), (0.0, 0.0), (1.0, 0.0)]],
        '3' => &[&[
            (0.0, 0.85),
            (0.5, 1.0),
            (0.9, 0.75),
            (0.5, 0.55),
            (0.9, 0.25),
            (0.5, 0.0),
            (0.0, 0.15),
        ]],
        '4' => &[&[(0.75, 0.0), (0.75, 1.0), (0.0, 0.35), (1.0, 0.35)]],
        '5' => &[&[
            (1.0, 1.0),
            (0.1, 1.0),
            (0.1, 0.55),
            (0.7, 0.6),
            (0.95, 0.3),
            (0.6, 0.0),
            (0.0, 0.1),
        ]],
        '6' => &[&[
            (0.85, 0.9),
            (0.4, 1.0),
            (0.1, 0.55),
            (0.1, 0.2),
            (0.5, 0.0),
            (0.9, 0.2),
            (0.6, 0.5),
            (0.1, 0.45),
        ]],
        '7' => &[&[(0.0, 1.0), (1.0, 1.0), (0.35, 0.0)]],
        '8' => &[
            &[
                (0.5, 0.55),
                (0.1, 0.78),
                (0.5, 1.0),
                (0.9, 0.78),
                (0.5, 0.55),
            ],
            &[
                (0.5, 0.55),
                (0.05, 0.28),
                (0.5, 0.0),
                (0.95, 0.28),
                (0.5, 0.55),
            ],
        ],
        '9' => &[&[
            (0.9, 0.45),
            (0.5, 0.55),
            (0.15, 0.78),
            (0.5, 1.0),
            (0.9, 0.78),
            (0.9, 0.1),
            (0.4, 0.0),
        ]],
        '.' => &[&[
            (0.4, 0.0),
            (0.55, 0.0),
            (0.55, 0.12),
            (0.4, 0.12),
            (0.4, 0.0),
        ]],
        ',' => &[&[(0.5, 0.12), (0.35, -0.12)]],
        '-' => &[&[(0.15, 0.5), (0.85, 0.5)]],
        '/' => &[&[(0.0, 0.0), (1.0, 1.0)]],
        '(' => &[&[(0.7, 1.0), (0.3, 0.5), (0.7, 0.0)]],
        ')' => &[&[(0.3, 1.0), (0.7, 0.5), (0.3, 0.0)]],
        '%' => &[
            &[(0.0, 0.0), (1.0, 1.0)],
            &[
                (0.1, 0.85),
                (0.3, 0.85),
                (0.3, 1.0),
                (0.1, 1.0),
                (0.1, 0.85),
            ],
            &[(0.7, 0.0), (0.9, 0.0), (0.9, 0.15), (0.7, 0.15), (0.7, 0.0)],
        ],
        ':' => &[
            &[
                (0.4, 0.1),
                (0.55, 0.1),
                (0.55, 0.22),
                (0.4, 0.22),
                (0.4, 0.1),
            ],
            &[
                (0.4, 0.62),
                (0.55, 0.62),
                (0.55, 0.74),
                (0.4, 0.74),
                (0.4, 0.62),
            ],
        ],
        '\'' => &[&[(0.5, 1.0), (0.42, 0.78)]],
        '+' => &[&[(0.5, 0.22), (0.5, 0.78)], &[(0.22, 0.5), (0.78, 0.5)]],
        '&' => &[&[
            (1.0, 0.0),
            (0.25, 0.72),
            (0.3, 0.94),
            (0.5, 1.0),
            (0.68, 0.86),
            (0.12, 0.34),
            (0.16, 0.08),
            (0.5, 0.0),
            (0.92, 0.38),
        ]],
        // The euro sign: the 'C' curve of the stroke font plus two cross-bars.
        '€' => &[
            &[(1.0, 0.85), (0.5, 1.0), (0.0, 0.5), (0.5, 0.0), (1.0, 0.15)],
            &[(0.0, 0.62), (0.7, 0.62)],
            &[(0.0, 0.38), (0.7, 0.38)],
        ],
        _ => &[],
    }
}

/// Render `text` as a baseline of glyph polylines, scaled to cap height `size`,
/// starting at `(x, y)` (canvas Y-up) and rotated `angle_deg` degrees CCW about
/// that anchor. Returns one stroked, fill-less [`Shape`] block holding all the
/// strokes (a `Move` per stroke start, `Line`s along it). Empty when `text` has
/// no drawable glyphs.
pub(crate) fn text_path_shape(
    text: &str,
    x: f64,
    y: f64,
    size: f64,
    angle_deg: f64,
    color: [f64; 3],
) -> Option<Block> {
    let (sin, cos) = angle_deg.to_radians().sin_cos();
    // Map a unit-cell point at pen offset `pen` (along the baseline) to canvas.
    let place = |pen: f64, gx: f64, gy: f64| -> (f64, f64) {
        // Local baseline coords (before rotation): X along the text, Y up.
        let lx = pen + gx * size;
        let ly = gy * size;
        (x + lx * cos - ly * sin, y + lx * sin + ly * cos)
    };
    let mut segs = Vec::new();
    let mut pen = 0.0_f64;
    let advance = GLYPH_ADVANCE * size;
    let gap = GLYPH_GAP * size;
    for ch in text.chars() {
        for stroke in glyph(ch) {
            for (i, &(gx, gy)) in stroke.iter().enumerate() {
                let (px, py) = place(pen, gx, gy);
                if i == 0 {
                    segs.push(PathSeg::Move(px, py));
                } else {
                    segs.push(PathSeg::Line(px, py));
                }
            }
        }
        pen += advance + gap;
    }
    if segs.is_empty() {
        return None;
    }
    Some(shape_block(segs, None, Some(color), (size * 0.09).max(0.4)))
}

/// The drawn width of `text` at cap height `size` in the stroke font (points).
pub(crate) fn text_path_width(text: &str, size: f64) -> f64 {
    let n = text.chars().count();
    if n == 0 {
        return 0.0;
    }
    let advance = GLYPH_ADVANCE * size;
    let gap = GLYPH_GAP * size;
    n as f64 * advance + (n - 1) as f64 * gap
}

// ──────────────────────────────── chart rendering ─────────────────────────────

/// Render the whole chart into `out`: a title (if any), the axes + grid, the
/// plotted series for the detected [`ChartKind`], and a legend (when present or
/// when there are multiple series / a pie). The blocks share the chart canvas via
/// their frames.
fn render_chart(chart: &Chart, out: &mut Vec<Block>) {
    // Title at the top of the canvas.
    if !chart.title.is_empty() {
        out.push(label_block(
            &chart.title,
            0.0,
            6.0,
            CHART_W,
            12.0,
            Align::Center,
        ));
    }

    // The one natively rendered combination: Column + Line over shared axes.
    let kinds = combo_plot_kinds(chart);
    if is_column_line_combo(&kinds) {
        render_combo_column_line(chart, out);
        return;
    }

    match chart.kind {
        ChartKind::Column => render_bars(chart, out, false),
        ChartKind::Bar => render_bars(chart, out, true),
        ChartKind::Line => render_line_or_area(chart, out, false),
        ChartKind::Area => render_line_or_area(chart, out, true),
        ChartKind::Scatter => render_scatter(chart, out),
        ChartKind::Bubble => render_bubble(chart, out),
        ChartKind::Radar => render_radar(chart, out, false),
        ChartKind::RadarArea => render_radar(chart, out, true),
        ChartKind::Surface if super::chart_surface::is_renderable(chart) => {
            super::chart_surface::render_surface(chart, out)
        }
        ChartKind::Surface => render_surface_fallback(chart, out),
        ChartKind::Unsupported | ChartKind::Combination => render_unsupported_fallback(chart, out),
        ChartKind::Pie => render_pie(chart, out),
        ChartKind::OfPie => super::chart_ofpie::render_of_pie(chart, out),
        ChartKind::Stock | ChartKind::StockVolume => super::chart_stock::render_stock(chart, out),
        ChartKind::Bar3D => super::chart_3d::render_bar3d(chart, out),
        ChartKind::Line3D => super::chart_3d::render_line3d(chart, out),
        ChartKind::Area3D => super::chart_3d::render_area3d(chart, out),
        ChartKind::Pie3D => super::chart_3d::render_pie3d(chart, out),
    }
}

/// Honest stand-in for `surfaceChart`/`surface3DChart`: no 3D geometry is
/// rendered (never a fake 2D line chart) — a visible signal paragraph names
/// the type; the title (drawn by [`render_chart`]) and the accessible data
/// table carry the rest.
fn render_surface_fallback(chart: &Chart, out: &mut Vec<Block>) {
    let _ = chart;
    out.push(label_block(
        "Surface chart (3D): not rendered by this engine — the series data is preserved as a table.",
        MARGIN_LEFT,
        CHART_H / 2.0,
        CHART_W - MARGIN_LEFT - MARGIN_RIGHT,
        8.0,
        Align::Center,
    ));
}

/// Honest stand-in for plot types this engine does not render at all: an
/// unknown `*Chart` element (named) or a combination of different recognized
/// types. A visible signal says exactly what the chart is; the title (drawn
/// by [`render_chart`]) and the accessible data table carry the data — never
/// a fake line/column geometry.
fn render_unsupported_fallback(chart: &Chart, out: &mut Vec<Block>) {
    let what = match chart.kind {
        ChartKind::Unsupported => chart
            .unsupported_tag
            .as_deref()
            .unwrap_or("unknown chart type")
            .to_string(),
        ChartKind::Combination => "combination chart".to_string(),
        _ => return,
    };
    out.push(label_block(
        &format!("{what}: not rendered by this engine — the series data is preserved as a table."),
        MARGIN_LEFT,
        CHART_H / 2.0,
        CHART_W - MARGIN_LEFT - MARGIN_RIGHT,
        8.0,
        Align::Center,
    ));
}

/// The plot rectangle (where data is drawn) in **canvas Y-up** coordinates:
/// returns `(x0, y0, w, h)` with `(x0, y0)` the lower-left corner.
pub(crate) fn plot_rect() -> (f64, f64, f64, f64) {
    let x0 = MARGIN_LEFT;
    let y0 = MARGIN_BOTTOM;
    let w = CHART_W - MARGIN_LEFT - MARGIN_RIGHT;
    let h = CHART_H - MARGIN_TOP - MARGIN_BOTTOM;
    (x0, y0, w.max(1.0), h.max(1.0))
}

/// Map a value `v` to a Y-up canvas coordinate within the plot's vertical extent,
/// given the value range `(lo, hi)`.
pub(crate) fn map_value_y(v: f64, lo: f64, hi: f64, y0: f64, h: f64) -> f64 {
    let span = (hi - lo).max(f64::MIN_POSITIVE);
    y0 + (v - lo) / span * h
}

/// Which side of its pane a value axis' tick labels go on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AxisLabelSide {
    /// Left of the pane, in the margin (the classic single-plot layout);
    /// the primary axis — it also carries the value-axis title, if any.
    Left,
    /// Inside the pane's right edge: a secondary axis (e.g. the volume pane
    /// of a Volume-* stock chart) whose ticks would otherwise collide with
    /// the primary axis' labels. Never repeats the value-axis title.
    Right,
}

/// Draw the value-axis grid lines + tick labels and the two axis lines, for a
/// vertically-scaled plot (column/line/area). Returns the baseline Y (where
/// `value == 0`, clamped into the plot) in canvas Y-up coordinates.
pub(crate) fn draw_value_axis(chart: &Chart, out: &mut Vec<Block>, lo: f64, hi: f64) -> f64 {
    draw_value_axis_in(chart, out, lo, hi, plot_rect(), AxisLabelSide::Left, false)
}

/// Rect-scoped [`draw_value_axis`]: grid lines, tick labels and axis lines
/// are confined to `rect` — `(x0, y0, w, h)` in canvas Y-up points — so a
/// multi-pane plot (Volume-* stock charts) gets one independent axis per
/// pane and no grid line crosses the gutter between panes. With
/// `bound_ticks`, ticks (and their labels, under the same condition) are
/// restricted to `lo <= t <= hi` so none ever maps outside its own pane;
/// without it the classic half-step tick margin applies (unchanged global
/// behaviour for every other chart). A deleted single value axis retains its
/// grid lines but omits its labels, axis stroke and title. A deleted category
/// axis also omits the bottom category stroke.
pub(crate) fn draw_value_axis_in(
    chart: &Chart,
    out: &mut Vec<Block>,
    lo: f64,
    hi: f64,
    rect: (f64, f64, f64, f64),
    side: AxisLabelSide,
    bound_ticks: bool,
) -> f64 {
    let major_unit = explicit_value_axis_major_unit(chart, (lo, hi));
    let value_axis_deleted = value_axis_is_deleted(chart);
    let value_tick_labels_hidden = value_tick_labels_hidden(chart);
    let value_tick_mark = value_tick_mark(chart);
    let bound_ticks =
        bound_ticks || major_unit.is_some() || explicit_bar_value_range(chart, (lo, hi)).is_some();
    let (x0, y0, w, h) = rect;
    let step = major_unit.unwrap_or_else(|| nice_step(hi - lo, 5));
    // First tick at or below `lo`, last at or above `hi`.
    let start = (lo / step).floor() * step;
    let tick_tolerance = (step * 1e-9).min((hi - lo).abs() * 1e-9);
    let mut t = start;
    while t <= hi + step * 0.5 {
        let draw = if bound_ticks {
            t >= lo - tick_tolerance && t <= hi + tick_tolerance
        } else {
            t >= lo - step * 0.5
        };
        if draw {
            let y = map_value_y(t, lo, hi, y0, h);
            // Grid line across the pane.
            out.push(line_shape(x0, y, x0 + w, y, GRID_RGB, 0.5));
            if let Some(mode) = value_tick_mark {
                let axis_x = match side {
                    AxisLabelSide::Left => x0,
                    AxisLabelSide::Right => x0 + w,
                };
                let outward = if side == AxisLabelSide::Left {
                    -3.0
                } else {
                    3.0
                };
                let (tx0, tx1) = match mode {
                    TickMark::In => (axis_x, axis_x - outward),
                    TickMark::Out => (axis_x, axis_x + outward),
                    TickMark::Cross => (axis_x - 3.0, axis_x + 3.0),
                };
                out.push(line_shape(tx0, y, tx1, y, AXIS_RGB, 1.0));
            }
            // Tick label (Y-down top from the Y-up tick).
            if !value_axis_deleted && !value_tick_labels_hidden {
                let y_top = CHART_H - y - 5.0;
                let (lx, lw) = match side {
                    AxisLabelSide::Left => (2.0, MARGIN_LEFT - 6.0),
                    AxisLabelSide::Right => (x0 + w - 44.0, 40.0),
                };
                out.push(label_block(&fmt_num(t), lx, y_top, lw, 8.0, Align::Right));
            }
        }
        t += step;
    }
    // Axis lines: left (value) and bottom (category); a right-side axis also
    // closes the pane on the right.
    if !value_axis_deleted {
        out.push(line_shape(x0, y0, x0, y0 + h, AXIS_RGB, 1.0));
    }
    if side == AxisLabelSide::Right && !value_axis_deleted {
        out.push(line_shape(x0 + w, y0, x0 + w, y0 + h, AXIS_RGB, 1.0));
    }
    if !category_axis_is_deleted(chart) {
        out.push(line_shape(x0, y0, x0 + w, y0, AXIS_RGB, 1.0));
    }
    // Value-axis title (primary axis only): a text path rotated −90° (reading
    // bottom-to-top) along the left margin, centred against the pane height.
    if side == AxisLabelSide::Left && !value_axis_deleted && !chart.val_axis_title.is_empty() {
        let size = 8.0;
        // The rotated baseline runs upward; centre the title over the plot by
        // starting it half its drawn width below the plot midpoint.
        let drawn = text_path_width(&chart.val_axis_title, size);
        let start_y = y0 + (h - drawn) / 2.0;
        // Anchor near the left edge; the cells extend rightward (−90° ⇒ +X→−Y
        // local maps to up the page), so place the baseline a touch in from x=0.
        let anchor_x = 9.0;
        if let Some(b) = text_path_shape(
            &chart.val_axis_title,
            anchor_x,
            start_y,
            size,
            90.0,
            AXIS_RGB,
        ) {
            out.push(b);
        }
    }
    map_value_y(0.0_f64.clamp(lo, hi), lo, hi, y0, h)
}

/// Place the category labels under the plot, one per category slot, centred in
/// each slot. Used by column/line/area/radar.
pub(crate) fn draw_category_labels(cats: &[String], out: &mut Vec<Block>) {
    draw_category_labels_with_skip(cats, out, 1, 1.0);
}

fn draw_category_labels_with_skip(cats: &[String], out: &mut Vec<Block>, skip: usize, offset: f64) {
    let (x0, _y0, w, _h) = plot_rect();
    let n = cats.len().max(1);
    let slot = w / n as f64;
    let y_top = CHART_H - MARGIN_BOTTOM + 3.0 * offset;
    for (i, c) in cats.iter().enumerate() {
        if i % skip != 0 {
            continue;
        }
        let cx = x0 + slot * (i as f64 + 0.5);
        out.push(label_block(
            c,
            cx - slot / 2.0,
            y_top,
            slot,
            8.0,
            Align::Center,
        ));
    }
}

fn draw_chart_category_labels(chart: &Chart, cats: &[String], out: &mut Vec<Block>) {
    if !category_axis_is_deleted(chart) && !category_tick_labels_hidden(chart) {
        draw_category_labels_with_skip(
            cats,
            out,
            category_label_skip(chart),
            category_label_offset(chart),
        );
    }
}

fn draw_category_tick_marks(chart: &Chart, n_cat: usize, horizontal: bool, out: &mut Vec<Block>) {
    let Some((mode, skip)) = category_tick_mark(chart) else {
        return;
    };
    let (x0, y0, w, h) = plot_rect();
    let slot = if horizontal {
        h / n_cat as f64
    } else {
        w / n_cat as f64
    };
    for index in (0..=n_cat).step_by(skip) {
        if horizontal {
            let y = y0 + slot * (n_cat - index) as f64;
            let (tx0, tx1) = match mode {
                TickMark::In => (x0, x0 + 3.0),
                TickMark::Out => (x0, x0 - 3.0),
                TickMark::Cross => (x0 - 3.0, x0 + 3.0),
            };
            out.push(line_shape(tx0, y, tx1, y, AXIS_RGB, 1.0));
        } else {
            let x = x0 + slot * index as f64;
            let (ty0, ty1) = match mode {
                TickMark::In => (y0, y0 + 3.0),
                TickMark::Out => (y0, y0 - 3.0),
                TickMark::Cross => (y0 - 3.0, y0 + 3.0),
            };
            out.push(line_shape(x, ty0, x, ty1, AXIS_RGB, 1.0));
        }
    }
}

/// Bar / column renderer (clustered and stacked). `horizontal` swaps the axes
/// (a `c:barChart` with `barDir=bar`). Draws axes, the bars per category/series,
/// and a legend.
fn render_bars(chart: &Chart, out: &mut Vec<Block>, horizontal: bool) {
    let cats = chart.categories();
    let (lo, hi) = value_range(chart);
    let (x0, y0, w, h) = plot_rect();
    let n_cat = chart.cat_count().max(1);
    let n_ser = chart.series.len().max(1);
    let stacked = matches!(chart.grouping, Grouping::Stacked | Grouping::PercentStacked);
    let percent = matches!(chart.grouping, Grouping::PercentStacked);
    // Data labels placed so far (for the best-effort overlap nudge).
    let mut placed: Vec<Rect> = Vec::new();
    draw_category_tick_marks(chart, n_cat, horizontal, out);

    if horizontal {
        // Horizontal bars: value runs along X, categories down Y.
        // Draw a vertical grid + value labels along the bottom, category labels at
        // the left.
        let major_unit = explicit_value_axis_major_unit(chart, (lo, hi));
        let value_axis_deleted = value_axis_is_deleted(chart);
        let value_tick_labels_hidden = value_tick_labels_hidden(chart);
        let value_tick_mark = value_tick_mark(chart);
        let category_axis_deleted = category_axis_is_deleted(chart);
        let category_tick_labels_hidden = category_tick_labels_hidden(chart);
        let category_label_skip = category_label_skip(chart);
        let category_label_offset = category_label_offset(chart);
        let bound_ticks =
            major_unit.is_some() || explicit_bar_value_range(chart, (lo, hi)).is_some();
        let step = major_unit.unwrap_or_else(|| nice_step(hi - lo, 5));
        let start = (lo / step).floor() * step;
        let tick_tolerance = (step * 1e-9).min((hi - lo).abs() * 1e-9);
        let mut t = start;
        while t <= hi + step * 0.5 {
            let draw = if bound_ticks {
                t >= lo - tick_tolerance && t <= hi + tick_tolerance
            } else {
                t >= lo - step * 0.5
            };
            if draw {
                let vx = map_value_x(t, lo, hi, x0, w);
                out.push(line_shape(vx, y0, vx, y0 + h, GRID_RGB, 0.5));
                if let Some(mode) = value_tick_mark {
                    let (ty0, ty1) = match mode {
                        TickMark::In => (y0, y0 + 3.0),
                        TickMark::Out => (y0, y0 - 3.0),
                        TickMark::Cross => (y0 - 3.0, y0 + 3.0),
                    };
                    out.push(line_shape(vx, ty0, vx, ty1, AXIS_RGB, 1.0));
                }
                if !value_axis_deleted && !value_tick_labels_hidden {
                    out.push(label_block(
                        &fmt_num(t),
                        vx - 18.0,
                        CHART_H - MARGIN_BOTTOM + 3.0,
                        36.0,
                        8.0,
                        Align::Center,
                    ));
                }
            }
            t += step;
        }
        if !category_axis_deleted {
            out.push(line_shape(x0, y0, x0, y0 + h, AXIS_RGB, 1.0));
        }
        if !value_axis_deleted {
            out.push(line_shape(x0, y0, x0 + w, y0, AXIS_RGB, 1.0));
        }
        // Horizontal bars: the category axis is the vertical (left) one — its
        // title is rotated along the left margin; the value axis is the bottom
        // X axis — its title is centred below the value labels.
        if !category_axis_deleted {
            draw_cat_axis_title(chart, out, true);
        }
        if !value_axis_deleted {
            draw_val_axis_title_below(chart, out);
        }

        let slot = h / n_cat as f64;
        let baseline_x = map_value_x(0.0_f64.clamp(lo, hi), lo, hi, x0, w);
        for c in 0..n_cat {
            // Category labels at the left, centred in the slot.
            let cy_up = y0 + slot * (n_cat as f64 - 1.0 - c as f64 + 0.5);
            if !category_axis_deleted
                && !category_tick_labels_hidden
                && c % category_label_skip == 0
            {
                if let Some(label) = cats.get(c) {
                    out.push(label_block(
                        label,
                        2.0,
                        CHART_H - cy_up - 5.0,
                        (MARGIN_LEFT - 2.0 - 4.0 * category_label_offset).max(1.0),
                        8.0,
                        Align::Right,
                    ));
                }
            }
            if stacked {
                let total: f64 = if percent {
                    chart
                        .series
                        .iter()
                        .map(|s| s.values.get(c).copied().unwrap_or(0.0).max(0.0))
                        .sum::<f64>()
                        .max(f64::MIN_POSITIVE)
                } else {
                    1.0
                };
                let mut acc: f64 = 0.0;
                let bh = slot * 0.7;
                let by = cy_up - bh / 2.0;
                for (si, s) in chart.series.iter().enumerate() {
                    let raw = s.values.get(c).copied().unwrap_or(0.0);
                    let v = if percent { raw / total } else { raw };
                    let x_from = map_value_x(acc.clamp(lo, hi), lo, hi, x0, w);
                    let x_to = map_value_x((acc + v).clamp(lo, hi), lo, hi, x0, w);
                    let bx = x_from.min(x_to);
                    let bw = (x_to - x_from).abs();
                    out.push(rect_shape(
                        bx,
                        by,
                        bw,
                        bh,
                        Some(series_color(si)),
                        Some([1.0, 1.0, 1.0]),
                        0.5,
                    ));
                    // Segment labels default to the centre and honour the
                    // inside-end/inside-base positions of stacked bars.
                    if let Some(text) = data_label(chart, si, c, raw, &cats) {
                        let position = chart
                            .point_label(si, c)
                            .and_then(|(_, _, _, position)| position)
                            .unwrap_or(DataLabelPosition::Center);
                        let (label_x, align) = match position {
                            DataLabelPosition::InsideEnd if v >= 0.0 => (x_to - 43.0, Align::Right),
                            DataLabelPosition::InsideEnd => (x_to + 3.0, Align::Left),
                            DataLabelPosition::InsideBase if v >= 0.0 => {
                                (x_from + 3.0, Align::Left)
                            }
                            DataLabelPosition::InsideBase => (x_from - 43.0, Align::Right),
                            _ => ((x_from + x_to) / 2.0 - 20.0, Align::Center),
                        };
                        push_data_label(
                            out,
                            &mut placed,
                            &text,
                            label_x,
                            CHART_H - cy_up - DATA_LABEL_SIZE * 0.7,
                            40.0,
                            align,
                        );
                    }
                    acc += v;
                }
            } else {
                let group_h = slot * 0.8;
                let bar_h = group_h / n_ser as f64;
                for (si, s) in chart.series.iter().enumerate() {
                    let v = s.values.get(c).copied().unwrap_or(0.0);
                    let x_to = map_value_x(v.clamp(lo, hi), lo, hi, x0, w);
                    let bx = baseline_x.min(x_to);
                    let bw = (x_to - baseline_x).abs();
                    let by = cy_up - group_h / 2.0 + bar_h * si as f64;
                    out.push(rect_shape(
                        bx,
                        by,
                        bw,
                        bar_h * 0.9,
                        Some(series_color(si)),
                        None,
                        0.0,
                    ));
                    // Place the value label according to `c:dLblPos`; the
                    // default remains just past the bar's free end.
                    if let Some(text) = data_label(chart, si, c, v, &cats) {
                        let y_top = CHART_H - (by + bar_h * 0.45) - DATA_LABEL_SIZE * 0.7;
                        // Exterior labels keep the previous canvas clamp.
                        let position = chart
                            .point_label(si, c)
                            .and_then(|(_, _, _, position)| position)
                            .unwrap_or(DataLabelPosition::OutsideEnd);
                        let (label_x, align) = match position {
                            DataLabelPosition::InsideEnd if v >= 0.0 => (x_to - 49.0, Align::Right),
                            DataLabelPosition::InsideEnd => (x_to + 3.0, Align::Left),
                            DataLabelPosition::InsideBase if v >= 0.0 => {
                                (baseline_x + 3.0, Align::Left)
                            }
                            DataLabelPosition::InsideBase => (baseline_x - 49.0, Align::Right),
                            DataLabelPosition::Center => {
                                ((baseline_x + x_to) / 2.0 - 23.0, Align::Center)
                            }
                            _ if v >= 0.0 => ((x_to + 3.0).min(CHART_W - 48.0), Align::Left),
                            _ => ((x_to - 49.0).max(2.0), Align::Right),
                        };
                        push_data_label(out, &mut placed, &text, label_x, y_top, 46.0, align);
                    }
                }
            }
        }
    } else {
        // Vertical columns.
        let baseline = draw_value_axis(chart, out, lo, hi);
        draw_chart_category_labels(chart, &cats, out);
        if !category_axis_is_deleted(chart) {
            draw_cat_axis_title(chart, out, false);
        }
        let slot = w / n_cat as f64;
        for c in 0..n_cat {
            let cx = x0 + slot * c as f64;
            if stacked {
                let total: f64 = if percent {
                    chart
                        .series
                        .iter()
                        .map(|s| s.values.get(c).copied().unwrap_or(0.0).max(0.0))
                        .sum::<f64>()
                        .max(f64::MIN_POSITIVE)
                } else {
                    1.0
                };
                let bw = slot * 0.7;
                let bx = cx + (slot - bw) / 2.0;
                let mut acc: f64 = 0.0;
                for (si, s) in chart.series.iter().enumerate() {
                    let raw = s.values.get(c).copied().unwrap_or(0.0);
                    let v = if percent { raw / total } else { raw };
                    let y_from = map_value_y(acc.clamp(lo, hi), lo, hi, y0, h);
                    let y_to = map_value_y((acc + v).clamp(lo, hi), lo, hi, y0, h);
                    let by = y_from.min(y_to);
                    let bh = (y_to - y_from).abs();
                    out.push(rect_shape(
                        bx,
                        by,
                        bw,
                        bh,
                        Some(series_color(si)),
                        Some([1.0, 1.0, 1.0]),
                        0.5,
                    ));
                    // Segment labels default to the centre and honour the
                    // inside-end/inside-base positions of stacked columns.
                    if let Some(text) = data_label(chart, si, c, raw, &cats) {
                        let position = chart
                            .point_label(si, c)
                            .and_then(|(_, _, _, position)| position)
                            .unwrap_or(DataLabelPosition::Center);
                        let label_h = DATA_LABEL_SIZE * 1.4;
                        let label_y = match position {
                            DataLabelPosition::InsideEnd if v >= 0.0 => CHART_H - y_to + 2.0,
                            DataLabelPosition::InsideEnd => CHART_H - y_to - label_h - 2.0,
                            DataLabelPosition::InsideBase if v >= 0.0 => {
                                CHART_H - y_from - label_h - 2.0
                            }
                            DataLabelPosition::InsideBase => CHART_H - y_from + 2.0,
                            _ => CHART_H - (y_from + y_to) / 2.0 - DATA_LABEL_SIZE * 0.7,
                        };
                        push_data_label(
                            out,
                            &mut placed,
                            &text,
                            bx + bw / 2.0 - 20.0,
                            label_y,
                            40.0,
                            Align::Center,
                        );
                    }
                    acc += v;
                }
            } else {
                let group_w = slot * 0.8;
                let bar_w = group_w / n_ser as f64;
                for (si, s) in chart.series.iter().enumerate() {
                    let v = s.values.get(c).copied().unwrap_or(0.0);
                    let y_to = map_value_y(v.clamp(lo, hi), lo, hi, y0, h);
                    let by = baseline.min(y_to);
                    let bh = (y_to - baseline).abs();
                    let bx = cx + (slot - group_w) / 2.0 + bar_w * si as f64;
                    out.push(rect_shape(
                        bx,
                        by,
                        bar_w * 0.9,
                        bh,
                        Some(series_color(si)),
                        None,
                        0.0,
                    ));
                    // Place the value label according to `c:dLblPos`; the
                    // default remains just past the column's free end.
                    if let Some(text) = data_label(chart, si, c, v, &cats) {
                        let position = chart
                            .point_label(si, c)
                            .and_then(|(_, _, _, position)| position)
                            .unwrap_or(DataLabelPosition::OutsideEnd);
                        let label_h = DATA_LABEL_SIZE * 1.4;
                        let end_y = CHART_H - y_to;
                        let base_y = CHART_H - baseline;
                        let y_top = match position {
                            DataLabelPosition::InsideEnd if v >= 0.0 => end_y + 2.0,
                            DataLabelPosition::InsideEnd => end_y - label_h - 2.0,
                            DataLabelPosition::InsideBase if v >= 0.0 => base_y - label_h - 2.0,
                            DataLabelPosition::InsideBase => base_y + 2.0,
                            DataLabelPosition::Center => {
                                CHART_H - (baseline + y_to) / 2.0 - label_h / 2.0
                            }
                            _ if v >= 0.0 => end_y - 2.0 - label_h,
                            _ => end_y + 2.0,
                        };
                        push_data_label(
                            out,
                            &mut placed,
                            &text,
                            bx + bar_w * 0.45 - 20.0,
                            y_top,
                            40.0,
                            Align::Center,
                        );
                    }
                }
            }
        }
    }

    draw_legend(chart, out, &cats);
}

/// Map a value `v` to an X canvas coordinate within the plot's horizontal extent
/// (used by the horizontal-bar and scatter renderers).
fn map_value_x(v: f64, lo: f64, hi: f64, x0: f64, w: f64) -> f64 {
    let span = (hi - lo).max(f64::MIN_POSITIVE);
    x0 + (v - lo) / span * w
}

/// Native Column+Line combination renderer: ONE value axis, ONE category
/// axis, ONE legend. The column series' bars are grouped per category (the
/// vertical-bar layout, colours by global series index), then each line
/// series' polyline and point markers are drawn on top with their real
/// values and colours — never fused into a single plot type.
fn render_combo_column_line(chart: &Chart, out: &mut Vec<Block>) {
    let cats = chart.categories();
    let (lo, hi) = value_range(chart);
    let (x0, y0, w, h) = plot_rect();
    let baseline = draw_value_axis(chart, out, lo, hi);
    draw_category_labels(&cats, out);
    draw_cat_axis_title(chart, out, false);

    let n_cat = chart.cat_count().max(1);
    let slot = w / n_cat as f64;
    let column_indices: Vec<usize> = chart
        .series
        .iter()
        .enumerate()
        .filter(|(_, s)| s.combo_kind == Some(ChartKind::Column))
        .map(|(i, _)| i)
        .collect();
    let n_col = column_indices.len().max(1);
    let group_w = slot * 0.8;
    let bar_w = group_w / n_col as f64;
    for c in 0..n_cat {
        let cx = x0 + slot * c as f64;
        for (gi, si) in column_indices.iter().enumerate() {
            let s = &chart.series[*si];
            let v = s.values.get(c).copied().unwrap_or(0.0);
            let y_to = map_value_y(v, lo, hi, y0, h);
            let by = baseline.min(y_to);
            let bh = (y_to - baseline).abs();
            let bx = cx + (slot - group_w) / 2.0 + bar_w * gi as f64;
            out.push(rect_shape(
                bx,
                by,
                bar_w * 0.9,
                bh,
                Some(series_color(*si)),
                None,
                0.0,
            ));
        }
    }
    // Line series on top: polyline + markers at slot centres.
    for (gi, s) in chart.series.iter().enumerate() {
        if s.combo_kind != Some(ChartKind::Line) {
            continue;
        }
        let color = series_color(gi);
        let mut pts: Vec<(f64, f64)> = Vec::new();
        for (i, &v) in s.values.iter().enumerate() {
            pts.push((x0 + slot * (i as f64 + 0.5), map_value_y(v, lo, hi, y0, h)));
        }
        if pts.is_empty() {
            continue;
        }
        let mut segs = Vec::with_capacity(pts.len());
        segs.push(PathSeg::Move(pts[0].0, pts[0].1));
        for &(x, y) in &pts[1..] {
            segs.push(PathSeg::Line(x, y));
        }
        out.push(shape_block(segs, None, Some(color), 1.5));
        for &(x, y) in &pts {
            out.push(marker_shape(x, y, 2.0, color));
        }
    }

    draw_legend(chart, out, &cats);
}

/// Line / area renderer. `area` fills under each series' polyline. Categories are
/// laid out evenly along X; values scale to the shared range.
fn render_line_or_area(chart: &Chart, out: &mut Vec<Block>, area: bool) {
    let cats = chart.categories();
    let (lo, hi) = value_range(chart);
    let (x0, y0, w, h) = plot_rect();
    let baseline = draw_value_axis(chart, out, lo, hi);
    draw_chart_category_labels(chart, &cats, out);
    if !category_axis_is_deleted(chart) {
        draw_cat_axis_title(chart, out, false);
    }
    draw_category_tick_marks(chart, chart.cat_count().max(1), false, out);
    // Data labels placed so far (for the best-effort overlap nudge).
    let mut placed: Vec<Rect> = Vec::new();

    let n_cat = chart.cat_count().max(1);
    // Point at the centre of each category slot.
    let px = |i: usize| -> f64 {
        let slot = w / n_cat as f64;
        x0 + slot * (i as f64 + 0.5)
    };

    for (si, s) in chart.series.iter().enumerate() {
        let color = series_color(si);
        let mut pts: Vec<(f64, f64)> = Vec::new();
        for (i, &v) in s.values.iter().enumerate() {
            pts.push((px(i), map_value_y(v, lo, hi, y0, h)));
        }
        if pts.is_empty() {
            continue;
        }
        if area {
            // Filled region: along the points, then back along the baseline.
            let mut segs = Vec::with_capacity(pts.len() + 3);
            segs.push(PathSeg::Move(pts[0].0, baseline));
            for &(x, y) in &pts {
                segs.push(PathSeg::Line(x, y));
            }
            segs.push(PathSeg::Line(pts[pts.len() - 1].0, baseline));
            segs.push(PathSeg::Close);
            // Lighten the fill so overlapping areas remain legible.
            out.push(shape_block(
                segs,
                Some(lighten(color, 0.45)),
                Some(color),
                1.0,
            ));
        }
        // The polyline itself (always drawn, also atop an area fill).
        let mut segs = Vec::with_capacity(pts.len());
        segs.push(PathSeg::Move(pts[0].0, pts[0].1));
        for &(x, y) in &pts[1..] {
            segs.push(PathSeg::Line(x, y));
        }
        out.push(shape_block(segs, None, Some(color), 1.5));
        // Point markers.
        for &(x, y) in &pts {
            out.push(marker_shape(x, y, 2.0, color));
        }
        // Data-value labels just above the points.
        for (i, (&(x, y), &v)) in pts.iter().zip(&s.values).enumerate() {
            if let Some(text) = data_label(chart, si, i, v, &cats) {
                let show_legend_key = chart
                    .point_label(si, i)
                    .map(|(flags, _, _, _)| flags.show_legend_key)
                    .unwrap_or(false);
                let position = chart
                    .point_label(si, i)
                    .and_then(|(_, _, _, position)| position)
                    .unwrap_or(DataLabelPosition::Top);
                let position = if area && position != DataLabelPosition::Center {
                    DataLabelPosition::Top
                } else {
                    position
                };
                let (label_x, label_y) = data_label_coordinates(x, y, position);
                push_centered_data_label_with_key(
                    out,
                    &mut placed,
                    &text,
                    label_x,
                    label_y,
                    40.0,
                    (!area && show_legend_key).then_some(color),
                );
            }
        }
    }

    draw_legend(chart, out, &cats);
}

/// Radius cap (points) of the largest bubble. Excel scales the biggest bubble
/// to a small fraction of the plot (its exact default is not specified); the
/// spec-driven part is the area proportionality across bubbles, which the
/// ratio in [`bubble_radius`] carries.
const BUBBLE_MAX_RADIUS: f64 = 12.0;

/// Bubble radius for `size` given the series' maximum `max_size`, following
/// Excel's default "size represents **area**" policy: the radius grows with
/// the square root of the size ratio. Degenerate inputs (non-finite or
/// non-positive size or max) yield 0 — no bubble, never an invented one.
fn bubble_radius(size: f64, max_size: f64) -> f64 {
    if !size.is_finite() || !max_size.is_finite() || size <= 0.0 || max_size <= 0.0 {
        return 0.0;
    }
    BUBBLE_MAX_RADIUS * (size / max_size).sqrt()
}

/// Bubble radius under the alternative `sizeRepresents="w"` policy: the
/// *diameter* is proportional to the size value, so the radius grows linearly
/// with the ratio. Same degenerate-input guards as [`bubble_radius`].
fn bubble_radius_width(size: f64, max_size: f64) -> f64 {
    if !size.is_finite() || !max_size.is_finite() || size <= 0.0 || max_size <= 0.0 {
        return 0.0;
    }
    BUBBLE_MAX_RADIUS * (size / max_size)
}

/// A circle of radius `r` around `(cx, cy)` as four closed cubic-arc segments
/// (canvas Y-up).
fn circle_segments(cx: f64, cy: f64, r: f64) -> Vec<PathSeg> {
    let mut segs = Vec::with_capacity(6);
    segs.push(PathSeg::Move(cx + r, cy));
    let mut a0 = 0.0;
    for _ in 0..4 {
        let a1 = a0 + std::f64::consts::FRAC_PI_2;
        arc_to(&mut segs, cx, cy, r, a0, a1);
        a0 = a1;
    }
    segs.push(PathSeg::Close);
    segs
}

/// Bubble renderer: a scatter layout (both axes are value axes) whose point
/// marks are circles sized by the series' `sizes` — area-proportional per
/// Excel's default policy, diameter-proportional under `sizeRepresents="w"`,
/// all scaled by `bubbleScale`. Points with a missing, non-finite or
/// non-positive size draw no bubble — never an invented one.
fn render_bubble(chart: &Chart, out: &mut Vec<Block>) {
    let (x0, y0, w, h) = plot_rect();
    let mut xlo = f64::INFINITY;
    let mut xhi = f64::NEG_INFINITY;
    let mut ylo = 0.0_f64;
    let mut yhi = 0.0_f64;
    let mut max_size = 0.0_f64;
    for s in &chart.series {
        for &x in &s.x_values {
            xlo = xlo.min(x);
            xhi = xhi.max(x);
        }
        for &y in &s.values {
            ylo = ylo.min(y);
            yhi = yhi.max(y);
        }
        for &size in &s.sizes {
            if size.is_finite() && size > 0.0 {
                max_size = max_size.max(size);
            }
        }
    }
    let has_x = xlo.is_finite() && xhi.is_finite();
    if !has_x {
        // No explicit X — index the points 1..n (the scatter fallback).
        xlo = 1.0;
        xhi = chart.cat_count().max(1) as f64;
    }
    if (xhi - xlo).abs() < f64::EPSILON {
        xhi = xlo + 1.0;
    }
    if (yhi - ylo).abs() < f64::EPSILON {
        yhi = ylo + 1.0;
    }

    let _ = draw_value_axis(chart, out, ylo, yhi);

    // X axis: category labels when X is index-based, else numeric ticks (the
    // scatter renderer's layout).
    let cats = chart.categories();
    let cats_no_x = !has_x && !cats.is_empty();
    if cats_no_x {
        draw_category_labels(&cats, out);
    } else {
        let xstep = nice_step(xhi - xlo, 5);
        let start = (xlo / xstep).floor() * xstep;
        let mut t = start;
        while t <= xhi + xstep * 0.5 {
            if t >= xlo - xstep * 0.5 {
                let vx = map_value_x(t, xlo, xhi, x0, w);
                out.push(line_shape(vx, y0, vx, y0 + h, GRID_RGB, 0.5));
                out.push(label_block(
                    &fmt_num(t),
                    vx - 18.0,
                    CHART_H - MARGIN_BOTTOM + 3.0,
                    36.0,
                    8.0,
                    Align::Center,
                ));
            }
            t += xstep;
        }
    }

    let n_slot = chart.cat_count().max(1);
    let slot = w / n_slot as f64;
    // Sizing policy: area (default, √ ratio) or width (`sizeRepresents="w"`,
    // linear ratio); `bubbleScale` scales the diameter (factor pct/100, spec
    // range 0–300 %, clamped — a negative scale yields no bubble, never a
    // negative radius). Non-finite input is malformed and uses the default.
    let scale = chart
        .bubble_scale_pct
        .filter(|pct| pct.is_finite())
        .map_or(1.0, |pct| pct.clamp(0.0, 300.0) / 100.0);
    let mut placed = Vec::new();
    for (si, s) in chart.series.iter().enumerate() {
        let color = series_color(si);
        for (i, &y) in s.values.iter().enumerate() {
            let size = s.sizes.get(i).copied().unwrap_or(f64::NAN);
            let r = if chart.size_is_width {
                bubble_radius_width(size, max_size)
            } else {
                bubble_radius(size, max_size)
            } * scale;
            if r <= 0.0 {
                continue;
            }
            let cx = if cats_no_x {
                x0 + slot * (i as f64 + 0.5)
            } else {
                let xv = s.x_values.get(i).copied().unwrap_or((i + 1) as f64);
                map_value_x(xv, xlo, xhi, x0, w)
            };
            let cy = map_value_y(y, ylo, yhi, y0, h);
            out.push(shape_block(
                circle_segments(cx, cy, r),
                Some(lighten(color, 0.25)),
                Some(color),
                1.0,
            ));
            if let Some(text) = data_label(chart, si, i, y, &cats) {
                let position = chart
                    .point_label(si, i)
                    .and_then(|(_, _, _, position)| position)
                    .unwrap_or(DataLabelPosition::Top);
                let (label_x, label_y) = data_label_coordinates_with_gap(cx, cy, position, r + 4.0);
                push_data_label(
                    out,
                    &mut placed,
                    &text,
                    label_x,
                    label_y,
                    40.0,
                    Align::Center,
                );
            }
        }
    }

    draw_legend(chart, out, &cats);
}

/// Scatter renderer: each series is a cloud of point marks at `(xVal, yVal)`.
/// Both axes are value axes scaled to the data extents.
fn render_scatter(chart: &Chart, out: &mut Vec<Block>) {
    let (x0, y0, w, h) = plot_rect();
    // X range from x_values, Y range from values.
    let mut xlo = f64::INFINITY;
    let mut xhi = f64::NEG_INFINITY;
    let mut ylo = 0.0_f64;
    let mut yhi = 0.0_f64;
    for s in &chart.series {
        for &x in &s.x_values {
            xlo = xlo.min(x);
            xhi = xhi.max(x);
        }
        for &y in &s.values {
            ylo = ylo.min(y);
            yhi = yhi.max(y);
        }
    }
    let has_x = xlo.is_finite() && xhi.is_finite();
    if !has_x {
        // No explicit X — index the points 1..n.
        xlo = 1.0;
        xhi = chart.cat_count().max(1) as f64;
    }
    if (xhi - xlo).abs() < f64::EPSILON {
        xhi = xlo + 1.0;
    }
    if (yhi - ylo).abs() < f64::EPSILON {
        yhi = ylo + 1.0;
    }

    // Y grid + labels.
    let _ = draw_value_axis(chart, out, ylo, yhi);

    // X axis. With explicit X values it is a "nice"-stepped numeric value axis.
    // Without X values but WITH categories, the points are evenly spaced and the
    // axis shows the category text (not a bare integer index). With neither, fall
    // back to numeric index ticks.
    let cats = chart.categories();
    let cats_no_x = !has_x && !cats.is_empty();
    if cats_no_x {
        // Evenly-spaced category labels under the plot (the same slot layout the
        // markers use, since points without X are placed at indices 1..n which
        // map across the plot width).
        draw_category_labels(&cats, out);
    } else {
        let xstep = nice_step(xhi - xlo, 5);
        let start = (xlo / xstep).floor() * xstep;
        let mut t = start;
        while t <= xhi + xstep * 0.5 {
            if t >= xlo - xstep * 0.5 {
                let vx = map_value_x(t, xlo, xhi, x0, w);
                out.push(line_shape(vx, y0, vx, y0 + h, GRID_RGB, 0.5));
                out.push(label_block(
                    &fmt_num(t),
                    vx - 18.0,
                    CHART_H - MARGIN_BOTTOM + 3.0,
                    36.0,
                    8.0,
                    Align::Center,
                ));
            }
            t += xstep;
        }
    }

    // Number of category slots (used to centre points when X is index-based).
    let n_slot = chart.cat_count().max(1);
    let slot = w / n_slot as f64;
    let mut placed = Vec::new();
    for (si, s) in chart.series.iter().enumerate() {
        let color = series_color(si);
        for (i, &y) in s.values.iter().enumerate() {
            let cx = if cats_no_x {
                // Place at the centre of category slot `i`, matching the labels.
                x0 + slot * (i as f64 + 0.5)
            } else {
                let xv = s.x_values.get(i).copied().unwrap_or((i + 1) as f64);
                map_value_x(xv, xlo, xhi, x0, w)
            };
            let cy = map_value_y(y, ylo, yhi, y0, h);
            out.push(marker_shape(cx, cy, 2.5, color));
            if let Some(text) = data_label(chart, si, i, y, &cats) {
                let show_legend_key = chart
                    .point_label(si, i)
                    .map(|(flags, _, _, _)| flags.show_legend_key)
                    .unwrap_or(false);
                let position = chart
                    .point_label(si, i)
                    .and_then(|(_, _, _, position)| position)
                    .unwrap_or(DataLabelPosition::Top);
                let (label_x, label_y) = data_label_coordinates(cx, cy, position);
                push_centered_data_label_with_key(
                    out,
                    &mut placed,
                    &text,
                    label_x,
                    label_y,
                    40.0,
                    show_legend_key.then_some(color),
                );
            }
        }
    }

    draw_legend(chart, out, &cats);
}

/// Radar renderer: each category is an axis radiating from the centre; each
/// series becomes a closed polygon connecting its per-category values.
/// Radar renderer: spokes + concentric rings + one polygon per series.
/// `filled` (`RadarArea`, BIFF `RadarArea` record, OOXML
/// `radarStyle="filled"`) fills the series polygon with the lightened series
/// colour; the standard/marker styles draw the outline only — Excel's own
/// distinction, so a standard radar is never silently filled.
fn render_radar(chart: &Chart, out: &mut Vec<Block>, filled: bool) {
    let (x0, y0, w, h) = plot_rect();
    let cx = x0 + w / 2.0;
    let cy = y0 + h / 2.0;
    let radius = w.min(h) / 2.0 * 0.85;
    let n_cat = chart.cat_count().max(1);
    let (_lo, hi) = value_range(chart);
    let hi = hi.max(f64::MIN_POSITIVE);

    // Spoke for each category (Y-up). Angles start at the top, clockwise.
    let angle = |i: usize| -> f64 {
        let frac = i as f64 / n_cat as f64;
        std::f64::consts::FRAC_PI_2 - frac * std::f64::consts::TAU
    };
    let cats = chart.categories();
    for i in 0..n_cat {
        let a = angle(i);
        let ex = cx + radius * a.cos();
        let ey = cy + radius * a.sin();
        out.push(line_shape(cx, cy, ex, ey, GRID_RGB, 0.5));
        // Category label just past the spoke end.
        if let Some(label) = cats.get(i) {
            let lx = cx + (radius + 6.0) * a.cos();
            let ly_up = cy + (radius + 6.0) * a.sin();
            out.push(label_block(
                label,
                lx - 24.0,
                CHART_H - ly_up - 4.0,
                48.0,
                7.0,
                Align::Center,
            ));
        }
    }
    // Concentric grid rings at "nice"-stepped value levels (not a hardcoded
    // 50%/100%). The number of rings follows the data range; the topmost spoke
    // (index 0, pointing up) is labelled with each ring's value.
    let step = nice_step(hi, 4);
    let ring_max = (hi / step).ceil().max(1.0); // how many steps cover `hi`
    let n_rings = (ring_max as usize).clamp(1, 6);
    let a0_top = angle(0);
    for ring in 1..=n_rings {
        let level = step * ring as f64;
        let rr = (level / hi).clamp(0.0, 1.0) * radius;
        let mut segs = Vec::with_capacity(n_cat + 1);
        for i in 0..n_cat {
            let a = angle(i);
            let x = cx + rr * a.cos();
            let y = cy + rr * a.sin();
            if i == 0 {
                segs.push(PathSeg::Move(x, y));
            } else {
                segs.push(PathSeg::Line(x, y));
            }
        }
        segs.push(PathSeg::Close);
        out.push(shape_block(segs, None, Some(GRID_RGB), 0.5));
        // Ring value label, nudged just to the left of the top spoke.
        let lx = cx + rr * a0_top.cos();
        let ly_up = cy + rr * a0_top.sin();
        out.push(label_block(
            &fmt_num(level),
            lx - 30.0,
            CHART_H - ly_up - 5.0,
            26.0,
            7.0,
            Align::Right,
        ));
    }

    let mut placed = Vec::new();
    for (si, s) in chart.series.iter().enumerate() {
        let color = series_color(si);
        let mut segs = Vec::with_capacity(n_cat + 1);
        for i in 0..n_cat {
            let v = s.values.get(i).copied().unwrap_or(0.0);
            let r = (v / hi).clamp(0.0, 1.0) * radius;
            let a = angle(i);
            let x = cx + r * a.cos();
            let y = cy + r * a.sin();
            if i == 0 {
                segs.push(PathSeg::Move(x, y));
            } else {
                segs.push(PathSeg::Line(x, y));
            }
        }
        if !segs.is_empty() {
            segs.push(PathSeg::Close);
            out.push(shape_block(
                segs,
                filled.then(|| lighten(color, 0.55)),
                Some(color),
                1.5,
            ));
        }
        for i in 0..n_cat {
            let v = s.values.get(i).copied().unwrap_or(0.0);
            let r = (v / hi).clamp(0.0, 1.0) * radius;
            let a = angle(i);
            let x = cx + r * a.cos();
            let y = cy + r * a.sin();
            if let Some(text) = data_label(chart, si, i, v, &cats) {
                let position = chart
                    .point_label(si, i)
                    .and_then(|(_, _, _, position)| position);
                let position = if position == Some(DataLabelPosition::Center) {
                    DataLabelPosition::Center
                } else {
                    DataLabelPosition::Top
                };
                let (label_x, label_y) = data_label_coordinates(x, y, position);
                push_data_label(
                    out,
                    &mut placed,
                    &text,
                    label_x,
                    label_y,
                    40.0,
                    Align::Center,
                );
            }
        }
    }

    draw_legend(chart, out, &cats);
}

/// Pie / doughnut renderer: the **first** series' values become wedges around a
/// circle (the conventional pie layout). A doughnut (`inner_fraction > 0`) cuts a
/// hole. The legend lists the categories (each wedge's slice).
fn render_pie(chart: &Chart, out: &mut Vec<Block>) {
    let series = match chart.series.first() {
        Some(s) if !s.values.is_empty() => s,
        _ => return,
    };
    let total: f64 = series.values.iter().map(|v| v.max(0.0)).sum();
    if total <= 0.0 {
        return;
    }
    let (x0, y0, w, h) = plot_rect();
    let cx = x0 + w / 2.0;
    let cy = y0 + h / 2.0;
    let radius = w.min(h) / 2.0 * 0.9;
    let inner = radius * chart.inner_fraction;

    // Slice names (data labels + legend): the categories, or 1..n fallbacks.
    let cats: Vec<String> = if !series.categories.is_empty() {
        series.categories.clone()
    } else {
        (1..=series.values.len()).map(|i| i.to_string()).collect()
    };

    // Wedges sweep clockwise from the top (12 o'clock), as Office draws them.
    let mut placed: Vec<Rect> = Vec::new();
    let leader_lines = series
        .labels
        .as_ref()
        .or(chart.default_labels.as_ref())
        .map(|labels| labels.leader_lines)
        .unwrap_or(false);
    let mut a0 = std::f64::consts::FRAC_PI_2;
    for (i, &v) in series.values.iter().enumerate() {
        let frac = v.max(0.0) / total;
        if frac <= 0.0 {
            continue;
        }
        let a1 = a0 - frac * std::f64::consts::TAU;
        let segs = wedge_segments(cx, cy, radius, inner, a0, a1);
        out.push(shape_block(
            segs,
            Some(series_color(i)),
            Some([1.0, 1.0, 1.0]),
            0.75,
        ));
        // Solid pies honour their Office radial label positions. Doughnut labels
        // stay centred in the ring, the only position Excel exposes for them.
        if let Some(text) = data_label(chart, 0, i, v, &cats) {
            let am = (a0 + a1) / 2.0;
            let position = chart
                .point_label(0, i)
                .and_then(|(_, _, _, position)| position);
            let lr = if inner > 0.0 {
                (inner + radius) / 2.0
            } else {
                match position {
                    Some(DataLabelPosition::BestFit | DataLabelPosition::InsideEnd) => {
                        radius * 0.85
                    }
                    Some(DataLabelPosition::OutsideEnd) => radius + 34.0,
                    _ => radius * 0.7,
                }
            };
            let lx = cx + lr * am.cos();
            let ly = cy + lr * am.sin();
            let frame = push_data_label(
                out,
                &mut placed,
                &text,
                lx - 30.0,
                CHART_H - ly - DATA_LABEL_SIZE * 0.7,
                60.0,
                Align::Center,
            );
            if leader_lines
                && inner == 0.0
                && position == Some(DataLabelPosition::OutsideEnd)
                && !text.is_empty()
            {
                let sx = cx + radius * am.cos();
                let sy = cy + radius * am.sin();
                let ex = sx.clamp(frame.x, frame.x + frame.w);
                let ey = sy.clamp(CHART_H - frame.y - frame.h, CHART_H - frame.y);
                let label = out.pop().expect("the data label was just pushed");
                out.push(line_shape(sx, sy, ex, ey, AXIS_RGB, 0.5));
                out.push(label);
            }
        }
        a0 = a1;
    }

    // Doughnut centre label: when a hole is cut and the chart carries a title,
    // place it centred in the hole at `(cx, cy)` (the conventional doughnut KPI
    // label). Solid pies have no hole, so nothing is drawn there.
    if inner > 0.0 && !chart.title.is_empty() {
        let size = 9.0;
        // The hole's inner diameter caps the usable label width.
        let box_w = (inner * 2.0 - 4.0).max(20.0);
        out.push(label_block(
            &chart.title,
            cx - box_w / 2.0,
            CHART_H - cy - size * 0.7,
            box_w,
            size,
            Align::Center,
        ));
    }

    // Pie legend lists the categories (each is a slice).
    draw_legend_items(&cats, out, series_color);
}

/// A filled wedge (pie slice) or annular sector (doughnut slice) as a path in
/// canvas Y-up coordinates: from `a0` to `a1` (radians, sweeping the short way as
/// given), outer radius `r`, inner radius `inner` (`0` ⇒ a solid pie wedge from
/// the centre). Arcs are approximated with cubic Béziers (≤ 90° each).
pub(crate) fn wedge_segments(
    cx: f64,
    cy: f64,
    r: f64,
    inner: f64,
    a0: f64,
    a1: f64,
) -> Vec<PathSeg> {
    let mut segs = Vec::new();
    let p = |rad: f64, ang: f64| (cx + rad * ang.cos(), cy + rad * ang.sin());

    let (sx, sy) = p(r, a0);
    if inner <= 0.0 {
        segs.push(PathSeg::Move(cx, cy));
        segs.push(PathSeg::Line(sx, sy));
        arc_to(&mut segs, cx, cy, r, a0, a1);
        segs.push(PathSeg::Close);
    } else {
        // Outer arc forward, line in to the inner radius, inner arc back, close.
        segs.push(PathSeg::Move(sx, sy));
        arc_to(&mut segs, cx, cy, r, a0, a1);
        let (ix, iy) = p(inner, a1);
        segs.push(PathSeg::Line(ix, iy));
        arc_to(&mut segs, cx, cy, inner, a1, a0);
        segs.push(PathSeg::Close);
    }
    segs
}

/// Append cubic-Bézier segments approximating a circular arc on centre `(cx, cy)`
/// radius `r`, from angle `a0` to `a1` (radians). The arc is split into spans of
/// ≤ 90° for accuracy. Assumes the current point is already at the arc start.
fn arc_to(segs: &mut Vec<PathSeg>, cx: f64, cy: f64, r: f64, a0: f64, a1: f64) {
    let total = a1 - a0;
    let n = (total.abs() / std::f64::consts::FRAC_PI_2).ceil().max(1.0) as usize;
    let delta = total / n as f64;
    let mut a = a0;
    for _ in 0..n {
        let next = a + delta;
        // Bézier handle length for a circular arc of half-angle `delta/2`.
        let k = 4.0 / 3.0 * (delta / 4.0).tan();
        let (x0, y0) = (cx + r * a.cos(), cy + r * a.sin());
        let (x1, y1) = (cx + r * next.cos(), cy + r * next.sin());
        let c1x = x0 - k * r * a.sin();
        let c1y = y0 + k * r * a.cos();
        let c2x = x1 + k * r * next.sin();
        let c2y = y1 - k * r * next.cos();
        segs.push(PathSeg::Cubic(c1x, c1y, c2x, c2y, x1, y1));
        a = next;
    }
}

/// A small filled square marker (a tiny `Shape`) centred at `(x, y)` (canvas
/// Y-up) with half-size `hs`. Used for line/scatter point marks.
pub(crate) fn marker_shape(x: f64, y: f64, hs: f64, color: [f64; 3]) -> Block {
    rect_shape(x - hs, y - hs, hs * 2.0, hs * 2.0, Some(color), None, 0.0)
}

/// Blend `color` toward white by fraction `t` (`0` ⇒ unchanged, `1` ⇒ white).
pub(crate) fn lighten(color: [f64; 3], t: f64) -> [f64; 3] {
    [
        color[0] + (1.0 - color[0]) * t,
        color[1] + (1.0 - color[1]) * t,
        color[2] + (1.0 - color[2]) * t,
    ]
}

/// Place the category-axis title, if present. `vertical` is `true` when the
/// category axis runs down the **left** of the plot (horizontal-bar charts):
/// the title is then a text path rotated −90° along the left margin. Otherwise
/// the category axis is the bottom X axis and the title is centred below the
/// category labels (column / line / area).
pub(crate) fn draw_cat_axis_title(chart: &Chart, out: &mut Vec<Block>, vertical: bool) {
    if chart.cat_axis_title.is_empty() {
        return;
    }
    if vertical {
        let (_x0, y0, _w, h) = plot_rect();
        let size = 8.0;
        let drawn = text_path_width(&chart.cat_axis_title, size);
        let start_y = y0 + (h - drawn) / 2.0;
        if let Some(b) = text_path_shape(&chart.cat_axis_title, 9.0, start_y, size, 90.0, AXIS_RGB)
        {
            out.push(b);
        }
        return;
    }
    out.push(label_block(
        &chart.cat_axis_title,
        MARGIN_LEFT,
        CHART_H - LEGEND_H - 9.0,
        CHART_W - MARGIN_LEFT - MARGIN_RIGHT,
        8.0,
        Align::Center,
    ));
}

/// Place the value-axis title centred below the value (X) axis labels — used by
/// the horizontal-bar charts (2D and 3D), whose value axis is the bottom X axis.
pub(crate) fn draw_val_axis_title_below(chart: &Chart, out: &mut Vec<Block>) {
    if chart.val_axis_title.is_empty() {
        return;
    }
    out.push(label_block(
        &chart.val_axis_title,
        MARGIN_LEFT,
        CHART_H - LEGEND_H - 9.0,
        CHART_W - MARGIN_LEFT - MARGIN_RIGHT,
        8.0,
        Align::Center,
    ));
}

/// Draw the legend strip along the bottom of the canvas: a colour swatch + the
/// series name for each series. Skipped when there is only one unnamed series and
/// the chart declared no legend.
pub(crate) fn draw_legend(chart: &Chart, out: &mut Vec<Block>, _cats: &[String]) {
    if chart.series.is_empty() {
        return;
    }
    // Only suppress for a single anonymous series with no explicit legend.
    if chart.series.len() == 1 && chart.series[0].name.is_empty() && !chart.has_legend {
        return;
    }
    let labels: Vec<String> = chart
        .series
        .iter()
        .enumerate()
        .map(|(i, s)| {
            if s.name.is_empty() {
                format!("Series {}", i + 1)
            } else {
                s.name.clone()
            }
        })
        .collect();
    draw_legend_items(&labels, out, series_color);
}

/// The minimum width (points) a single legend entry cell may shrink to before
/// the strip wraps onto another row.
const LEGEND_MIN_CELL: f64 = 64.0;
/// The vertical pitch (points) between wrapped legend rows.
const LEGEND_ROW_PITCH: f64 = 12.0;

/// Render legend entries (swatch + label) along the bottom strip. Entries flow
/// left-to-right; when fitting them all on one row would shrink each cell below
/// [`LEGEND_MIN_CELL`], the strip **wraps onto multiple rows** (the first row at
/// the bottom, later rows stacked above it), growing the legend's height so the
/// labels stay legible. `color_of(i)` gives entry `i`'s swatch colour.
pub(crate) fn draw_legend_items(
    labels: &[String],
    out: &mut Vec<Block>,
    color_of: impl Fn(usize) -> [f64; 3],
) {
    if labels.is_empty() {
        return;
    }
    let n = labels.len();
    let avail = CHART_W - 8.0;
    // Columns per row: as many as fit at the minimum cell width (≥ 1), capped at
    // the entry count so a short legend still spreads across the full width.
    let cols = ((avail / LEGEND_MIN_CELL).floor() as usize).clamp(1, n);
    let cell = avail / cols as f64;
    let swatch = 8.0;
    // First (bottom) row sits on the legend baseline; each further row is one
    // pitch higher (Y-up), so the block stack grows upward into the plot margin.
    let base_y_up = LEGEND_H / 2.0;
    for (i, label) in labels.iter().enumerate() {
        let col = i % cols;
        let row = i / cols;
        let cx = 4.0 + cell * col as f64;
        let y_up = base_y_up + row as f64 * LEGEND_ROW_PITCH;
        let y_top = CHART_H - y_up - 5.0;
        // Swatch (Y-up rect centred on this row's line).
        out.push(rect_shape(
            cx,
            y_up - swatch / 2.0,
            swatch,
            swatch,
            Some(color_of(i)),
            None,
            0.0,
        ));
        // Label to the right of the swatch.
        out.push(label_block(
            label,
            cx + swatch + 3.0,
            y_top,
            cell - swatch - 5.0,
            8.0,
            Align::Left,
        ));
    }
}

// ──────────────────────────────── data table ──────────────────────────────────

/// Build a [`Table`] of the chart's numbers: a header row (`""` + each series
/// name) and one body row per category (`category, v₀, v₁, …`). Returns `None`
/// when there is nothing tabular to show.
fn chart_data_table(chart: &Chart) -> Option<Table> {
    if chart.kind == ChartKind::Bubble {
        return bubble_data_table(chart);
    }
    if chart.series.is_empty() {
        return None;
    }
    let cats = chart.categories();
    if cats.is_empty() {
        return None;
    }
    let mut rows = Vec::new();

    // Header: blank corner + series names.
    let mut header_cells = vec![cell_text("")];
    for (i, s) in chart.series.iter().enumerate() {
        let name = if s.name.is_empty() {
            format!("Series {}", i + 1)
        } else {
            s.name.clone()
        };
        header_cells.push(cell_text(&name));
    }
    rows.push(Row {
        cells: header_cells,
        height: None,
        is_header: true,
    });

    // One body row per category.
    for (ci, cat) in cats.iter().enumerate() {
        let mut cells = vec![cell_text(cat)];
        for s in &chart.series {
            let v = s.values.get(ci).copied().unwrap_or(0.0);
            cells.push(cell_text(&fmt_num(v)));
        }
        rows.push(Row {
            cells,
            height: None,
            is_header: false,
        });
    }

    // Leave `col_widths` empty: the model fills equal defaults for a width-less
    // table, matching the ODF/PPTX shape-table lowering.
    Some(Table {
        rows,
        col_widths: Vec::new(),
        border: crate::model::BorderStyle {
            width: 0.5,
            color: [0.0, 0.0, 0.0],
        },
    })
}

/// The accessible data table of a bubble chart: one row per point and series
/// with its X, Y and size values — the category/value layout has no room for
/// the size dimension. A missing or invalid size leaves an empty cell rather
/// than an invented value.
fn bubble_data_table(chart: &Chart) -> Option<Table> {
    if chart.series.is_empty() {
        return None;
    }
    let mut rows = vec![Row {
        cells: ["Series", "X", "Y", "Size"]
            .iter()
            .map(|h| cell_text(h))
            .collect(),
        height: None,
        is_header: true,
    }];
    for (si, s) in chart.series.iter().enumerate() {
        let name = if s.name.is_empty() {
            format!("Series {}", si + 1)
        } else {
            s.name.clone()
        };
        for (i, &y) in s.values.iter().enumerate() {
            let x = s.x_values.get(i).copied().unwrap_or((i + 1) as f64);
            let size = s
                .sizes
                .get(i)
                .copied()
                .filter(|v| v.is_finite() && *v > 0.0);
            rows.push(Row {
                cells: vec![
                    cell_text(&name),
                    cell_text(&fmt_num(x)),
                    cell_text(&fmt_num(y)),
                    cell_text(&size.map(fmt_num).unwrap_or_default()),
                ],
                height: None,
                is_header: false,
            });
        }
    }
    Some(Table {
        rows,
        col_widths: Vec::new(),
        border: crate::model::BorderStyle {
            width: 0.5,
            color: [0.0, 0.0, 0.0],
        },
    })
}

/// A single-paragraph table cell holding `text`.
fn cell_text(text: &str) -> crate::model::Cell {
    crate::model::Cell {
        blocks: vec![Block {
            kind: BlockKind::Paragraph(Paragraph {
                runs: vec![Inline::Run(InlineRun {
                    text: text.to_string(),
                    style: CharStyle::default(),
                    source_index: None,
                    width_pt: None,
                })],
                ..Paragraph::default()
            }),
            ..Block::default()
        }],
        ..crate::model::Cell::default()
    }
}

// ────────────────────────────────── SmartArt ──────────────────────────────────

/// One SmartArt data point with its model id, text, and (optional) parent.
#[derive(Debug, Clone, Default)]
struct SaPoint {
    /// `dgm:pt@modelId`.
    id: String,
    /// Whether this is a real node point (`type="node"`/absent) vs a presentation
    /// or document point we skip for the hierarchy.
    is_node: bool,
    /// The point's text (joined paragraphs of its `dgm:t` body).
    text: String,
}

/// Parse a SmartArt `dgm:dataModel` into a nested [`List`]: each real node point
/// becomes an item; the `dgm:cxnLst` `parOf` connections give parent→child links,
/// so an item's [`ListItem::level`] is its depth in that tree. Returns `None` when
/// no node text is found.
fn smartart_list(data_xml: &str) -> Option<List> {
    let (points, children) = parse_smartart_model(data_xml);
    if points.is_empty() {
        return None;
    }

    // Roots: node points that are no one's child.
    let mut is_child = std::collections::BTreeSet::new();
    for kids in children.values() {
        for k in kids {
            is_child.insert(k.clone());
        }
    }
    let id_to_text: std::collections::BTreeMap<&str, &str> = points
        .iter()
        .map(|p| (p.id.as_str(), p.text.as_str()))
        .collect();

    let mut items: Vec<ListItem> = Vec::new();
    // Depth-first walk from each root, preserving document order of `points`.
    let mut visited = std::collections::BTreeSet::new();
    for p in &points {
        if is_child.contains(&p.id) || visited.contains(&p.id) {
            continue;
        }
        walk_smartart(&p.id, 0, &children, &id_to_text, &mut items, &mut visited);
    }
    // If nothing rooted (e.g. all points cross-linked), fall back to a flat list
    // of every node point in document order.
    if items.is_empty() {
        for p in &points {
            if !p.text.is_empty() {
                items.push(list_item(&p.text, 0));
            }
        }
    }
    if items.is_empty() {
        return None;
    }
    Some(List {
        ordered: false,
        marker: ListMarker::Bullet('\u{2022}'),
        items,

        ..Default::default()
    })
}

/// Recursive depth-first emit of a SmartArt node and its children as list items.
fn walk_smartart(
    id: &str,
    level: u8,
    children: &std::collections::BTreeMap<String, Vec<String>>,
    id_to_text: &std::collections::BTreeMap<&str, &str>,
    items: &mut Vec<ListItem>,
    visited: &mut std::collections::BTreeSet<String>,
) {
    if !visited.insert(id.to_string()) {
        return; // guard against cyclic connections
    }
    if let Some(text) = id_to_text.get(id) {
        if !text.is_empty() {
            items.push(list_item(text, level));
        }
    }
    if let Some(kids) = children.get(id) {
        let next = level.saturating_add(1);
        for kid in kids {
            walk_smartart(kid, next, children, id_to_text, items, visited);
        }
    }
}

/// A single-paragraph [`ListItem`] holding `text` at nesting `level`.
fn list_item(text: &str, level: u8) -> ListItem {
    ListItem {
        blocks: vec![Block {
            kind: BlockKind::Paragraph(Paragraph {
                runs: vec![Inline::Run(InlineRun {
                    text: text.to_string(),
                    style: CharStyle::default(),
                    source_index: None,
                    width_pt: None,
                })],
                ..Paragraph::default()
            }),
            ..Block::default()
        }],
        level,
        label: None,
    }
}

/// Walk the diagram data model. Returns `(points, parent→children)` where
/// `points` holds the node points (id + joined text) in document order and the
/// map carries the `dgm:cxnLst` `parOf` hierarchy.
fn parse_smartart_model(
    xml: &str,
) -> (
    Vec<SaPoint>,
    std::collections::BTreeMap<String, Vec<String>>,
) {
    let mut points: Vec<SaPoint> = Vec::new();
    let mut children: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    let mut x = Xml::new(xml);

    // Point context.
    let mut cur: Option<SaPoint> = None;
    let mut in_text_body = false; // inside the point's `dgm:t`
    let mut in_run = false; // inside an `a:t`
    let mut text_buf = String::new();

    while let Some(tok) = x.next() {
        match tok {
            Tok::Open(name, attrs, sc) => {
                let ln = local(&name);
                match ln {
                    "pt" => {
                        let id = attr(&attrs, "modelId").unwrap_or("").to_string();
                        let ty = attr(&attrs, "type").unwrap_or("node");
                        // Keep only real node points for the hierarchy; `pres`,
                        // `doc`, `asst`, `parTrans`/`sibTrans` are layout/aux.
                        let is_node = matches!(ty, "node" | "norm" | "");
                        let pt = SaPoint {
                            id,
                            is_node,
                            text: String::new(),
                        };
                        if sc {
                            if pt.is_node {
                                points.push(pt);
                            }
                        } else {
                            cur = Some(pt);
                            text_buf.clear();
                            in_text_body = false;
                        }
                    }
                    "t" if cur.is_some() => {
                        // The outer `dgm:t` opens the text body; the inner `a:t`
                        // carries the run text.
                        if !in_text_body {
                            in_text_body = true;
                            text_buf.clear();
                        } else {
                            in_run = true;
                        }
                    }
                    "cxn" => {
                        // A connection: `parOf` links a parent to one child.
                        let ty = attr(&attrs, "type").unwrap_or("parOf");
                        if ty == "parOf" {
                            if let (Some(src), Some(dst)) =
                                (attr(&attrs, "srcId"), attr(&attrs, "destId"))
                            {
                                children
                                    .entry(src.to_string())
                                    .or_default()
                                    .push(dst.to_string());
                            }
                        }
                    }
                    _ => {}
                }
            }
            Tok::Text(t) => {
                if in_text_body && in_run {
                    text_buf.push_str(&t);
                }
            }
            Tok::Close(name) => {
                let ln = local(&name);
                match ln {
                    "t" => {
                        if in_run {
                            in_run = false;
                        } else if in_text_body {
                            in_text_body = false;
                            if let Some(c) = cur.as_mut() {
                                let t = text_buf.trim();
                                if c.text.is_empty() && !t.is_empty() {
                                    c.text = t.to_string();
                                }
                            }
                        }
                    }
                    "pt" => {
                        if let Some(c) = cur.take() {
                            if c.is_node {
                                points.push(c);
                            }
                        }
                        in_text_body = false;
                        in_run = false;
                    }
                    _ => {}
                }
            }
        }
    }
    (points, children)
}

/// Lower the laid-out SmartArt drawing part (`dsp:drawing`): each `dsp:sp` with a
/// transform and (fill/stroke or text) becomes a positioned block — a
/// [`Shape`](crate::model::Shape) box and, when the shape carries text, a text
/// [`Paragraph`] over it. Best-effort; shapes lacking a transform are skipped.
fn smartart_drawing_shapes(xml: &str, out: &mut Vec<Block>) {
    let mut x = Xml::new(xml);
    // Per-shape accumulation.
    let mut in_sp = false;
    let mut depth_sp = 0usize;
    let mut xfrm: Option<(f64, f64, f64, f64)> = None; // off x,y + ext cx,cy (EMU)
    let mut fill: Option<[f64; 3]> = None;
    let mut stroke: Option<[f64; 3]> = None;
    let mut text = String::new();
    let mut in_txbody = false;
    let mut in_run = false;
    // Colour context: distinguish solidFill in a line vs shape fill.
    let mut in_ln = false;
    let mut got_shape_fill = false;
    // We are inside an `a:xfrm` (capture off/ext).
    let mut in_xfrm = false;
    let mut off: Option<(f64, f64)> = None;
    let mut ext: Option<(f64, f64)> = None;

    let flush = |xfrm: &Option<(f64, f64, f64, f64)>,
                 fill: &Option<[f64; 3]>,
                 stroke: &Option<[f64; 3]>,
                 text: &str,
                 out: &mut Vec<Block>| {
        let Some((ox, oy, cx, cy)) = *xfrm else {
            return;
        };
        let x = emu_to_pt(ox);
        let y = emu_to_pt(oy);
        let w = emu_to_pt(cx).max(1.0);
        let h = emu_to_pt(cy).max(1.0);
        if fill.is_some() || stroke.is_some() {
            // Box rectangle in box-local Y-up space.
            let segs = vec![
                PathSeg::Move(0.0, 0.0),
                PathSeg::Line(w, 0.0),
                PathSeg::Line(w, h),
                PathSeg::Line(0.0, h),
                PathSeg::Close,
            ];
            out.push(Block {
                frame: Some(Rect::new(x, y, w, h)),
                kind: BlockKind::Shape(Shape {
                    segments: segs,
                    fill: *fill,
                    stroke: *stroke,
                    stroke_width: if stroke.is_some() { 1.0 } else { 0.0 },
                    ..Default::default()
                }),
                ..Block::default()
            });
        }
        let t = text.trim();
        if !t.is_empty() {
            out.push(Block {
                frame: Some(Rect::new(x, y, w, h)),
                kind: BlockKind::Paragraph(Paragraph {
                    style: ParagraphStyle {
                        align: Align::Center,
                        ..ParagraphStyle::default()
                    },
                    runs: vec![Inline::Run(InlineRun {
                        text: t.to_string(),
                        style: CharStyle::default(),
                        source_index: None,
                        width_pt: None,
                    })],
                    ..Paragraph::default()
                }),
                ..Block::default()
            });
        }
    };

    while let Some(tok) = x.next() {
        match tok {
            Tok::Open(name, attrs, sc) => {
                let ln = local(&name);
                match ln {
                    "sp" if !sc => {
                        in_sp = true;
                        depth_sp += 1;
                        xfrm = None;
                        off = None;
                        ext = None;
                        fill = None;
                        stroke = None;
                        text.clear();
                        got_shape_fill = false;
                    }
                    "xfrm" if in_sp => in_xfrm = true,
                    "off" if in_xfrm => {
                        let ex = attr(&attrs, "x")
                            .and_then(|v| v.parse::<f64>().ok())
                            .filter(|v| v.is_finite());
                        let ey = attr(&attrs, "y")
                            .and_then(|v| v.parse::<f64>().ok())
                            .filter(|v| v.is_finite());
                        if let (Some(a), Some(b)) = (ex, ey) {
                            off = Some((a, b));
                        }
                    }
                    "ext" if in_xfrm => {
                        let cx = attr(&attrs, "cx")
                            .and_then(|v| v.parse::<f64>().ok())
                            .filter(|v| v.is_finite());
                        let cy = attr(&attrs, "cy")
                            .and_then(|v| v.parse::<f64>().ok())
                            .filter(|v| v.is_finite());
                        if let (Some(a), Some(b)) = (cx, cy) {
                            ext = Some((a, b));
                        }
                    }
                    "ln" if in_sp => in_ln = true,
                    "srgbClr" if in_sp => {
                        if let Some(rgb) = attr(&attrs, "val").and_then(parse_hex_rgb) {
                            if in_ln {
                                if stroke.is_none() {
                                    stroke = Some(rgb);
                                }
                            } else if !got_shape_fill {
                                fill = Some(rgb);
                                got_shape_fill = true;
                            }
                        }
                    }
                    "txBody" if in_sp => in_txbody = true,
                    "t" if in_txbody => in_run = true,
                    _ => {}
                }
            }
            Tok::Text(t) => {
                if in_txbody && in_run {
                    text.push_str(&t);
                }
            }
            Tok::Close(name) => {
                let ln = local(&name);
                match ln {
                    "xfrm" => {
                        in_xfrm = false;
                        if let (Some((ox, oy)), Some((cx, cy))) = (off, ext) {
                            xfrm = Some((ox, oy, cx, cy));
                        }
                    }
                    "ln" => in_ln = false,
                    "t" if in_txbody => in_run = false,
                    "txBody" => in_txbody = false,
                    "sp" => {
                        depth_sp = depth_sp.saturating_sub(1);
                        if depth_sp == 0 && in_sp {
                            in_sp = false;
                            flush(&xfrm, &fill, &stroke, &text, out);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

/// EMU → points (914 400 EMU = 1 inch = 72 pt).
fn emu_to_pt(emu: f64) -> f64 {
    emu / 914_400.0 * 72.0
}

/// Parse a 6-hex-digit `RRGGBB` colour to RGB `0.0..=1.0`. `None` if malformed.
fn parse_hex_rgb(s: &str) -> Option<[f64; 3]> {
    let s = s.trim().trim_start_matches('#');
    if s.len() != 6 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&s[0..2], 16).ok()?;
    let g = u8::from_str_radix(&s[2..4], 16).ok()?;
    let b = u8::from_str_radix(&s[4..6], 16).ok()?;
    Some([r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0])
}

// ──────────────────────────────────── tests ───────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// Count the `Shape` blocks in a slice.
    fn shapes(blocks: &[Block]) -> Vec<&Shape> {
        blocks
            .iter()
            .filter_map(|b| match &b.kind {
                BlockKind::Shape(s) => Some(s),
                _ => None,
            })
            .collect()
    }

    /// The first `Table` block, if any.
    fn first_table(blocks: &[Block]) -> Option<&Table> {
        blocks.iter().find_map(|b| match &b.kind {
            BlockKind::Table(t) => Some(t),
            _ => None,
        })
    }

    /// Count filled rectangle shapes (4 line segments + close, with a fill).
    fn filled_rects(blocks: &[Block]) -> usize {
        shapes(blocks)
            .iter()
            .filter(|s| {
                s.fill.is_some()
                    && s.segments.len() == 5
                    && matches!(s.segments[0], PathSeg::Move(..))
                    && matches!(s.segments.last(), Some(PathSeg::Close))
                    && s.segments[1..4]
                        .iter()
                        .all(|seg| matches!(seg, PathSeg::Line(..)))
            })
            .count()
    }

    /// Concatenate all paragraph text in a cell.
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

    #[test]
    fn non_finite_chart_group_options_fall_back_to_defaults() {
        let series = r#"<c:ser>
          <c:cat><c:strRef><c:strCache>
            <c:pt idx="0"><c:v>A</c:v></c:pt><c:pt idx="1"><c:v>B</c:v></c:pt>
            <c:pt idx="2"><c:v>C</c:v></c:pt><c:pt idx="3"><c:v>D</c:v></c:pt>
            <c:pt idx="4"><c:v>E</c:v></c:pt>
          </c:strCache></c:strRef></c:cat>
          <c:val><c:numRef><c:numCache>
            <c:pt idx="0"><c:v>40</c:v></c:pt><c:pt idx="1"><c:v>30</c:v></c:pt>
            <c:pt idx="2"><c:v>20</c:v></c:pt><c:pt idx="3"><c:v>10</c:v></c:pt>
            <c:pt idx="4"><c:v>5</c:v></c:pt>
          </c:numCache></c:numRef></c:val>
        </c:ser>"#;
        let render = |plot: &str| {
            parse_chart(&format!(
                r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"><c:chart><c:plotArea>{plot}</c:plotArea></c:chart></c:chartSpace>"#
            ))
        };
        for (plot_tag, option_tag) in [
            ("pie3DChart", "firstSliceAng"),
            ("doughnutChart", "holeSize"),
            ("ofPieChart", "splitPos"),
            ("ofPieChart", "secondPieSize"),
        ] {
            let expected = render(&format!("<c:{plot_tag}>{series}</c:{plot_tag}>"));
            assert!(!expected.is_empty(), "{plot_tag} baseline must render");
            for invalid in ["NaN", "1e999"] {
                let actual = render(&format!(
                    r#"<c:{plot_tag}>{series}<c:{option_tag} val="{invalid}"/></c:{plot_tag}>"#
                ));
                assert_eq!(
                    actual, expected,
                    "{plot_tag}/{option_tag}={invalid} must retain its default"
                );
            }
        }
    }

    #[test]
    fn non_finite_cached_numbers_match_zero_fallback() {
        let render = |y: &str, x: &str, size: &str| {
            parse_chart(&format!(
                r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"><c:chart><c:plotArea><c:bubbleChart><c:ser>
                  <c:cat><c:strRef><c:strCache><c:pt idx="0"><c:v>A</c:v></c:pt><c:pt idx="1"><c:v>B</c:v></c:pt></c:strCache></c:strRef></c:cat>
                  <c:xVal><c:numRef><c:numCache><c:pt idx="0"><c:v>{x}</c:v></c:pt><c:pt idx="1"><c:v>2</c:v></c:pt></c:numCache></c:numRef></c:xVal>
                  <c:yVal><c:numRef><c:numCache><c:pt idx="0"><c:v>{y}</c:v></c:pt><c:pt idx="1"><c:v>20</c:v></c:pt></c:numCache></c:numRef></c:yVal>
                  <c:bubbleSize><c:numRef><c:numCache><c:pt idx="0"><c:v>{size}</c:v></c:pt><c:pt idx="1"><c:v>8</c:v></c:pt></c:numCache></c:numRef></c:bubbleSize>
                </c:ser></c:bubbleChart></c:plotArea></c:chart></c:chartSpace>"#
            ))
        };
        for field in ["val", "xVal", "size"] {
            for invalid in ["NaN", "1e999"] {
                let (actual, expected) = match field {
                    "val" => (render(invalid, "1", "4"), render("0", "1", "4")),
                    "xVal" => (render("10", invalid, "4"), render("10", "0", "4")),
                    _ => (render("10", "1", invalid), render("10", "1", "0")),
                };
                assert_eq!(
                    actual, expected,
                    "cached {field}={invalid} must use the existing zero fallback"
                );
            }
        }
    }

    #[test]
    fn smartart_non_finite_transform_is_skipped() {
        let xml = r#"<dsp:drawing xmlns:dsp="urn:demo" xmlns:a="urn:demo-a">
          <dsp:sp><a:xfrm><a:off x="NaN" y="0"/><a:ext cx="914400" cy="914400"/></a:xfrm><a:solidFill><a:srgbClr val="FF0000"/></a:solidFill></dsp:sp>
          <dsp:sp><a:xfrm><a:off x="0" y="0"/><a:ext cx="914400" cy="914400"/></a:xfrm><a:solidFill><a:srgbClr val="00FF00"/></a:solidFill></dsp:sp>
        </dsp:drawing>"#;
        let mut blocks = Vec::new();
        smartart_drawing_shapes(xml, &mut blocks);
        assert_eq!(blocks.len(), 1, "only the finite shape is emitted");
        let frame = blocks[0].frame.expect("positioned SmartArt shape");
        assert!(frame.x.is_finite() && frame.y.is_finite());
        assert!(frame.w.is_finite() && frame.h.is_finite());
    }

    #[test]
    fn bubble_radius_scales_area_proportionally() {
        // Excel's default "size represents area" policy: the radius follows
        // √(size/max); the largest bubble takes the cap.
        assert_eq!(bubble_radius(0.0, 100.0), 0.0);
        assert_eq!(bubble_radius(100.0, 100.0), BUBBLE_MAX_RADIUS);
        assert!(
            (bubble_radius(25.0, 100.0) - BUBBLE_MAX_RADIUS / 2.0).abs() < 1e-9,
            "quarter area ⇒ half radius"
        );
        // Degenerate inputs never invent a bubble.
        for (size, max) in [
            (-1.0, 100.0),
            (f64::NAN, 100.0),
            (f64::INFINITY, 100.0),
            (5.0, 0.0),
            (5.0, -3.0),
            (5.0, f64::NAN),
        ] {
            assert_eq!(bubble_radius(size, max), 0.0, "size={size} max={max}");
        }
    }

    #[test]
    fn bubble_radius_width_scales_diameter_linearly() {
        // The `sizeRepresents="w"` policy: the diameter follows the size
        // value, so the radius grows linearly with the ratio.
        assert_eq!(bubble_radius_width(100.0, 100.0), BUBBLE_MAX_RADIUS);
        assert!(
            (bubble_radius_width(25.0, 100.0) - BUBBLE_MAX_RADIUS / 4.0).abs() < 1e-9,
            "quarter size ⇒ quarter radius"
        );
        for (size, max) in [
            (-1.0, 100.0),
            (f64::NAN, 100.0),
            (5.0, 0.0),
            (5.0, f64::NAN),
        ] {
            assert_eq!(bubble_radius_width(size, max), 0.0, "size={size} max={max}");
        }
    }

    /// `(cx, cy, radius)` of every filled circle (cubic-arc) shape, sorted by
    /// ascending centre X.
    fn circles(blocks: &[Block]) -> Vec<(f64, f64, f64)> {
        let mut out: Vec<(f64, f64, f64)> = shapes(blocks)
            .into_iter()
            .filter(|s| {
                s.fill.is_some()
                    && s.segments
                        .iter()
                        .any(|seg| matches!(seg, PathSeg::Cubic(..)))
            })
            .filter_map(|s| {
                let (mut xmin, mut xmax) = (f64::INFINITY, f64::NEG_INFINITY);
                for seg in &s.segments {
                    match seg {
                        PathSeg::Move(x, _) | PathSeg::Line(x, _) => {
                            xmin = xmin.min(*x);
                            xmax = xmax.max(*x);
                        }
                        PathSeg::Cubic(_, _, _, _, x, _) => {
                            xmin = xmin.min(*x);
                            xmax = xmax.max(*x);
                        }
                        PathSeg::Close => {}
                    }
                }
                let r = (xmax - xmin) / 2.0;
                match s.segments.first() {
                    Some(PathSeg::Move(x, y)) => Some((x - r, *y, r)),
                    _ => None,
                }
            })
            .collect();
        out.sort_by(|a, b| a.0.total_cmp(&b.0));
        out
    }

    /// All table cell texts of the first `Table` block, flattened.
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

    /// A `c:bubbleChart` with one series: X = 1/2/3, Y = 10/20/30, sizes
    /// 5/50/95, through numRef caches. `extra` injects plot-level elements
    /// (sizeRepresents, bubbleScale…).
    fn bubble_chart_xml(extra: &str) -> String {
        format!(
            r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea>
    <c:bubbleChart>
      <c:ser>
        <c:tx><c:strRef><c:strCache><c:pt idx="0"><c:v>S1</c:v></c:pt></c:strCache></c:strRef></c:tx>
        <c:xVal><c:numRef><c:numCache>
          <c:pt idx="0"><c:v>1</c:v></c:pt><c:pt idx="1"><c:v>2</c:v></c:pt><c:pt idx="2"><c:v>3</c:v></c:pt>
        </c:numCache></c:numRef></c:xVal>
        <c:yVal><c:numRef><c:numCache>
          <c:pt idx="0"><c:v>10</c:v></c:pt><c:pt idx="1"><c:v>20</c:v></c:pt><c:pt idx="2"><c:v>30</c:v></c:pt>
        </c:numCache></c:numRef></c:yVal>
        <c:bubbleSize><c:numRef><c:numCache>
          <c:pt idx="0"><c:v>5</c:v></c:pt><c:pt idx="1"><c:v>50</c:v></c:pt><c:pt idx="2"><c:v>95</c:v></c:pt>
        </c:numCache></c:numRef></c:bubbleSize>
      </c:ser>
      {extra}
    </c:bubbleChart>
  </c:plotArea></c:chart>
</c:chartSpace>"#
        )
    }

    #[test]
    fn bubble_chart_renders_area_proportional_bubbles() {
        // Excel's default policy (size represents area): radii follow
        // √(size/max); centres sit at the scatter positions of X = 1, 2, 3.
        let blocks = parse_chart(&bubble_chart_xml(""));
        let cs = circles(&blocks);
        assert_eq!(cs.len(), 3, "one bubble per point: {cs:?}");
        let r_max = cs[2].2;
        assert!(
            r_max > 0.0 && (cs[0].2 / r_max - (5.0f64 / 95.0).sqrt()).abs() < 0.01,
            "smallest bubble ∝ √(5/95): {cs:?}"
        );
        assert!(
            (cs[1].2 / r_max - (50.0f64 / 95.0).sqrt()).abs() < 0.01,
            "middle bubble ∝ √(50/95): {cs:?}"
        );
        for (c, ex) in cs.iter().zip([46.0, 257.0, 468.0]) {
            assert!((c.0 - ex).abs() < 0.5, "bubble at its X: {cs:?}");
        }
        // No polyline (the old Line misclassification is gone).
        assert!(
            !shapes(&blocks)
                .iter()
                .any(|s| s.fill.is_none() && s.segments.len() >= 3),
            "no fake line rendering"
        );
        // The accessible table carries Series / X / Y / Size.
        let cells = table_cell_texts(&blocks);
        for want in ["Series", "X", "Y", "Size", "S1", "95", "30", "3"] {
            assert!(cells.iter().any(|c| c == want), "cell {want:?}: {cells:?}");
        }
    }

    #[test]
    fn bubble_data_labels_show_sizes() {
        let blocks = parse_chart(&bubble_chart_xml(
            r#"<c:dLbls><c:showBubbleSize val="1"/></c:dLbls>"#,
        ));
        let texts: Vec<String> = data_labels(&blocks).into_iter().map(|(t, _)| t).collect();
        assert_eq!(texts, vec!["5", "50", "95"]);
    }

    #[test]
    fn bubble_data_labels_combine_values_and_sizes_with_group_separator() {
        let blocks = parse_chart(&bubble_chart_xml(
            r#"<c:dLbls><c:showVal val="1"/><c:showBubbleSize val="1"/><c:separator>; </c:separator></c:dLbls>"#,
        ));
        let texts: Vec<String> = data_labels(&blocks).into_iter().map(|(t, _)| t).collect();
        assert_eq!(texts, vec!["10; 5", "20; 50", "30; 95"]);
    }

    #[test]
    fn bubble_data_label_positions_follow_dlbl_pos_and_clear_the_radius() {
        let frame = |position: Option<&str>| {
            let position = position
                .map(|value| format!(r#"<c:dLblPos val="{value}"/>"#))
                .unwrap_or_default();
            let blocks = parse_chart(&bubble_chart_xml(&format!(
                r#"<c:dLbls><c:showVal val="1"/>{position}</c:dLbls>"#
            )));
            data_label_frame(&blocks, "30")
        };
        let omitted = frame(None);
        let top = frame(Some("t"));
        let bottom = frame(Some("b"));
        let left = frame(Some("l"));
        let right = frame(Some("r"));
        let center = frame(Some("ctr"));
        assert_eq!(top, omitted);
        assert!(bottom.y > top.y + DATA_LABEL_SIZE + 2.0 * BUBBLE_MAX_RADIUS);
        assert!(left.x < top.x - BUBBLE_MAX_RADIUS);
        assert!(right.x > top.x + BUBBLE_MAX_RADIUS);
        assert_eq!(center.x, top.x);
        assert!(center.y > top.y && center.y < bottom.y);
    }

    #[test]
    fn bubble_chart_multiple_series_share_one_scale() {
        // Two series, sizes 50/100 and 25/50: the radius scale spans the
        // chart-wide maximum (100) — ratios √.25, √.5, √.5, 1.
        let xml = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea>
    <c:bubbleChart>
      <c:ser>
        <c:tx><c:strRef><c:strCache><c:pt idx="0"><c:v>A</c:v></c:pt></c:strCache></c:strRef></c:tx>
        <c:xVal><c:numRef><c:numCache><c:pt idx="0"><c:v>1</c:v></c:pt><c:pt idx="1"><c:v>2</c:v></c:pt></c:numCache></c:numRef></c:xVal>
        <c:yVal><c:numRef><c:numCache><c:pt idx="0"><c:v>5</c:v></c:pt><c:pt idx="1"><c:v>6</c:v></c:pt></c:numCache></c:numRef></c:yVal>
        <c:bubbleSize><c:numRef><c:numCache><c:pt idx="0"><c:v>50</c:v></c:pt><c:pt idx="1"><c:v>100</c:v></c:pt></c:numCache></c:numRef></c:bubbleSize>
      </c:ser>
      <c:ser>
        <c:tx><c:strRef><c:strCache><c:pt idx="0"><c:v>B</c:v></c:pt></c:strCache></c:strRef></c:tx>
        <c:xVal><c:numRef><c:numCache><c:pt idx="0"><c:v>1</c:v></c:pt><c:pt idx="1"><c:v>2</c:v></c:pt></c:numCache></c:numRef></c:xVal>
        <c:yVal><c:numRef><c:numCache><c:pt idx="0"><c:v>7</c:v></c:pt><c:pt idx="1"><c:v>8</c:v></c:pt></c:numCache></c:numRef></c:yVal>
        <c:bubbleSize><c:numRef><c:numCache><c:pt idx="0"><c:v>25</c:v></c:pt><c:pt idx="1"><c:v>50</c:v></c:pt></c:numCache></c:numRef></c:bubbleSize>
      </c:ser>
    </c:bubbleChart>
  </c:plotArea></c:chart>
</c:chartSpace>"#;
        let blocks = parse_chart(xml);
        let cs = circles(&blocks);
        assert_eq!(cs.len(), 4, "one bubble per point per series: {cs:?}");
        let r_max = cs.iter().map(|c| c.2).fold(0.0f64, f64::max);
        let mut ratios: Vec<f64> = cs.iter().map(|c| c.2 / r_max).collect();
        ratios.sort_by(f64::total_cmp);
        let expected = [0.5, 0.5f64.sqrt(), 0.5f64.sqrt(), 1.0];
        for (got, want) in ratios.iter().zip(expected) {
            assert!(
                (got - want).abs() < 0.01,
                "chart-wide scale: {ratios:?} vs {expected:?}"
            );
        }
        // Two series ⇒ two distinct fill colours among the bubbles.
        let fills: std::collections::BTreeSet<String> = shapes(&blocks)
            .iter()
            .filter(|s| {
                s.segments
                    .iter()
                    .any(|seg| matches!(seg, PathSeg::Cubic(..)))
            })
            .filter_map(|s| s.fill.map(|f| format!("{f:?}")))
            .collect();
        assert_eq!(fills.len(), 2, "series colours: {fills:?}");
        let cells = table_cell_texts(&blocks);
        for want in ["A", "B", "100", "25"] {
            assert!(cells.iter().any(|c| c == want), "cell {want:?}: {cells:?}");
        }
    }

    #[test]
    fn bubble_chart_width_policy_uses_linear_radii() {
        // sizeRepresents="w": the *diameter* is proportional to the size, so
        // the radius grows LINEARLY — r50/r95 = 50/95, r5/r95 = 5/95 (not
        // the square-root ratios of the area policy).
        let blocks = parse_chart(&bubble_chart_xml(r#"<c:sizeRepresents val="w"/>"#));
        let cs = circles(&blocks);
        assert_eq!(cs.len(), 3, "one bubble per point: {cs:?}");
        let r_max = cs[2].2;
        assert!(
            r_max > 0.0 && (cs[1].2 / r_max - 50.0 / 95.0).abs() < 0.01,
            "linear ratio 50/95: {cs:?}"
        );
        assert!(
            (cs[0].2 / r_max - 5.0 / 95.0).abs() < 0.01,
            "linear ratio 5/95: {cs:?}"
        );
        for (c, ex) in cs.iter().zip([46.0, 257.0, 468.0]) {
            assert!((c.0 - ex).abs() < 0.5, "bubble at its X: {cs:?}");
        }
        let cells = table_cell_texts(&blocks);
        assert!(
            cells.iter().any(|c| c == "95"),
            "sizes preserved: {cells:?}"
        );
    }

    #[test]
    fn bubble_chart_scale_150_enlarges_every_radius() {
        // bubbleScale 150 (diameter factor 1.5 on the area policy): the max
        // radius becomes 12 × 1.5 = 18 pt, ratios unchanged (√(5/95)).
        let blocks = parse_chart(&bubble_chart_xml(r#"<c:bubbleScale val="150"/>"#));
        let cs = circles(&blocks);
        assert_eq!(cs.len(), 3, "one bubble per point: {cs:?}");
        let r_max = cs[2].2;
        assert!(
            (r_max - 18.0).abs() < 0.01,
            "scale 150 ⇒ max radius 18 pt: {cs:?}"
        );
        assert!(
            (cs[0].2 / r_max - (5.0f64 / 95.0).sqrt()).abs() < 0.01,
            "area ratios preserved under scaling: {cs:?}"
        );
        for (c, ex) in cs.iter().zip([46.0, 257.0, 468.0]) {
            assert!((c.0 - ex).abs() < 0.5, "centres do not move: {cs:?}");
        }
        let cells = table_cell_texts(&blocks);
        assert!(
            cells.iter().any(|c| c == "95"),
            "sizes preserved: {cells:?}"
        );
    }

    #[test]
    fn bubble_chart_scale_is_clamped_to_the_spec_range() {
        // ST_BubbleScale spans 0–300 %: a negative scale clamps to 0 (no
        // bubble — valid geometry, never a negative radius); 500 % clamps to
        // 300 % (max radius 36 pt).
        let negative = parse_chart(&bubble_chart_xml(r#"<c:bubbleScale val="-50"/>"#));
        assert!(
            circles(&negative).is_empty(),
            "negative scale ⇒ clamp 0 ⇒ no bubble: {:?}",
            circles(&negative)
        );
        let oversized = parse_chart(&bubble_chart_xml(r#"<c:bubbleScale val="500"/>"#));
        let cs = circles(&oversized);
        assert_eq!(cs.len(), 3, "clamped, still rendered: {cs:?}");
        assert!(
            (cs[2].2 - 36.0).abs() < 0.01,
            "scale 500 ⇒ clamp 300 ⇒ max radius 36 pt: {cs:?}"
        );
        let non_finite = parse_chart(&bubble_chart_xml(r#"<c:bubbleScale val="NaN"/>"#));
        let cs = circles(&non_finite);
        assert_eq!(cs.len(), 3, "invalid scale uses the default: {cs:?}");
        assert!(
            cs.iter()
                .all(|(x, y, r)| x.is_finite() && y.is_finite() && r.is_finite()),
            "NaN scale never creates non-finite geometry: {cs:?}"
        );
        assert!((cs[2].2 - 12.0).abs() < 0.01, "default max radius: {cs:?}");
    }

    #[test]
    fn bubble_chart_skips_invalid_sizes() {
        // Sizes 0 / −5 / 90: non-positive values draw no bubble (never an
        // invented one); the single valid point gets the max radius.
        let xml = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea>
    <c:bubbleChart>
      <c:ser>
        <c:xVal><c:numRef><c:numCache><c:pt idx="0"><c:v>1</c:v></c:pt><c:pt idx="1"><c:v>2</c:v></c:pt><c:pt idx="2"><c:v>3</c:v></c:pt></c:numCache></c:numRef></c:xVal>
        <c:yVal><c:numRef><c:numCache><c:pt idx="0"><c:v>10</c:v></c:pt><c:pt idx="1"><c:v>20</c:v></c:pt><c:pt idx="2"><c:v>30</c:v></c:pt></c:numCache></c:numRef></c:yVal>
        <c:bubbleSize><c:numRef><c:numCache><c:pt idx="0"><c:v>0</c:v></c:pt><c:pt idx="1"><c:v>-5</c:v></c:pt><c:pt idx="2"><c:v>90</c:v></c:pt></c:numCache></c:numRef></c:bubbleSize>
      </c:ser>
    </c:bubbleChart>
  </c:plotArea></c:chart>
</c:chartSpace>"#;
        let blocks = parse_chart(xml);
        let cs = circles(&blocks);
        assert_eq!(cs.len(), 1, "invalid sizes skipped: {cs:?}");
        assert!(cs[0].2 > 0.0, "the valid bubble keeps its radius");
    }

    #[test]
    fn bubble_chart_without_size_cache_draws_no_bubbles() {
        // No c:bubbleSize at all: sizes are unknown — draw no bubble rather
        // than invent a uniform size; axes and table remain.
        let xml = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea>
    <c:bubbleChart>
      <c:ser>
        <c:xVal><c:numRef><c:numCache><c:pt idx="0"><c:v>1</c:v></c:pt><c:pt idx="1"><c:v>2</c:v></c:pt></c:numCache></c:numRef></c:xVal>
        <c:yVal><c:numRef><c:numCache><c:pt idx="0"><c:v>10</c:v></c:pt><c:pt idx="1"><c:v>20</c:v></c:pt></c:numCache></c:numRef></c:yVal>
      </c:ser>
    </c:bubbleChart>
  </c:plotArea></c:chart>
</c:chartSpace>"#;
        let blocks = parse_chart(xml);
        assert!(circles(&blocks).is_empty(), "no invented bubbles");
        assert!(!blocks.is_empty(), "axes/table still emitted");
    }

    /// A `c:radarChart` with `style` ("standard" | "marker" | "filled"), one
    /// series of 3 categories (10/20/30) and a title.
    fn radar_chart_xml(style: &str) -> String {
        format!(
            r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:title><c:tx><c:rich><a:p xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:r><a:t>Ventes</a:t></a:r></a:p></c:rich></c:tx></c:title><c:plotArea>
    <c:radarChart>
      <c:radarStyle val="{style}"/>
      <c:ser>
        <c:tx><c:strRef><c:strCache><c:pt idx="0"><c:v>S1</c:v></c:pt></c:strCache></c:strRef></c:tx>
        <c:cat><c:strRef><c:strCache>
          <c:pt idx="0"><c:v>A</c:v></c:pt><c:pt idx="1"><c:v>B</c:v></c:pt><c:pt idx="2"><c:v>C</c:v></c:pt>
        </c:strCache></c:strRef></c:cat>
        <c:val><c:numRef><c:numCache>
          <c:pt idx="0"><c:v>10</c:v></c:pt><c:pt idx="1"><c:v>20</c:v></c:pt><c:pt idx="2"><c:v>30</c:v></c:pt>
        </c:numCache></c:numRef></c:val>
      </c:ser>
    </c:radarChart>
  </c:plotArea></c:chart>
</c:chartSpace>"#
        )
    }

    #[test]
    fn radar_data_labels_combine_categories_and_values() {
        let xml = radar_chart_xml("marker").replace(
            "<c:ser>",
            "<c:ser><c:dLbls><c:showVal val=\"1\"/><c:showCatName val=\"1\"/><c:separator> → </c:separator></c:dLbls>",
        );
        let blocks = parse_chart(&xml);
        let texts: Vec<String> = data_labels(&blocks)
            .into_iter()
            .map(|(t, _)| t)
            .filter(|t| t.contains(" → "))
            .collect();
        assert_eq!(texts, vec!["A → 10", "B → 20", "C → 30"]);
    }

    #[test]
    fn radar_data_label_position_center_follows_the_point() {
        let frame = |position: Option<&str>| {
            let position = position
                .map(|value| format!(r#"<c:dLblPos val="{value}"/>"#))
                .unwrap_or_default();
            let xml = radar_chart_xml("marker").replace(
                "<c:ser>",
                &format!(r#"<c:ser><c:dLbls><c:showVal val="1"/><c:showCatName val="1"/><c:separator> → </c:separator>{position}</c:dLbls>"#),
            );
            data_label_frame(&parse_chart(&xml), "A → 10")
        };
        let default = frame(None);
        for position in ["t", "b", "l", "r", "inEnd", "inBase", "outEnd", "bestFit"] {
            assert_eq!(frame(Some(position)), default);
        }
        let centered = frame(Some("ctr"));
        assert!(
            centered.y > default.y,
            "centre moves below the default top slot"
        );

        let (x0, y0, w, h) = plot_rect();
        let (cx, cy) = (x0 + w / 2.0, y0 + h / 2.0);
        let radius = w.min(h) / 2.0 * 0.85;
        let point_y = cy + radius / 3.0;
        assert!((centered.x + centered.w / 2.0 - cx).abs() < 1e-6);
        assert!((CHART_H - (centered.y + centered.h / 2.0) - point_y).abs() < 1e-6);
    }

    /// The series polygons of a radar rendering: closed shapes with ≥ 3
    /// segments (spokes have 2, rings are unfilled with Close too but stroke
    /// is the grid grey — the caller filters by fill/stroke colour).
    fn radar_series_polygon(blocks: &[Block]) -> Option<Shape> {
        shapes(blocks)
            .into_iter()
            .find(|s| {
                s.segments.len() >= 4
                    && matches!(s.segments.last(), Some(PathSeg::Close))
                    && s.stroke == Some(PALETTE[0])
            })
            .cloned()
    }

    #[test]
    fn radar_area_filled_renders_filled_series_polygon() {
        // radarStyle="filled" ⇒ the series polygon is FILLED (lightened) and
        // outlined, with vertices at the radar positions: the max point (30)
        // of the first category sits at the top of the plot (cx, cy + R),
        // R = min(w,h)/2 × 0.85 = 92.65 over the 218-high plot.
        let blocks = parse_chart(&radar_chart_xml("filled"));
        let polygon = radar_series_polygon(&blocks).expect("series polygon");
        assert!(polygon.fill.is_some(), "RadarArea fills the series polygon");
        // Vertices at the radar positions: category 0 (top spoke, value 10 →
        // r = R/3), and the max value (30 → r = R) at angle −5π/6.
        let radius = 218.0 / 2.0 * 0.85;
        let (cx, cy) = (46.0 + 422.0 / 2.0, 54.0 + 218.0 / 2.0);
        let top_vertex = polygon.segments.iter().any(|seg| match seg {
            PathSeg::Move(x, y) | PathSeg::Line(x, y) => {
                (*x - cx).abs() < 0.6 && (*y - (cy + radius / 3.0)).abs() < 0.6
            }
            _ => false,
        });
        assert!(
            top_vertex,
            "category-0 vertex at (cx, cy + R/3): {polygon:?}"
        );
        let max_vertex = polygon.segments.iter().any(|seg| match seg {
            PathSeg::Move(x, y) | PathSeg::Line(x, y) => {
                (*x - (cx - radius * 0.866)).abs() < 1.0 && (*y - (cy - radius * 0.5)).abs() < 0.6
            }
            _ => false,
        });
        assert!(max_vertex, "max value at r = R, angle −5π/6: {polygon:?}");
        let cells = table_cell_texts(&blocks);
        assert!(cells.iter().any(|c| c == "30"), "data table preserved");
        let texts = label_texts(&blocks);
        assert!(texts.iter().any(|t| t == "Ventes"), "title preserved");
    }

    #[test]
    fn radar_standard_and_marker_have_no_series_fill() {
        // Standard (and marker) radar: outline only — NO series fill (the
        // Excel meaning of the non-filled styles).
        for style in ["standard", "marker"] {
            let blocks = parse_chart(&radar_chart_xml(style));
            let polygon = radar_series_polygon(&blocks).expect("series polygon");
            assert!(
                polygon.fill.is_none(),
                "standard/marker radar must not fill the series ({style})"
            );
            assert_eq!(polygon.stroke, Some(PALETTE[0]), "outline kept");
        }
    }

    /// A `c:surfaceChart` / `c:surface3DChart` with one series and a title.
    fn surface_chart_xml(tag: &str) -> String {
        format!(
            r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:title><c:tx><c:rich><a:p xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:r><a:t>Relief</a:t></a:r></a:p></c:rich></c:tx></c:title><c:plotArea>
    <c:{tag}>
      <c:ser>
        <c:cat><c:strRef><c:strCache>
          <c:pt idx="0"><c:v>A</c:v></c:pt><c:pt idx="1"><c:v>B</c:v></c:pt>
        </c:strCache></c:strRef></c:cat>
        <c:val><c:numRef><c:numCache>
          <c:pt idx="0"><c:v>50</c:v></c:pt><c:pt idx="1"><c:v>95</c:v></c:pt>
        </c:numCache></c:numRef></c:val>
      </c:ser>
    </c:{tag}>
  </c:plotArea></c:chart>
</c:chartSpace>"#
        )
    }

    #[test]
    fn surface_chart_is_not_a_fake_line_chart() {
        // surfaceChart: no 3D here — the honest fallback names the type and
        // keeps title + data; NO fake 2D polyline.
        for tag in ["surfaceChart", "surface3DChart"] {
            let blocks = parse_chart(&surface_chart_xml(tag));
            assert!(
                !shapes(&blocks)
                    .iter()
                    .any(|s| s.fill.is_none() && s.stroke.is_some() && s.segments.len() >= 3),
                "no fake polyline for {tag}"
            );
            let texts = label_texts(&blocks);
            assert!(
                texts.iter().any(|t| t.contains("Surface")),
                "explicit type signal for {tag}: {texts:?}"
            );
            assert!(texts.iter().any(|t| t == "Relief"), "title preserved");
            let cells = table_cell_texts(&blocks);
            assert!(cells.iter().any(|c| c == "95"), "data preserved: {cells:?}");
        }
    }

    /// A chartSpace with a title and ONE series (cat A/B, val 50/95) inside
    /// a caller-provided plot element (`<c:xxxChart>…</c:xxxChart>`).
    fn chart_xml_with_plot(plot: &str) -> String {
        format!(
            r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:title><c:tx><c:rich><a:p xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:r><a:t>Titre</a:t></a:r></a:p></c:rich></c:tx></c:title><c:plotArea>
    {plot}
  </c:plotArea></c:chart>
</c:chartSpace>"#
        )
    }

    /// One series block (cat A/B, val 50/95).
    fn one_series() -> String {
        r#"<c:ser>
        <c:cat><c:strRef><c:strCache>
          <c:pt idx="0"><c:v>A</c:v></c:pt><c:pt idx="1"><c:v>B</c:v></c:pt>
        </c:strCache></c:strRef></c:cat>
        <c:val><c:numRef><c:numCache>
          <c:pt idx="0"><c:v>50</c:v></c:pt><c:pt idx="1"><c:v>95</c:v></c:pt>
        </c:numCache></c:numRef></c:val>
      </c:ser>"#
            .to_string()
    }

    #[test]
    fn unknown_chart_types_are_named_and_never_faked() {
        // Plot elements this engine does NOT know (sunburst, future types)
        // must NOT fall back to a fake line/column chart: a visible signal
        // names the element; title and data survive. (`ofPie`, `stock` and
        // the bar/line/area/pie 3D types have native renderers now — see
        // `chart_ofpie` / `chart_stock` / `chart_3d`; their non-canonical
        // variants still fall back.)
        let tag = "sunburstChart";
        let blocks = parse_chart(&chart_xml_with_plot(&format!(
            "<c:{tag}>{}</c:{tag}>",
            one_series()
        )));
        assert!(
            shapes(&blocks).is_empty(),
            "no invented geometry for {tag}: {:?}",
            shapes(&blocks).len()
        );
        let texts = label_texts(&blocks);
        assert!(
            texts.iter().any(|t| t.contains(tag)),
            "signal names {tag}: {texts:?}"
        );
        assert!(texts.iter().any(|t| t == "Titre"), "title preserved");
        let cells = table_cell_texts(&blocks);
        assert!(cells.iter().any(|c| c == "95"), "data preserved: {cells:?}");
    }

    #[test]
    fn combination_of_two_recognized_types_is_explicit_not_fused() {
        // barChart + scatterChart in one plotArea: a combination chart
        // (Column+Line has its own native renderer; this pair does not).
        // Never fused into the first type — explicit signal, no fake bars.
        let blocks = parse_chart(&chart_xml_with_plot(&format!(
            "<c:barChart>{}</c:barChart><c:scatterChart>{}</c:scatterChart>",
            one_series(),
            one_series()
        )));
        assert!(
            !shapes(&blocks).iter().any(|s| s.fill.is_some()),
            "no fake bars: {:?}",
            shapes(&blocks).len()
        );
        assert!(
            !shapes(&blocks)
                .iter()
                .any(|s| s.fill.is_none() && s.stroke.is_some() && s.segments.len() >= 3),
            "no fake polyline"
        );
        let texts = label_texts(&blocks);
        assert!(
            texts
                .iter()
                .any(|t| t.to_lowercase().contains("combination")),
            "signal names the combination: {texts:?}"
        );
        assert!(texts.iter().any(|t| t == "Titre"), "title preserved");
        let cells = table_cell_texts(&blocks);
        assert!(cells.iter().any(|c| c == "95"), "data preserved: {cells:?}");
    }

    #[test]
    fn two_groups_of_the_same_type_are_not_a_combination() {
        // Two barChart groups: same type — NOT a combination; bars render.
        let blocks = parse_chart(&chart_xml_with_plot(&format!(
            "<c:barChart>{}</c:barChart><c:barChart>{}</c:barChart>",
            one_series(),
            one_series()
        )));
        assert!(
            shapes(&blocks).iter().any(|s| s.fill.is_some()),
            "bars still render for same-type groups"
        );
    }

    /// A Column+Line combination chart: one `c:barChart` group (barDir as
    /// given, series "Cols" = 10/30) and one `c:lineChart` group (series
    /// "Tendance" = 50/95), categories A/B, title "Mixte".
    fn combo_column_line_xml(bar_dir: Option<&str>) -> String {
        let dir = bar_dir
            .map(|d| format!(r#"<c:barDir val="{d}"/>"#))
            .unwrap_or_default();
        format!(
            r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:title><c:tx><c:rich><a:p xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:r><a:t>Mixte</a:t></a:r></a:p></c:rich></c:tx></c:title><c:plotArea>
    <c:barChart>
      {dir}
      <c:ser>
        <c:tx><c:strRef><c:strCache><c:pt idx="0"><c:v>Cols</c:v></c:pt></c:strCache></c:strRef></c:tx>
        <c:cat><c:strRef><c:strCache>
          <c:pt idx="0"><c:v>A</c:v></c:pt><c:pt idx="1"><c:v>B</c:v></c:pt>
        </c:strCache></c:strRef></c:cat>
        <c:val><c:numRef><c:numCache>
          <c:pt idx="0"><c:v>10</c:v></c:pt><c:pt idx="1"><c:v>30</c:v></c:pt>
        </c:numCache></c:numRef></c:val>
      </c:ser>
    </c:barChart>
    <c:lineChart>
      <c:ser>
        <c:tx><c:strRef><c:strCache><c:pt idx="0"><c:v>Tendance</c:v></c:pt></c:strCache></c:strRef></c:tx>
        <c:cat><c:strRef><c:strCache>
          <c:pt idx="0"><c:v>A</c:v></c:pt><c:pt idx="1"><c:v>B</c:v></c:pt>
        </c:strCache></c:strRef></c:cat>
        <c:val><c:numRef><c:numCache>
          <c:pt idx="0"><c:v>50</c:v></c:pt><c:pt idx="1"><c:v>95</c:v></c:pt>
        </c:numCache></c:numRef></c:val>
      </c:ser>
    </c:lineChart>
  </c:plotArea></c:chart>
</c:chartSpace>"#
        )
    }

    /// Filled bar rectangles (fill Some, 5 segments, closed, wider than a
    /// 4-pt point marker or an 8-pt legend swatch).
    fn filled_bars(blocks: &[Block]) -> Vec<Shape> {
        shapes(blocks)
            .into_iter()
            .filter(|s| {
                if !(s.fill.is_some()
                    && s.segments.len() == 5
                    && matches!(s.segments.last(), Some(PathSeg::Close)))
                {
                    return false;
                }
                let xs: Vec<f64> = s
                    .segments
                    .iter()
                    .filter_map(|seg| match seg {
                        PathSeg::Move(x, _) | PathSeg::Line(x, _) => Some(*x),
                        _ => None,
                    })
                    .collect();
                let span = xs.iter().copied().fold(f64::NEG_INFINITY, f64::max)
                    - xs.iter().copied().fold(f64::INFINITY, f64::min);
                span > 10.0
            })
            .cloned()
            .collect()
    }

    #[test]
    fn combo_column_line_renders_bars_under_polyline() {
        let blocks = parse_chart(&combo_column_line_xml(None));
        // NO combination fallback: real geometry.
        let texts = label_texts(&blocks);
        assert!(
            !texts
                .iter()
                .any(|t| t.to_lowercase().contains("combination")),
            "no fallback signal: {texts:?}"
        );
        // The column series ("Cols", PALETTE[0]) draws bars at the grouped
        // slots: cat A bx = 46 + (211 − 168.8)/2 = 67.1, height 10/95·218.
        let bars = filled_bars(&blocks);
        assert_eq!(bars.len(), 2, "one bar per category: {bars:?}");
        let (x0, w) = (46.0, 422.0);
        let slot = w / 2.0;
        let group_w = slot * 0.8;
        let bx0 = x0 + (slot - group_w) / 2.0;
        let y_of = |v: f64| 54.0 + (v - 0.0) / 95.0 * 218.0;
        let bar_a = &bars[0];
        assert_eq!(bar_a.fill, Some(PALETTE[0]), "column series colour");
        let PathSeg::Move(bx, _) = bar_a.segments[0] else {
            panic!("bar segments");
        };
        assert!((bx - bx0).abs() < 0.6, "bar x at grouped slot: {bars:?}");
        let bar_h = bar_a
            .segments
            .iter()
            .map(|seg| match seg {
                PathSeg::Move(_, y) | PathSeg::Line(_, y) => *y,
                _ => f64::NAN,
            })
            .fold(0.0_f64, f64::max)
            - bar_a
                .segments
                .iter()
                .map(|seg| match seg {
                    PathSeg::Move(_, y) | PathSeg::Line(_, y) => *y,
                    _ => f64::NAN,
                })
                .fold(f64::INFINITY, f64::min);
        assert!(
            (bar_h - (y_of(10.0) - 54.0)).abs() < 0.6,
            "bar height ∝ value 10/95: {bars:?}"
        );
        // The line series ("Tendance", PALETTE[1]) draws a polyline ON TOP at
        // slot centres with its real values: (151.5, 168.74) → (362.5, 272).
        let polyline = shapes(&blocks).into_iter().find(|s| {
            s.fill.is_none()
                && s.stroke == Some(PALETTE[1])
                && s.segments.len() == 2
                && matches!(s.segments[0], PathSeg::Move(..))
        });
        let Some(polyline) = polyline else {
            panic!("line-series polyline (PALETTE[1]) missing");
        };
        let PathSeg::Move(mx, my) = polyline.segments[0] else {
            panic!()
        };
        let PathSeg::Line(lx, ly) = polyline.segments[1] else {
            panic!()
        };
        assert!((mx - 151.5).abs() < 0.6, "polyline starts at slot A centre");
        assert!((my - y_of(50.0)).abs() < 0.6, "polyline Y for value 50");
        assert!((lx - 362.5).abs() < 0.6, "polyline ends at slot B centre");
        assert!((ly - y_of(95.0)).abs() < 0.6, "polyline Y for value 95");
        // One axis (6 nice-step grid lines), one legend entry per series.
        let grid_lines = shapes(&blocks)
            .iter()
            .filter(|s| s.stroke == Some(GRID_RGB) && s.segments.len() == 2)
            .count();
        assert_eq!(
            grid_lines, 6,
            "one shared value axis (nice-step grid lines)"
        );
        for name in ["Cols", "Tendance"] {
            assert_eq!(
                texts.iter().filter(|t| *t == name).count(),
                1,
                "one legend entry for {name}: {texts:?}"
            );
        }
        assert!(texts.iter().any(|t| t == "Mixte"), "title preserved");
        let cells = table_cell_texts(&blocks);
        for want in ["Cols", "Tendance", "30", "95"] {
            assert!(
                cells.iter().any(|c| c == want),
                "table cell {want}: {cells:?}"
            );
        }
    }

    #[test]
    fn combo_with_horizontal_bar_or_scatter_stays_explicit_fallback() {
        // barDir="bar" (horizontal bars) + lineChart, and scatterChart +
        // lineChart: not the native Column+Line path — Combination fallback.
        let blocks = parse_chart(&combo_column_line_xml(Some("bar")));
        assert!(
            !shapes(&blocks).iter().any(|s| s.fill.is_some()),
            "no bars for horizontal-bar combo"
        );
        let texts = label_texts(&blocks);
        assert!(
            texts
                .iter()
                .any(|t| t.to_lowercase().contains("combination")),
            "combination signal for bar-combo: {texts:?}"
        );
        // lineChart + scatterChart.
        let blocks = parse_chart(&chart_xml_with_plot(&format!(
            "<c:lineChart>{}</c:lineChart><c:scatterChart>{}</c:scatterChart>",
            one_series(),
            one_series()
        )));
        let texts = label_texts(&blocks);
        assert!(
            texts
                .iter()
                .any(|t| t.to_lowercase().contains("combination")),
            "combination signal for scatter-combo: {texts:?}"
        );
        assert!(shapes(&blocks).is_empty(), "no geometry for scatter-combo");
    }

    const BAR_CHART: &str = r#"<?xml version="1.0"?>
<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"
              xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <c:chart>
    <c:title><c:tx><c:rich><a:p><a:r><a:t>Quarterly Sales</a:t></a:r></a:p></c:rich></c:tx></c:title>
    <c:plotArea>
      <c:barChart>
        <c:barDir val="col"/>
        <c:grouping val="clustered"/>
        <c:ser>
          <c:idx val="0"/>
          <c:tx><c:strRef><c:strCache><c:pt idx="0"><c:v>Revenue</c:v></c:pt></c:strCache></c:strRef></c:tx>
          <c:cat>
            <c:strRef><c:strCache>
              <c:pt idx="0"><c:v>Q1</c:v></c:pt>
              <c:pt idx="1"><c:v>Q2</c:v></c:pt>
              <c:pt idx="2"><c:v>Q3</c:v></c:pt>
            </c:strCache></c:strRef>
          </c:cat>
          <c:val>
            <c:numRef><c:numCache>
              <c:pt idx="0"><c:v>10</c:v></c:pt>
              <c:pt idx="1"><c:v>25</c:v></c:pt>
              <c:pt idx="2"><c:v>17</c:v></c:pt>
            </c:numCache></c:numRef>
          </c:val>
        </c:ser>
        <c:axId val="1"/>
        <c:axId val="2"/>
      </c:barChart>
      <c:catAx><c:axId val="1"/></c:catAx>
      <c:valAx><c:axId val="2"/></c:valAx>
    </c:plotArea>
    <c:legend><c:legendPos val="b"/></c:legend>
  </c:chart>
</c:chartSpace>"#;

    fn bar_chart_with_scaling(scaling: &str) -> Chart {
        let axis =
            format!(r#"<c:valAx><c:axId val="2"/><c:scaling>{scaling}</c:scaling></c:valAx>"#);
        parse_chart_xml(&BAR_CHART.replace(r#"<c:valAx><c:axId val="2"/></c:valAx>"#, &axis))
    }

    #[test]
    fn bar_value_axis_explicit_bounds_override_auto_scale() {
        assert_eq!(
            value_range(&bar_chart_with_scaling(
                r#"<c:min val="0"/><c:max val="50"/>"#
            )),
            (0.0, 50.0)
        );
        assert_eq!(
            value_range(&bar_chart_with_scaling(
                r#"<c:min val="10"/><c:max val="20"/>"#
            )),
            (10.0, 20.0)
        );
    }

    #[test]
    fn bar_value_axis_invalid_bounds_retain_auto_scale() {
        for scaling in [
            r#"<c:min val="50"/><c:max val="10"/>"#,
            r#"<c:min val="25"/><c:max val="25"/>"#,
            r#"<c:min val="NaN"/><c:max val="50"/>"#,
            r#"<c:min val="0"/><c:max val="inf"/>"#,
            r#"<c:min/><c:max val="50"/>"#,
            r#"<c:min val="0"/><c:max/>"#,
        ] {
            assert_eq!(
                value_range(&bar_chart_with_scaling(scaling)),
                (0.0, 25.0),
                "invalid scaling must retain the automatic range: {scaling}"
            );
        }
    }

    #[test]
    fn bar_value_axis_multiple_axes_retain_auto_scale() {
        let xml = BAR_CHART.replace(
            r#"<c:valAx><c:axId val="2"/></c:valAx>"#,
            r#"<c:valAx><c:axId val="2"/><c:scaling><c:max val="50"/></c:scaling></c:valAx>
               <c:valAx><c:axId val="4"/><c:scaling><c:max val="5"/></c:scaling></c:valAx>"#,
        );
        assert_eq!(value_range(&parse_chart_xml(&xml)), (0.0, 25.0));
    }

    #[test]
    fn value_axis_delete_hides_only_the_value_axis() {
        let column = BAR_CHART.to_string();
        let horizontal = BAR_CHART.replace(r#"<c:barDir val="col"/>"#, r#"<c:barDir val="bar"/>"#);
        let line = BAR_CHART
            .replace("<c:barChart>", "<c:lineChart>")
            .replace("</c:barChart>", "</c:lineChart>")
            .replace(r#"<c:barDir val="col"/>"#, "");
        for source in [column, horizontal, line] {
            let reference = parse_chart(&source);
            let xml = source.replace(
                r#"<c:valAx><c:axId val="2"/></c:valAx>"#,
                r#"<c:valAx><c:axId val="2"/><c:title><c:tx><c:rich><a:p><a:r><a:t>UNITS</a:t></a:r></a:p></c:rich></c:tx></c:title><c:delete/></c:valAx>"#,
            );
            let blocks = parse_chart(&xml);
            let texts = label_texts(&blocks);
            for tick in ["0", "5", "10", "15", "20", "25"] {
                assert!(
                    !texts.iter().any(|text| text == tick),
                    "deleted tick {tick}"
                );
            }
            for category in ["Q1", "Q2", "Q3"] {
                assert!(texts.iter().any(|text| text == category));
            }
            assert!(!texts.iter().any(|text| text == "UNITS"));
            assert_eq!(text_path_shapes(&blocks), text_path_shapes(&reference));

            let grid_count = |blocks: &[Block]| {
                shapes(blocks)
                    .into_iter()
                    .filter(|shape| shape.stroke == Some(GRID_RGB))
                    .count()
            };
            assert_eq!(grid_count(&blocks), grid_count(&reference));
            let axis_line_count = |blocks: &[Block]| {
                shapes(blocks)
                    .into_iter()
                    .filter(|shape| {
                        shape.stroke == Some(AXIS_RGB)
                            && shape.segments.len() == 2
                            && matches!(shape.segments[0], PathSeg::Move(..))
                            && matches!(shape.segments[1], PathSeg::Line(..))
                    })
                    .count()
            };
            assert_eq!(axis_line_count(&blocks), axis_line_count(&reference) - 1);
        }
    }

    #[test]
    fn value_axis_delete_with_multiple_axes_keeps_existing_rendering() {
        let xml = BAR_CHART.replace(
            r#"<c:valAx><c:axId val="2"/></c:valAx>"#,
            r#"<c:valAx><c:axId val="2"/><c:delete val="1"/></c:valAx><c:valAx><c:axId val="4"/></c:valAx>"#,
        );
        assert_eq!(parse_chart(&xml), parse_chart(BAR_CHART));
    }

    #[test]
    fn value_axis_delete_zero_matches_an_omitted_option() {
        let xml = BAR_CHART.replace(
            r#"<c:valAx><c:axId val="2"/></c:valAx>"#,
            r#"<c:valAx><c:axId val="2"/><c:delete val="0"/></c:valAx>"#,
        );
        assert_eq!(parse_chart(&xml), parse_chart(BAR_CHART));
    }

    #[test]
    fn value_axis_tick_label_position_none_hides_only_value_labels() {
        let column = BAR_CHART.to_string();
        let horizontal = BAR_CHART.replace(r#"<c:barDir val="col"/>"#, r#"<c:barDir val="bar"/>"#);
        let line = BAR_CHART
            .replace("<c:barChart>", "<c:lineChart>")
            .replace("</c:barChart>", "</c:lineChart>")
            .replace(r#"<c:barDir val="col"/>"#, "");
        for source in [column, horizontal, line] {
            let titled = source.replace(
                r#"<c:valAx><c:axId val="2"/></c:valAx>"#,
                r#"<c:valAx><c:axId val="2"/><c:title><c:tx><c:rich><a:p><a:r><a:t>UNITS</a:t></a:r></a:p></c:rich></c:tx></c:title></c:valAx>"#,
            );
            let xml = titled.replace("</c:valAx>", "<c:tickLblPos val=\"none\"/></c:valAx>");
            let reference = parse_chart(&titled);
            let blocks = parse_chart(&xml);
            let texts = label_texts(&blocks);
            for tick in ["0", "5", "10", "15", "20", "25"] {
                assert!(!texts.iter().any(|text| text == tick));
            }
            for category in ["Q1", "Q2", "Q3"] {
                assert!(texts.iter().any(|text| text == category));
            }
            assert_eq!(shapes(&blocks), shapes(&reference));
        }
    }

    #[test]
    fn value_axis_major_tick_marks_follow_mode_and_plot_orientation() {
        let column = BAR_CHART.to_string();
        let horizontal = BAR_CHART.replace(r#"<c:barDir val="col"/>"#, r#"<c:barDir val="bar"/>"#);
        let line = BAR_CHART
            .replace("<c:barChart>", "<c:lineChart>")
            .replace("</c:barChart>", "</c:lineChart>")
            .replace(r#"<c:barDir val="col"/>"#, "");
        let area = line
            .replace("<c:lineChart>", "<c:areaChart>")
            .replace("</c:lineChart>", "</c:areaChart>");
        for (source, is_horizontal) in [
            (column, false),
            (horizontal, true),
            (line, false),
            (area, false),
        ] {
            for mode in ["in", "out", "cross"] {
                let reference = parse_chart(&source);
                let xml = source.replace(
                    r#"<c:valAx><c:axId val="2"/></c:valAx>"#,
                    &format!(
                        r#"<c:valAx><c:axId val="2"/><c:majorTickMark val="{mode}"/></c:valAx>"#
                    ),
                );
                let blocks = parse_chart(&xml);
                let reference_shapes = shapes(&reference);
                let ticks: Vec<_> = shapes(&blocks)
                    .into_iter()
                    .filter(|shape| !reference_shapes.contains(shape))
                    .collect();
                assert_eq!(ticks.len(), 6, "{mode} ticks at 0,5,…,25");
                let (x0, y0, _w, _h) = plot_rect();
                let (x, y, tx, ty) = match (mode, is_horizontal) {
                    ("in", false) => (x0, y0, x0 + 3.0, y0),
                    ("out", false) => (x0, y0, x0 - 3.0, y0),
                    ("cross", false) => (x0 - 3.0, y0, x0 + 3.0, y0),
                    ("in", true) => (x0, y0, x0, y0 + 3.0),
                    ("out", true) => (x0, y0, x0, y0 - 3.0),
                    ("cross", true) => (x0, y0 - 3.0, x0, y0 + 3.0),
                    _ => unreachable!(),
                };
                assert!(
                    ticks.iter().any(|shape| {
                        matches!(
                            shape.segments.as_slice(),
                            [PathSeg::Move(mx, my), PathSeg::Line(lx, ly)]
                                if (*mx - x).abs() < 1e-9
                                    && (*my - y).abs() < 1e-9
                                    && (*lx - tx).abs() < 1e-9
                                    && (*ly - ty).abs() < 1e-9
                        )
                    }),
                    "wrong {mode} endpoints, horizontal={is_horizontal}"
                );
                assert_eq!(label_texts(&blocks), label_texts(&reference));
            }
        }
    }

    #[test]
    fn value_major_tick_mark_without_val_uses_office_outer_default() {
        let xml = BAR_CHART.replace(
            r#"<c:valAx><c:axId val="2"/></c:valAx>"#,
            r#"<c:valAx><c:axId val="2"/><c:majorTickMark/></c:valAx>"#,
        );
        let reference = BAR_CHART.replace(
            r#"<c:valAx><c:axId val="2"/></c:valAx>"#,
            r#"<c:valAx><c:axId val="2"/><c:majorTickMark val="out"/></c:valAx>"#,
        );
        assert_eq!(parse_chart(&xml), parse_chart(&reference));
        assert_ne!(parse_chart(&xml), parse_chart(BAR_CHART));
    }

    #[test]
    fn value_tick_marks_respect_axis_visibility_and_context() {
        for (axis, reference_axis) in [
            (
                r#"<c:axId val="2"/><c:majorTickMark val="none"/>"#,
                r#"<c:axId val="2"/>"#,
            ),
            (
                r#"<c:axId val="2"/><c:majorTickMark val="out"/></c:valAx><c:valAx><c:axId val="4"/>"#,
                r#"<c:axId val="2"/></c:valAx><c:valAx><c:axId val="4"/>"#,
            ),
            (
                r#"<c:axId val="2"/><c:delete val="1"/><c:majorTickMark val="out"/>"#,
                r#"<c:axId val="2"/><c:delete val="1"/>"#,
            ),
        ] {
            let xml = BAR_CHART.replace(
                r#"<c:valAx><c:axId val="2"/></c:valAx>"#,
                &format!("<c:valAx>{axis}</c:valAx>"),
            );
            let reference = BAR_CHART.replace(
                r#"<c:valAx><c:axId val="2"/></c:valAx>"#,
                &format!("<c:valAx>{reference_axis}</c:valAx>"),
            );
            assert_eq!(parse_chart(&xml), parse_chart(&reference));
        }
    }

    #[test]
    fn category_axis_tick_label_position_none_hides_only_category_labels() {
        let column = BAR_CHART.to_string();
        let horizontal = BAR_CHART.replace(r#"<c:barDir val="col"/>"#, r#"<c:barDir val="bar"/>"#);
        let line = BAR_CHART
            .replace("<c:barChart>", "<c:lineChart>")
            .replace("</c:barChart>", "</c:lineChart>")
            .replace(r#"<c:barDir val="col"/>"#, "");
        for source in [column, horizontal, line] {
            let titled = source.replace(
                r#"<c:catAx><c:axId val="1"/></c:catAx>"#,
                r#"<c:catAx><c:axId val="1"/><c:title><c:tx><c:rich><a:p><a:r><a:t>CATEGORIES</a:t></a:r></a:p></c:rich></c:tx></c:title></c:catAx>"#,
            );
            let xml = titled.replace("</c:catAx>", "<c:tickLblPos val=\"none\"/></c:catAx>");
            let reference = parse_chart(&titled);
            let blocks = parse_chart(&xml);
            let texts = label_texts(&blocks);
            for category in ["Q1", "Q2", "Q3"] {
                assert!(!texts.iter().any(|text| text == category));
            }
            assert!(texts.iter().any(|text| text == "0"));
            assert_eq!(shapes(&blocks), shapes(&reference));
        }
    }

    #[test]
    fn category_tick_label_skip_thins_labels_without_changing_geometry() {
        let column = BAR_CHART.to_string();
        let horizontal = BAR_CHART.replace(r#"<c:barDir val="col"/>"#, r#"<c:barDir val="bar"/>"#);
        let line = BAR_CHART
            .replace("<c:barChart>", "<c:lineChart>")
            .replace("</c:barChart>", "</c:lineChart>")
            .replace(r#"<c:barDir val="col"/>"#, "");
        let area = line
            .replace("<c:lineChart>", "<c:areaChart>")
            .replace("</c:lineChart>", "</c:areaChart>");
        for source in [column, horizontal, line, area] {
            let reference = parse_chart(&source);
            let xml = source.replace(
                r#"<c:catAx><c:axId val="1"/></c:catAx>"#,
                r#"<c:catAx><c:axId val="1"/><c:tickLblSkip val="2"/></c:catAx>"#,
            );
            let blocks = parse_chart(&xml);
            let texts = label_texts(&blocks);
            assert!(texts.iter().any(|text| text == "Q1"));
            assert!(!texts.iter().any(|text| text == "Q2"));
            assert!(texts.iter().any(|text| text == "Q3"));
            assert!(texts.iter().any(|text| text == "0"));
            assert_eq!(shapes(&blocks), shapes(&reference));
        }
    }

    #[test]
    fn category_tick_label_skip_invalid_values_match_an_omitted_option() {
        for value in ["0", "-2", "NaN"] {
            let xml = BAR_CHART.replace(
                r#"<c:catAx><c:axId val="1"/></c:catAx>"#,
                &format!(r#"<c:catAx><c:axId val="1"/><c:tickLblSkip val="{value}"/></c:catAx>"#),
            );
            assert_eq!(parse_chart(&xml), parse_chart(BAR_CHART));
        }
    }

    #[test]
    fn category_tick_label_skip_with_multiple_axes_keeps_existing_rendering() {
        let xml = BAR_CHART.replace(
            r#"<c:catAx><c:axId val="1"/></c:catAx>"#,
            r#"<c:catAx><c:axId val="1"/><c:tickLblSkip val="2"/></c:catAx><c:catAx><c:axId val="3"/></c:catAx>"#,
        );
        assert_eq!(parse_chart(&xml), parse_chart(BAR_CHART));
    }

    #[test]
    fn category_tick_mark_skip_thins_explicit_outer_ticks() {
        let column = BAR_CHART.to_string();
        let horizontal = BAR_CHART.replace(r#"<c:barDir val="col"/>"#, r#"<c:barDir val="bar"/>"#);
        let line = BAR_CHART
            .replace("<c:barChart>", "<c:lineChart>")
            .replace("</c:barChart>", "</c:lineChart>")
            .replace(r#"<c:barDir val="col"/>"#, "");
        let area = line
            .replace("<c:lineChart>", "<c:areaChart>")
            .replace("</c:lineChart>", "</c:areaChart>");
        for (source, is_horizontal) in [
            (column, false),
            (horizontal, true),
            (line, false),
            (area, false),
        ] {
            let reference = parse_chart(&source);
            let xml = source.replace(
                r#"<c:catAx><c:axId val="1"/></c:catAx>"#,
                r#"<c:catAx><c:axId val="1"/><c:majorTickMark val="out"/><c:tickMarkSkip val="2"/></c:catAx>"#,
            );
            let blocks = parse_chart(&xml);
            let reference_shapes = shapes(&reference);
            let ticks: Vec<_> = shapes(&blocks)
                .into_iter()
                .filter(|shape| !reference_shapes.contains(shape))
                .collect();
            assert_eq!(ticks.len(), 2, "indices 0 and 2 only");
            let (x0, y0, w, h) = plot_rect();
            let expected = if is_horizontal {
                let slot = h / 3.0;
                vec![
                    (x0, y0 + 3.0 * slot, x0 - 3.0, y0 + 3.0 * slot),
                    (x0, y0 + slot, x0 - 3.0, y0 + slot),
                ]
            } else {
                let slot = w / 3.0;
                vec![
                    (x0, y0, x0, y0 - 3.0),
                    (x0 + 2.0 * slot, y0, x0 + 2.0 * slot, y0 - 3.0),
                ]
            };
            for (x, y, lx, ly) in expected {
                assert!(
                    ticks.iter().any(|shape| {
                        shape.stroke == Some(AXIS_RGB)
                            && matches!(
                                shape.segments.as_slice(),
                                [PathSeg::Move(mx, my), PathSeg::Line(tx, ty)]
                                    if (*mx - x).abs() < 1e-9
                                        && (*my - y).abs() < 1e-9
                                        && (*tx - lx).abs() < 1e-9
                                        && (*ty - ly).abs() < 1e-9
                            )
                    }),
                    "missing outer tick at ({x}, {y})"
                );
            }
            assert_eq!(label_texts(&blocks), label_texts(&reference));
        }
    }

    #[test]
    fn category_major_tick_mark_without_val_uses_office_outer_default() {
        let xml = BAR_CHART.replace(
            r#"<c:catAx><c:axId val="1"/></c:catAx>"#,
            r#"<c:catAx><c:axId val="1"/><c:majorTickMark/></c:catAx>"#,
        );
        let reference = BAR_CHART.replace(
            r#"<c:catAx><c:axId val="1"/></c:catAx>"#,
            r#"<c:catAx><c:axId val="1"/><c:majorTickMark val="out"/></c:catAx>"#,
        );
        assert_eq!(parse_chart(&xml), parse_chart(&reference));
        assert_ne!(parse_chart(&xml), parse_chart(BAR_CHART));
    }

    #[test]
    fn category_tick_mark_in_and_cross_use_axis_relative_endpoints() {
        for is_horizontal in [false, true] {
            let source = if is_horizontal {
                BAR_CHART.replace(r#"<c:barDir val="col"/>"#, r#"<c:barDir val="bar"/>"#)
            } else {
                BAR_CHART.to_string()
            };
            for mode in ["in", "cross"] {
                let reference = parse_chart(&source);
                let xml = source.replace(
                    r#"<c:catAx><c:axId val="1"/></c:catAx>"#,
                    &format!(
                        r#"<c:catAx><c:axId val="1"/><c:majorTickMark val="{mode}"/></c:catAx>"#
                    ),
                );
                let blocks = parse_chart(&xml);
                let reference_shapes = shapes(&reference);
                let ticks: Vec<_> = shapes(&blocks)
                    .into_iter()
                    .filter(|shape| !reference_shapes.contains(shape))
                    .collect();
                assert_eq!(ticks.len(), 4, "{mode} ticks at every boundary");
                let (x0, y0, _w, h) = plot_rect();
                let (x, y) = if is_horizontal {
                    (x0, y0 + h)
                } else {
                    (x0, y0)
                };
                let (dx1, dy1, dx2, dy2) = match (mode, is_horizontal) {
                    ("in", false) => (0.0, 0.0, 0.0, 3.0),
                    ("in", true) => (0.0, 0.0, 3.0, 0.0),
                    ("cross", false) => (0.0, -3.0, 0.0, 3.0),
                    ("cross", true) => (-3.0, 0.0, 3.0, 0.0),
                    _ => unreachable!(),
                };
                assert!(
                    ticks.iter().any(|shape| {
                        matches!(
                            shape.segments.as_slice(),
                            [PathSeg::Move(mx, my), PathSeg::Line(tx, ty)]
                                if (*mx - (x + dx1)).abs() < 1e-9
                                    && (*my - (y + dy1)).abs() < 1e-9
                                    && (*tx - (x + dx2)).abs() < 1e-9
                                    && (*ty - (y + dy2)).abs() < 1e-9
                        )
                    }),
                    "wrong {mode} endpoints, horizontal={is_horizontal}"
                );
                assert_eq!(label_texts(&blocks), label_texts(&reference));
            }
        }
    }

    #[test]
    fn category_explicit_outer_ticks_default_to_every_boundary() {
        let xml = BAR_CHART.replace(
            r#"<c:catAx><c:axId val="1"/></c:catAx>"#,
            r#"<c:catAx><c:axId val="1"/><c:majorTickMark val="out"/></c:catAx>"#,
        );
        let reference = parse_chart(BAR_CHART);
        let reference_shapes = shapes(&reference);
        let blocks = parse_chart(&xml);
        let ticks: Vec<_> = shapes(&blocks)
            .into_iter()
            .filter(|shape| !reference_shapes.contains(shape))
            .collect();
        assert_eq!(ticks.len(), 4, "three categories have four boundaries");
        assert_eq!(label_texts(&blocks), label_texts(&reference));
    }

    #[test]
    fn category_tick_mark_skip_invalid_values_match_an_omitted_option() {
        let reference_xml = BAR_CHART.replace(
            r#"<c:catAx><c:axId val="1"/></c:catAx>"#,
            r#"<c:catAx><c:axId val="1"/><c:majorTickMark val="out"/></c:catAx>"#,
        );
        let reference = parse_chart(&reference_xml);
        for value in ["0", "-2", "NaN"] {
            let xml = BAR_CHART.replace(
                r#"<c:catAx><c:axId val="1"/></c:catAx>"#,
                &format!(r#"<c:catAx><c:axId val="1"/><c:majorTickMark val="out"/><c:tickMarkSkip val="{value}"/></c:catAx>"#),
            );
            assert_eq!(parse_chart(&xml), reference);
        }
    }

    #[test]
    fn category_tick_marks_respect_axis_visibility_and_context() {
        for (axis, reference_axis) in [
            (
                r#"<c:axId val="1"/><c:majorTickMark val="none"/><c:tickMarkSkip val="2"/>"#,
                r#"<c:axId val="1"/>"#,
            ),
            (
                r#"<c:axId val="1"/><c:majorTickMark val="out"/><c:tickMarkSkip val="2"/></c:catAx><c:catAx><c:axId val="3"/>"#,
                r#"<c:axId val="1"/></c:catAx><c:catAx><c:axId val="3"/>"#,
            ),
            (
                r#"<c:axId val="1"/><c:delete val="1"/><c:majorTickMark val="out"/><c:tickMarkSkip val="2"/>"#,
                r#"<c:axId val="1"/><c:delete val="1"/>"#,
            ),
        ] {
            let xml = BAR_CHART.replace(
                r#"<c:catAx><c:axId val="1"/></c:catAx>"#,
                &format!("<c:catAx>{axis}</c:catAx>"),
            );
            let reference = BAR_CHART.replace(
                r#"<c:catAx><c:axId val="1"/></c:catAx>"#,
                &format!("<c:catAx>{reference_axis}</c:catAx>"),
            );
            assert_eq!(parse_chart(&xml), parse_chart(&reference));
        }
    }

    #[test]
    fn category_label_offset_moves_only_category_labels() {
        let column = BAR_CHART.to_string();
        let horizontal = BAR_CHART.replace(r#"<c:barDir val="col"/>"#, r#"<c:barDir val="bar"/>"#);
        let line = BAR_CHART
            .replace("<c:barChart>", "<c:lineChart>")
            .replace("</c:barChart>", "</c:lineChart>")
            .replace(r#"<c:barDir val="col"/>"#, "");
        let area = line
            .replace("<c:lineChart>", "<c:areaChart>")
            .replace("</c:lineChart>", "</c:areaChart>");
        for (source, is_horizontal) in [
            (column, false),
            (horizontal, true),
            (line, false),
            (area, false),
        ] {
            let reference = parse_chart(&source);
            let xml = source.replace(
                r#"<c:catAx><c:axId val="1"/></c:catAx>"#,
                r#"<c:catAx><c:axId val="1"/><c:lblOffset val="200"/></c:catAx>"#,
            );
            let blocks = parse_chart(&xml);
            let before = label_frame(&reference, "Q1");
            let after = label_frame(&blocks, "Q1");
            if is_horizontal {
                assert!((after.x - before.x).abs() < 1e-9);
                assert!((after.y - before.y).abs() < 1e-9);
                assert!((after.w - (before.w - 4.0)).abs() < 1e-9);
            } else {
                assert!((after.x - before.x).abs() < 1e-9);
                assert!((after.y - (before.y + 3.0)).abs() < 1e-9);
                assert!((after.w - before.w).abs() < 1e-9);
            }
            assert_eq!(label_frame(&blocks, "0"), label_frame(&reference, "0"));
            assert_eq!(shapes(&blocks), shapes(&reference));
        }
    }

    #[test]
    fn category_label_offset_default_and_invalid_values_match_an_omitted_option() {
        for value in ["100", "1001", "-1", "NaN"] {
            let xml = BAR_CHART.replace(
                r#"<c:catAx><c:axId val="1"/></c:catAx>"#,
                &format!(r#"<c:catAx><c:axId val="1"/><c:lblOffset val="{value}"/></c:catAx>"#),
            );
            assert_eq!(parse_chart(&xml), parse_chart(BAR_CHART));
        }
    }

    #[test]
    fn category_label_offset_with_multiple_axes_keeps_existing_rendering() {
        let xml = BAR_CHART.replace(
            r#"<c:catAx><c:axId val="1"/></c:catAx>"#,
            r#"<c:catAx><c:axId val="1"/><c:lblOffset val="200"/></c:catAx><c:catAx><c:axId val="3"/></c:catAx>"#,
        );
        assert_eq!(parse_chart(&xml), parse_chart(BAR_CHART));
    }

    #[test]
    fn category_axis_delete_hides_only_the_category_axis() {
        let column = BAR_CHART.to_string();
        let horizontal = BAR_CHART.replace(r#"<c:barDir val="col"/>"#, r#"<c:barDir val="bar"/>"#);
        let line = BAR_CHART
            .replace("<c:barChart>", "<c:lineChart>")
            .replace("</c:barChart>", "</c:lineChart>")
            .replace(r#"<c:barDir val="col"/>"#, "");
        for source in [column, horizontal, line] {
            let reference = parse_chart(&source);
            let xml = source.replace(
                r#"<c:catAx><c:axId val="1"/></c:catAx>"#,
                r#"<c:catAx><c:axId val="1"/><c:title><c:tx><c:rich><a:p><a:r><a:t>CATEGORIES</a:t></a:r></a:p></c:rich></c:tx></c:title><c:delete/></c:catAx>"#,
            );
            let blocks = parse_chart(&xml);
            let texts = label_texts(&blocks);
            for category in ["Q1", "Q2", "Q3"] {
                assert!(!texts.iter().any(|text| text == category));
            }
            assert!(texts.iter().any(|text| text == "0"));
            assert!(!texts.iter().any(|text| text == "CATEGORIES"));
            assert_eq!(text_path_shapes(&blocks), text_path_shapes(&reference));

            let grid_count = |blocks: &[Block]| {
                shapes(blocks)
                    .into_iter()
                    .filter(|shape| shape.stroke == Some(GRID_RGB))
                    .count()
            };
            assert_eq!(grid_count(&blocks), grid_count(&reference));
            let axis_line_count = |blocks: &[Block]| {
                shapes(blocks)
                    .into_iter()
                    .filter(|shape| {
                        shape.stroke == Some(AXIS_RGB)
                            && shape.segments.len() == 2
                            && matches!(shape.segments[0], PathSeg::Move(..))
                            && matches!(shape.segments[1], PathSeg::Line(..))
                    })
                    .count()
            };
            assert_eq!(axis_line_count(&blocks), axis_line_count(&reference) - 1);
        }
    }

    #[test]
    fn category_axis_delete_with_multiple_axes_keeps_existing_rendering() {
        let xml = BAR_CHART.replace(
            r#"<c:catAx><c:axId val="1"/></c:catAx>"#,
            r#"<c:catAx><c:axId val="1"/><c:delete val="1"/></c:catAx><c:catAx><c:axId val="3"/></c:catAx>"#,
        );
        assert_eq!(parse_chart(&xml), parse_chart(BAR_CHART));
    }

    #[test]
    fn category_axis_delete_zero_matches_an_omitted_option() {
        let xml = BAR_CHART.replace(
            r#"<c:catAx><c:axId val="1"/></c:catAx>"#,
            r#"<c:catAx><c:axId val="1"/><c:delete val="0"/></c:catAx>"#,
        );
        assert_eq!(parse_chart(&xml), parse_chart(BAR_CHART));
    }

    #[test]
    fn bar_major_unit_controls_tick_spacing() {
        let xml = BAR_CHART.replace(
            r#"<c:valAx><c:axId val="2"/></c:valAx>"#,
            r#"<c:valAx><c:axId val="2"/><c:scaling><c:min val="0"/><c:max val="20"/></c:scaling><c:majorUnit val="2"/></c:valAx>"#,
        );
        let blocks = parse_chart(&xml);
        let (_, y0, _, h) = plot_rect();
        let mut ticks: Vec<f64> = shapes(&blocks)
            .into_iter()
            .filter(|shape| shape.stroke == Some(GRID_RGB))
            .filter_map(|shape| match shape.segments.first() {
                Some(PathSeg::Move(_, y)) => Some(*y),
                _ => None,
            })
            .collect();
        ticks.sort_by(f64::total_cmp);
        let expected: Vec<f64> = (0..=10)
            .map(|index| map_value_y(index as f64 * 2.0, 0.0, 20.0, y0, h))
            .collect();
        assert_eq!(ticks.len(), expected.len(), "two-point major ticks");
        for (actual, expected) in ticks.into_iter().zip(expected) {
            assert!((actual - expected).abs() < 1e-9);
        }
    }

    #[test]
    fn bar_major_unit_horizontal_ticks_match_explicit_step() {
        let xml = BAR_CHART
            .replace(r#"<c:barDir val="col"/>"#, r#"<c:barDir val="bar"/>"#)
            .replace(
                r#"<c:valAx><c:axId val="2"/></c:valAx>"#,
                r#"<c:valAx><c:axId val="2"/><c:scaling><c:min val="0"/><c:max val="20"/></c:scaling><c:majorUnit val="2"/></c:valAx>"#,
            );
        let blocks = parse_chart(&xml);
        let (x0, _, w, _) = plot_rect();
        let mut ticks: Vec<f64> = shapes(&blocks)
            .into_iter()
            .filter(|shape| shape.stroke == Some(GRID_RGB))
            .filter_map(|shape| match shape.segments.first() {
                Some(PathSeg::Move(x, _)) => Some(*x),
                _ => None,
            })
            .collect();
        ticks.sort_by(f64::total_cmp);
        let expected: Vec<f64> = (0..=10)
            .map(|index| map_value_x(index as f64 * 2.0, 0.0, 20.0, x0, w))
            .collect();
        assert_eq!(ticks.len(), expected.len());
        for (actual, expected) in ticks.into_iter().zip(expected) {
            assert!((actual - expected).abs() < 1e-9);
        }
    }

    #[test]
    fn line_area_major_unit_controls_tick_spacing() {
        for plot in ["lineChart", "areaChart"] {
            let xml = BAR_CHART
                .replace("<c:barChart>", &format!("<c:{plot}>"))
                .replace("</c:barChart>", &format!("</c:{plot}>"))
                .replace(r#"<c:barDir val="col"/>"#, "")
                .replace("<c:v>25</c:v>", "<c:v>20</c:v>")
                .replace(
                    r#"<c:valAx><c:axId val="2"/></c:valAx>"#,
                    r#"<c:valAx><c:axId val="2"/><c:majorUnit val="2"/></c:valAx>"#,
                );
            let blocks = parse_chart(&xml);
            let (_, y0, _, h) = plot_rect();
            let mut ticks: Vec<f64> = shapes(&blocks)
                .into_iter()
                .filter(|shape| shape.stroke == Some(GRID_RGB))
                .filter_map(|shape| match shape.segments.first() {
                    Some(PathSeg::Move(_, y)) => Some(*y),
                    _ => None,
                })
                .collect();
            ticks.sort_by(f64::total_cmp);
            let expected: Vec<f64> = (0..=10)
                .map(|index| map_value_y(index as f64 * 2.0, 0.0, 20.0, y0, h))
                .collect();
            assert_eq!(
                ticks.len(),
                expected.len(),
                "two-point major ticks for {plot}"
            );
            for (actual, expected) in ticks.into_iter().zip(expected) {
                assert!((actual - expected).abs() < 1e-9);
            }
        }
    }

    #[test]
    fn bar_major_unit_invalid_values_match_omitted_option() {
        let reference = parse_chart(BAR_CHART);
        for value in ["NaN", "inf", "0", "-2"] {
            let axis =
                format!(r#"<c:valAx><c:axId val="2"/><c:majorUnit val="{value}"/></c:valAx>"#);
            let xml = BAR_CHART.replace(r#"<c:valAx><c:axId val="2"/></c:valAx>"#, &axis);
            assert_eq!(reference, parse_chart(&xml), "invalid major unit {value}");
        }
    }

    #[test]
    fn bar_major_unit_tiny_value_is_bounded_to_one_thousand_intervals() {
        let xml = BAR_CHART.replace(
            r#"<c:valAx><c:axId val="2"/></c:valAx>"#,
            r#"<c:valAx><c:axId val="2"/><c:scaling><c:min val="0"/><c:max val="20"/></c:scaling><c:majorUnit val="1e-300"/></c:valAx>"#,
        );
        let blocks = parse_chart(&xml);
        let tick_count = shapes(&blocks)
            .into_iter()
            .filter(|shape| shape.stroke == Some(GRID_RGB))
            .count();
        assert!(
            (900..=1002).contains(&tick_count),
            "bounded ticks: {tick_count}"
        );
    }

    #[test]
    fn bar_major_unit_step_advances_at_large_magnitudes() {
        let xml = BAR_CHART.replace(
            r#"<c:valAx><c:axId val="2"/></c:valAx>"#,
            r#"<c:valAx><c:axId val="2"/><c:scaling><c:min val="1e15"/><c:max val="1000000000000001"/></c:scaling><c:majorUnit val="0.001"/></c:valAx>"#,
        );
        let chart = parse_chart_xml(&xml);
        let (lo, hi) = value_range(&chart);
        let step = explicit_value_axis_major_unit(&chart, (lo, hi)).expect("explicit major unit");
        assert!(lo + step > lo, "step must advance from {lo}: {step}");
    }

    #[test]
    fn bar_fractional_major_unit_draws_the_exact_maximum_tick() {
        for direction in ["col", "bar"] {
            let xml = BAR_CHART
                .replace(
                    r#"<c:barDir val="col"/>"#,
                    &format!(r#"<c:barDir val="{direction}"/>"#),
                )
                .replace(
                    r#"<c:valAx><c:axId val="2"/></c:valAx>"#,
                    r#"<c:valAx><c:axId val="2"/><c:scaling><c:min val="0"/><c:max val="3"/></c:scaling><c:majorUnit val="0.2"/></c:valAx>"#,
                );
            let blocks = parse_chart(&xml);
            let (x0, y0, w, h) = plot_rect();
            let expected = if direction == "col" {
                map_value_y(3.0, 0.0, 3.0, y0, h)
            } else {
                map_value_x(3.0, 0.0, 3.0, x0, w)
            };
            let found = shapes(&blocks)
                .into_iter()
                .filter(|shape| shape.stroke == Some(GRID_RGB))
                .filter_map(|shape| shape.segments.first())
                .any(|segment| match (direction, segment) {
                    ("col", PathSeg::Move(_, y)) => (*y - expected).abs() < 1e-9,
                    ("bar", PathSeg::Move(x, _)) => (*x - expected).abs() < 1e-9,
                    _ => false,
                });
            assert!(found, "missing max tick for {direction}: {expected}");
        }
    }

    #[test]
    fn bar_huge_major_unit_cannot_admit_far_out_of_range_grid_lines() {
        let xml = BAR_CHART.replace(
            r#"<c:valAx><c:axId val="2"/></c:valAx>"#,
            r#"<c:valAx><c:axId val="2"/><c:scaling><c:min val="-1000000"/><c:max val="-999999"/></c:scaling><c:majorUnit val="1000000000000000"/></c:valAx>"#,
        );
        let blocks = parse_chart(&xml);
        let (x0, y0, w, h) = plot_rect();
        for shape in shapes(&blocks)
            .into_iter()
            .filter(|shape| shape.stroke == Some(GRID_RGB))
        {
            for segment in &shape.segments {
                let (x, y) = match segment {
                    PathSeg::Move(x, y) | PathSeg::Line(x, y) => (*x, *y),
                    PathSeg::Close => continue,
                    other => panic!("unexpected grid segment: {other:?}"),
                };
                assert!(x >= x0 - 1e-9 && x <= x0 + w + 1e-9);
                assert!(y >= y0 - 1e-9 && y <= y0 + h + 1e-9);
            }
        }
    }

    #[test]
    fn bar_auto_axis_retains_half_step_tick_margin() {
        let blocks = parse_chart(&BAR_CHART.replace("<c:v>25</c:v>", "<c:v>45</c:v>"));
        let (_, _, _, h) = plot_rect();
        let top = MARGIN_BOTTOM + h;
        let has_margin_tick = shapes(&blocks)
            .into_iter()
            .filter(|shape| shape.stroke == Some(GRID_RGB))
            .any(|shape| {
                shape.segments.iter().any(|segment| {
                    matches!(segment, PathSeg::Move(_, y) | PathSeg::Line(_, y)
                        if *y > top + f64::EPSILON)
                })
            });
        assert!(
            has_margin_tick,
            "automatic half-step tick above 45 must remain"
        );
    }

    #[test]
    fn bar_explicit_axis_keeps_grid_lines_inside_plot() {
        for direction in ["col", "bar"] {
            let xml = BAR_CHART
                .replace(
                    r#"<c:barDir val="col"/>"#,
                    &format!(r#"<c:barDir val="{direction}"/>"#),
                )
                .replace(
                    r#"<c:valAx><c:axId val="2"/></c:valAx>"#,
                    r#"<c:valAx><c:axId val="2"/><c:scaling><c:min val="11"/><c:max val="20"/></c:scaling></c:valAx>"#,
                );
            let blocks = parse_chart(&xml);
            let (x0, y0, w, h) = plot_rect();
            let grids: Vec<_> = shapes(&blocks)
                .into_iter()
                .filter(|shape| shape.stroke == Some(GRID_RGB))
                .collect();
            assert!(!grids.is_empty(), "grid lines for {direction}");
            for shape in grids {
                for segment in &shape.segments {
                    let (x, y) = match segment {
                        PathSeg::Move(x, y) | PathSeg::Line(x, y) => (*x, *y),
                        PathSeg::Close => continue,
                        other => panic!("unexpected grid segment: {other:?}"),
                    };
                    assert!(x >= x0 - 1e-9 && x <= x0 + w + 1e-9);
                    assert!(y >= y0 - 1e-9 && y <= y0 + h + 1e-9);
                }
            }
        }
    }

    #[test]
    fn bar_value_axis_bounds_do_not_change_column_line_combinations() {
        let plot = format!(
            "<c:barChart>{}</c:barChart><c:lineChart>{}</c:lineChart>\
             <c:valAx><c:scaling><c:max val=\"10\"/></c:scaling></c:valAx>",
            one_series(),
            one_series()
        );
        let chart = parse_chart_xml(&chart_xml_with_plot(&plot));
        assert_eq!(value_range(&chart), (0.0, 95.0));
    }

    #[test]
    fn bar_explicit_axis_clips_out_of_range_rectangles() {
        for direction in ["col", "bar"] {
            let xml = BAR_CHART
                .replace(
                    r#"<c:barDir val="col"/>"#,
                    &format!(r#"<c:barDir val="{direction}"/>"#),
                )
                .replace(
                    r#"<c:valAx><c:axId val="2"/></c:valAx>"#,
                    r#"<c:valAx><c:axId val="2"/><c:scaling><c:max val="10"/></c:scaling></c:valAx>"#,
                );
            let blocks = parse_chart(&xml);
            let (x0, y0, w, h) = plot_rect();
            let bars: Vec<_> = shapes(&blocks)
                .into_iter()
                .filter(|shape| {
                    shape.fill == Some(series_color(0))
                        && matches!(shape.segments.first(), Some(PathSeg::Move(x, y))
                            if *x >= x0 - 1e-9 && *y >= y0 - 1e-9)
                })
                .collect();
            assert_eq!(bars.len(), 3, "three native bars for {direction}");
            for shape in bars {
                for segment in &shape.segments {
                    let (x, y) = match segment {
                        PathSeg::Move(x, y) | PathSeg::Line(x, y) => (*x, *y),
                        PathSeg::Close => continue,
                        other => panic!("unexpected bar segment: {other:?}"),
                    };
                    assert!(
                        x >= x0 - 1e-9 && x <= x0 + w + 1e-9,
                        "clipped {direction} X: {x} not in {}..{}",
                        x0,
                        x0 + w
                    );
                    assert!(
                        y >= y0 - 1e-9 && y <= y0 + h + 1e-9,
                        "clipped {direction} Y: {y} not in {}..{}",
                        y0,
                        y0 + h
                    );
                }
            }
        }
    }

    #[test]
    fn bar_chart_renders_three_bars_and_a_data_table() {
        let blocks = parse_chart(BAR_CHART);
        assert!(!blocks.is_empty(), "bar chart should lower to blocks");

        // Title survives.
        assert!(
            blocks.iter().any(|b| matches!(&b.kind, BlockKind::Paragraph(p)
                if p.runs.iter().any(|r| matches!(r, Inline::Run(ir) if ir.text == "Quarterly Sales")))),
            "chart title text should appear",
        );

        // At least the 3 category bars are present as filled rectangles (axis grid
        // lines are unfilled strokes, so they don't count here).
        assert!(
            filled_rects(&blocks) >= 3,
            "expected ≥3 filled bar rects, got {}",
            filled_rects(&blocks),
        );

        // Data table: header + 3 category rows, values 10/25/17 in the value column.
        let table = first_table(&blocks).expect("a data table block");
        assert_eq!(table.rows.len(), 4, "header + 3 category rows");
        assert!(table.rows[0].is_header);
        let vals: Vec<String> = table.rows[1..]
            .iter()
            .map(|r| cell_str(&r.cells[1]))
            .collect();
        assert_eq!(vals, vec!["10", "25", "17"]);
        // Category labels in column 0.
        let cats: Vec<String> = table.rows[1..]
            .iter()
            .map(|r| cell_str(&r.cells[0]))
            .collect();
        assert_eq!(cats, vec!["Q1", "Q2", "Q3"]);
    }

    const PIE_CHART: &str = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea>
    <c:pieChart>
      <c:ser>
        <c:cat><c:strRef><c:strCache>
          <c:pt idx="0"><c:v>Apples</c:v></c:pt>
          <c:pt idx="1"><c:v>Pears</c:v></c:pt>
          <c:pt idx="2"><c:v>Plums</c:v></c:pt>
        </c:strCache></c:strRef></c:cat>
        <c:val><c:numRef><c:numCache>
          <c:pt idx="0"><c:v>3</c:v></c:pt>
          <c:pt idx="1"><c:v>5</c:v></c:pt>
          <c:pt idx="2"><c:v>2</c:v></c:pt>
        </c:numCache></c:numRef></c:val>
      </c:ser>
    </c:pieChart>
  </c:plotArea></c:chart>
</c:chartSpace>"#;

    #[test]
    fn pie_chart_renders_three_arc_wedges() {
        let blocks = parse_chart(PIE_CHART);
        // Three slices → three wedge shapes that include a cubic Bézier arc.
        let wedge_count = shapes(&blocks)
            .iter()
            .filter(|s| {
                s.fill.is_some()
                    && s.segments
                        .iter()
                        .any(|seg| matches!(seg, PathSeg::Cubic(..)))
            })
            .count();
        assert_eq!(wedge_count, 3, "expected 3 arc wedges, got {wedge_count}");

        // The data table still carries the three values.
        let table = first_table(&blocks).expect("pie data table");
        assert_eq!(table.rows.len(), 4);
    }

    const LINE_CHART: &str = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea>
    <c:lineChart>
      <c:ser>
        <c:tx><c:strRef><c:strCache><c:pt idx="0"><c:v>Temp</c:v></c:pt></c:strCache></c:strRef></c:tx>
        <c:cat><c:strRef><c:strCache>
          <c:pt idx="0"><c:v>Mon</c:v></c:pt>
          <c:pt idx="1"><c:v>Tue</c:v></c:pt>
          <c:pt idx="2"><c:v>Wed</c:v></c:pt>
          <c:pt idx="3"><c:v>Thu</c:v></c:pt>
        </c:strCache></c:strRef></c:cat>
        <c:val><c:numRef><c:numCache>
          <c:pt idx="0"><c:v>12</c:v></c:pt>
          <c:pt idx="1"><c:v>15</c:v></c:pt>
          <c:pt idx="2"><c:v>9</c:v></c:pt>
          <c:pt idx="3"><c:v>20</c:v></c:pt>
        </c:numCache></c:numRef></c:val>
      </c:ser>
    </c:lineChart>
  </c:plotArea></c:chart>
</c:chartSpace>"#;

    #[test]
    fn line_chart_renders_a_polyline() {
        let blocks = parse_chart(LINE_CHART);
        // A polyline series: a stroked, unfilled shape with one Move + ≥3 Lines and
        // NO Close (distinguishes it from the axis/grid single-segment lines and
        // from filled rects).
        let polylines = shapes(&blocks)
            .iter()
            .filter(|s| {
                s.fill.is_none()
                    && s.stroke.is_some()
                    && matches!(s.segments.first(), Some(PathSeg::Move(..)))
                    && s.segments
                        .iter()
                        .filter(|seg| matches!(seg, PathSeg::Line(..)))
                        .count()
                        >= 3
                    && !s.segments.iter().any(|seg| matches!(seg, PathSeg::Close))
            })
            .count();
        assert!(
            polylines >= 1,
            "expected ≥1 polyline shape, got {polylines}",
        );

        let table = first_table(&blocks).expect("line data table");
        assert_eq!(table.rows.len(), 5, "header + 4 categories");
    }

    const SMARTART_DATA: &str = r#"<dgm:dataModel xmlns:dgm="http://schemas.openxmlformats.org/drawingml/2006/diagram"
                xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <dgm:ptLst>
    <dgm:pt modelId="1" type="node"><dgm:t><a:p><a:r><a:t>Root</a:t></a:r></a:p></dgm:t></dgm:pt>
    <dgm:pt modelId="2" type="node"><dgm:t><a:p><a:r><a:t>Child A</a:t></a:r></a:p></dgm:t></dgm:pt>
    <dgm:pt modelId="3" type="node"><dgm:t><a:p><a:r><a:t>Child B</a:t></a:r></a:p></dgm:t></dgm:pt>
    <dgm:pt modelId="4" type="node"><dgm:t><a:p><a:r><a:t>Grandchild</a:t></a:r></a:p></dgm:t></dgm:pt>
  </dgm:ptLst>
  <dgm:cxnLst>
    <dgm:cxn modelId="10" type="parOf" srcId="1" destId="2"/>
    <dgm:cxn modelId="11" type="parOf" srcId="1" destId="3"/>
    <dgm:cxn modelId="12" type="parOf" srcId="2" destId="4"/>
  </dgm:cxnLst>
</dgm:dataModel>"#;

    #[test]
    fn smartart_two_level_hierarchy_becomes_nested_list() {
        let blocks = parse_smartart(SMARTART_DATA, None);
        let list = blocks
            .iter()
            .find_map(|b| match &b.kind {
                BlockKind::List(l) => Some(l),
                _ => None,
            })
            .expect("a List block");

        // Flatten (text, level) in document order.
        let flat: Vec<(String, u8)> = list
            .items
            .iter()
            .map(|it| {
                let mut t = String::new();
                for b in &it.blocks {
                    if let BlockKind::Paragraph(p) = &b.kind {
                        for run in &p.runs {
                            if let Inline::Run(r) = run {
                                t.push_str(&r.text);
                            }
                        }
                    }
                }
                (t, it.level)
            })
            .collect();

        assert_eq!(
            flat,
            vec![
                ("Root".to_string(), 0),
                ("Child A".to_string(), 1),
                ("Grandchild".to_string(), 2),
                ("Child B".to_string(), 1),
            ],
            "depth-first hierarchy with correct nesting levels",
        );
    }

    #[test]
    fn smartart_drawing_part_lowers_shapes_and_text() {
        let drawing = r#"<dsp:drawing xmlns:dsp="http://schemas.microsoft.com/office/drawing/2008/diagram"
                          xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <dsp:spTree>
    <dsp:sp>
      <dsp:spPr>
        <a:xfrm><a:off x="0" y="0"/><a:ext cx="914400" cy="457200"/></a:xfrm>
        <a:solidFill><a:srgbClr val="4472C4"/></a:solidFill>
      </dsp:spPr>
      <dsp:txBody><a:p><a:r><a:t>Step 1</a:t></a:r></a:p></dsp:txBody>
    </dsp:sp>
  </dsp:spTree>
</dsp:drawing>"#;
        let blocks = parse_smartart(SMARTART_DATA, Some(drawing));
        // The list is still there.
        assert!(blocks.iter().any(|b| matches!(&b.kind, BlockKind::List(_))));
        // Plus a shape (the box) and a text paragraph from the drawing.
        assert!(
            shapes(&blocks).iter().any(|s| s.fill
                == Some([
                    0x44 as f64 / 255.0,
                    0x72 as f64 / 255.0,
                    0xC4 as f64 / 255.0
                ])),
            "drawing shape with its fill colour",
        );
        assert!(
            blocks
                .iter()
                .any(|b| matches!(&b.kind, BlockKind::Paragraph(p)
                if p.runs.iter().any(|r| matches!(r, Inline::Run(ir) if ir.text == "Step 1")))),
            "drawing shape text",
        );
    }

    #[test]
    fn malformed_inputs_never_panic_and_return_empty() {
        assert!(parse_chart("").is_empty());
        assert!(parse_chart("<c:chartSpace><not closed").is_empty());
        assert!(parse_chart("<c:chartSpace></c:chartSpace>").is_empty());
        // A chart with a type but no series → nothing.
        assert!(parse_chart(
            r#"<c:chartSpace xmlns:c="x"><c:chart><c:plotArea><c:barChart/></c:plotArea></c:chart></c:chartSpace>"#
        )
        .is_empty());
        assert!(parse_smartart("", None).is_empty());
        assert!(parse_smartart("<dgm:dataModel>", None).is_empty());
    }

    #[test]
    fn stacked_columns_share_a_category_slot() {
        let xml = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea>
    <c:barChart>
      <c:barDir val="col"/><c:grouping val="stacked"/>
      <c:ser>
        <c:tx><c:strRef><c:strCache><c:pt idx="0"><c:v>A</c:v></c:pt></c:strCache></c:strRef></c:tx>
        <c:cat><c:strRef><c:strCache><c:pt idx="0"><c:v>X</c:v></c:pt><c:pt idx="1"><c:v>Y</c:v></c:pt></c:strCache></c:strRef></c:cat>
        <c:val><c:numRef><c:numCache><c:pt idx="0"><c:v>3</c:v></c:pt><c:pt idx="1"><c:v>4</c:v></c:pt></c:numCache></c:numRef></c:val>
      </c:ser>
      <c:ser>
        <c:tx><c:strRef><c:strCache><c:pt idx="0"><c:v>B</c:v></c:pt></c:strCache></c:strRef></c:tx>
        <c:cat><c:strRef><c:strCache><c:pt idx="0"><c:v>X</c:v></c:pt><c:pt idx="1"><c:v>Y</c:v></c:pt></c:strCache></c:strRef></c:cat>
        <c:val><c:numRef><c:numCache><c:pt idx="0"><c:v>2</c:v></c:pt><c:pt idx="1"><c:v>1</c:v></c:pt></c:numCache></c:numRef></c:val>
      </c:ser>
    </c:barChart>
  </c:plotArea></c:chart>
</c:chartSpace>"#;
        let blocks = parse_chart(xml);
        // Two series × two categories = 4 stacked segment rects.
        assert!(
            filled_rects(&blocks) >= 4,
            "expected ≥4 stacked segment rects, got {}",
            filled_rects(&blocks),
        );
        // Table: header + 2 category rows, 3 columns (cat + 2 series).
        let table = first_table(&blocks).unwrap();
        assert_eq!(table.rows.len(), 3);
        assert_eq!(table.rows[0].cells.len(), 3);
    }

    /// All paragraph/label texts in document order.
    fn label_texts(blocks: &[Block]) -> Vec<String> {
        blocks
            .iter()
            .filter_map(|b| match &b.kind {
                BlockKind::Paragraph(p) => {
                    let mut s = String::new();
                    for run in &p.runs {
                        if let Inline::Run(r) = run {
                            s.push_str(&r.text);
                        }
                    }
                    Some(s)
                }
                _ => None,
            })
            .collect()
    }

    fn label_frame(blocks: &[Block], text: &str) -> Rect {
        blocks
            .iter()
            .find_map(|b| match (&b.kind, b.frame) {
                (BlockKind::Paragraph(p), Some(frame)) => {
                    let mut s = String::new();
                    for run in &p.runs {
                        if let Inline::Run(r) = run {
                            s.push_str(&r.text);
                        }
                    }
                    (s == text).then_some(frame)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected a label {text:?}"))
    }

    /// Count fill-less stroked shapes carrying **≥2** `Move` segments: a glyph
    /// text path (one `Move` per stroke) — distinct from axis/grid lines and data
    /// polylines, which all start with exactly one `Move`.
    fn text_path_shapes(blocks: &[Block]) -> usize {
        shapes(blocks)
            .iter()
            .filter(|s| {
                s.fill.is_none()
                    && s.stroke.is_some()
                    && s.segments
                        .iter()
                        .filter(|seg| matches!(seg, PathSeg::Move(..)))
                        .count()
                        >= 2
            })
            .count()
    }

    // #109 — the value-axis title is drawn as a rotated text path (a stroked,
    // fill-less shape with one Move per glyph stroke), not a horizontal label.
    #[test]
    fn value_axis_title_renders_as_a_rotated_text_path() {
        let xml = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"
              xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <c:chart><c:plotArea>
    <c:barChart><c:barDir val="col"/><c:grouping val="clustered"/>
      <c:ser>
        <c:cat><c:strRef><c:strCache><c:pt idx="0"><c:v>A</c:v></c:pt><c:pt idx="1"><c:v>B</c:v></c:pt></c:strCache></c:strRef></c:cat>
        <c:val><c:numRef><c:numCache><c:pt idx="0"><c:v>4</c:v></c:pt><c:pt idx="1"><c:v>9</c:v></c:pt></c:numCache></c:numRef></c:val>
      </c:ser>
    </c:barChart>
    <c:catAx><c:axId val="1"/></c:catAx>
    <c:valAx><c:axId val="2"/><c:title><c:tx><c:rich><a:p><a:r><a:t>UNITS</a:t></a:r></a:p></c:rich></c:tx></c:title></c:valAx>
  </c:plotArea></c:chart>
</c:chartSpace>"#;
        let blocks = parse_chart(xml);
        assert!(
            text_path_shapes(&blocks) >= 1,
            "value-axis title should be a rotated text path, found {} glyph-path shapes",
            text_path_shapes(&blocks),
        );
        // And it is NOT emitted as a plain horizontal "UNITS" paragraph.
        assert!(
            !label_texts(&blocks).iter().any(|t| t == "UNITS"),
            "value-axis title must be a path, not a horizontal label",
        );
    }

    // Audit fix — the stroke font covers accented French/German/Spanish letters
    // (folded to their base glyph) and common punctuation, so a localized axis
    // title renders every character instead of leaving holes.
    #[test]
    fn stroke_font_covers_accented_letters_and_common_punctuation() {
        // Every non-space character of a typical French title maps to strokes.
        for c in "Ventes (€) — Année".chars().filter(|c| !c.is_whitespace()) {
            assert!(
                !glyph(c).is_empty(),
                "glyph for {c:?} must not be a hole in the title"
            );
        }
        // Diacritics fold onto their base letter: same strokes as the plain one.
        assert_eq!(glyph('é'), glyph('E'));
        assert_eq!(glyph('ç'), glyph('C'));
        assert_eq!(glyph('ü'), glyph('U'));
        assert_eq!(glyph('à'), glyph('a'));
        // New punctuation glyphs draw; the em-dash folds to the hyphen.
        for c in [':', '&', '\'', '+', '€'] {
            assert!(!glyph(c).is_empty(), "punctuation {c:?} must draw");
        }
        assert_eq!(glyph('—'), glyph('-'));
        assert_eq!(glyph('’'), glyph('\''));
        // A genuinely uncovered character still advances as a blank cell.
        assert!(glyph('日').is_empty());
    }

    // Audit fix — a localized title becomes ONE text path whose glyph strokes
    // cover every character (one `Move` per stroke, no skipped/blank letters).
    #[test]
    fn localized_text_path_has_no_holes() {
        let text = "Ventes (€) — Année";
        let block =
            text_path_shape(text, 0.0, 0.0, 8.0, 0.0, [0.0, 0.0, 0.0]).expect("a drawable path");
        let BlockKind::Shape(shape) = &block.kind else {
            panic!("text path is a shape block");
        };
        let moves = shape
            .segments
            .iter()
            .filter(|s| matches!(s, PathSeg::Move(..)))
            .count();
        let expected: usize = text
            .chars()
            .filter(|c| !c.is_whitespace())
            .map(|c| glyph(c).len())
            .sum();
        assert_eq!(
            moves, expected,
            "every character's strokes are drawn (one Move per stroke)"
        );
        // Sanity: strictly more strokes than characters (no degenerate output).
        assert!(expected > text.chars().filter(|c| !c.is_whitespace()).count());
    }

    // #110 — the category-axis title is placed in BOTH bar and column paths: a
    // horizontal label below a column chart, a rotated text path beside a bar.
    #[test]
    fn category_axis_title_in_both_column_and_bar_paths() {
        let column = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"
              xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <c:chart><c:plotArea>
    <c:barChart><c:barDir val="col"/>
      <c:ser>
        <c:cat><c:strRef><c:strCache><c:pt idx="0"><c:v>A</c:v></c:pt><c:pt idx="1"><c:v>B</c:v></c:pt></c:strCache></c:strRef></c:cat>
        <c:val><c:numRef><c:numCache><c:pt idx="0"><c:v>4</c:v></c:pt><c:pt idx="1"><c:v>9</c:v></c:pt></c:numCache></c:numRef></c:val>
      </c:ser>
    </c:barChart>
    <c:catAx><c:axId val="1"/><c:title><c:tx><c:rich><a:p><a:r><a:t>Quarter</a:t></a:r></a:p></c:rich></c:tx></c:title></c:catAx>
    <c:valAx><c:axId val="2"/></c:valAx>
  </c:plotArea></c:chart>
</c:chartSpace>"#;
        let blocks = parse_chart(column);
        assert!(
            label_texts(&blocks).iter().any(|t| t == "Quarter"),
            "column chart should render the category-axis title below the plot",
        );

        // The same title on a horizontal bar chart → a rotated text path (the
        // category axis runs vertically there), so no horizontal "Quarter" label
        // but a glyph-path shape is present.
        let bar = column.replace(r#"<c:barDir val="col"/>"#, r#"<c:barDir val="bar"/>"#);
        let bblocks = parse_chart(&bar);
        assert!(
            text_path_shapes(&bblocks) >= 1,
            "horizontal bar chart should render the category-axis title as a rotated path",
        );
    }

    // #111 — the radar grid rings follow `nice_step` (more than the old hardcoded
    // two) and at least one ring carries a numeric value label.
    #[test]
    fn radar_rings_use_nice_step_and_are_labelled() {
        let xml = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea>
    <c:radarChart>
      <c:ser>
        <c:cat><c:strRef><c:strCache>
          <c:pt idx="0"><c:v>N</c:v></c:pt><c:pt idx="1"><c:v>E</c:v></c:pt>
          <c:pt idx="2"><c:v>S</c:v></c:pt><c:pt idx="3"><c:v>W</c:v></c:pt>
        </c:strCache></c:strRef></c:cat>
        <c:val><c:numRef><c:numCache>
          <c:pt idx="0"><c:v>10</c:v></c:pt><c:pt idx="1"><c:v>40</c:v></c:pt>
          <c:pt idx="2"><c:v>25</c:v></c:pt><c:pt idx="3"><c:v>50</c:v></c:pt>
        </c:numCache></c:numRef></c:val>
      </c:ser>
    </c:radarChart>
  </c:plotArea></c:chart>
</c:chartSpace>"#;
        let blocks = parse_chart(xml);
        // Closed, fill-less, GRID-coloured polygons are the rings. With hi=50 and
        // nice_step(50, 4) = 20, rings at 20/40/60 → 3 rings (> the old 2).
        let rings = shapes(&blocks)
            .iter()
            .filter(|s| {
                s.fill.is_none()
                    && s.stroke == Some(GRID_RGB)
                    && s.segments.iter().any(|seg| matches!(seg, PathSeg::Close))
                    && s.segments
                        .iter()
                        .filter(|seg| matches!(seg, PathSeg::Line(..)))
                        .count()
                        >= 3
            })
            .count();
        assert!(rings >= 3, "expected ≥3 nice-stepped rings, got {rings}");
        // At least one ring value label (a multiple of the step, e.g. "20").
        assert!(
            label_texts(&blocks).iter().any(|t| t == "20"),
            "a ring level should be labelled along the top spoke",
        );
    }

    // #112 — a scatter with categories but no xVal labels the X axis with the
    // evenly-spaced category text, not bare integer indices.
    #[test]
    fn scatter_without_x_values_labels_categories() {
        let xml = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea>
    <c:scatterChart>
      <c:ser>
        <c:cat><c:strRef><c:strCache>
          <c:pt idx="0"><c:v>Alpha</c:v></c:pt>
          <c:pt idx="1"><c:v>Beta</c:v></c:pt>
          <c:pt idx="2"><c:v>Gamma</c:v></c:pt>
        </c:strCache></c:strRef></c:cat>
        <c:yVal><c:numRef><c:numCache>
          <c:pt idx="0"><c:v>7</c:v></c:pt>
          <c:pt idx="1"><c:v>3</c:v></c:pt>
          <c:pt idx="2"><c:v>9</c:v></c:pt>
        </c:numCache></c:numRef></c:yVal>
      </c:ser>
    </c:scatterChart>
  </c:plotArea></c:chart>
</c:chartSpace>"#;
        let blocks = parse_chart(xml);
        let texts = label_texts(&blocks);
        for want in ["Alpha", "Beta", "Gamma"] {
            assert!(
                texts.iter().any(|t| t == want),
                "scatter without xVal should show category label {want:?}",
            );
        }
    }

    #[test]
    fn scatter_data_labels_combine_categories_and_values() {
        let xml = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea>
    <c:scatterChart>
      <c:ser>
        <c:dLbls><c:showVal val="1"/><c:showCatName val="1"/><c:separator> → </c:separator></c:dLbls>
        <c:cat><c:strRef><c:strCache>
          <c:pt idx="0"><c:v>Alpha</c:v></c:pt><c:pt idx="1"><c:v>Beta</c:v></c:pt>
        </c:strCache></c:strRef></c:cat>
        <c:xVal><c:numRef><c:numCache>
          <c:pt idx="0"><c:v>1</c:v></c:pt><c:pt idx="1"><c:v>2</c:v></c:pt>
        </c:numCache></c:numRef></c:xVal>
        <c:yVal><c:numRef><c:numCache>
          <c:pt idx="0"><c:v>10</c:v></c:pt><c:pt idx="1"><c:v>20</c:v></c:pt>
        </c:numCache></c:numRef></c:yVal>
      </c:ser>
    </c:scatterChart>
  </c:plotArea></c:chart>
</c:chartSpace>"#;
        let blocks = parse_chart(xml);
        let texts: Vec<String> = data_labels(&blocks).into_iter().map(|(t, _)| t).collect();
        assert_eq!(texts, vec!["Alpha → 10", "Beta → 20"]);
    }

    #[test]
    fn scatter_data_label_positions_follow_dlbl_pos() {
        let frame = |position: Option<&str>| {
            let position = position
                .map(|value| format!(r#"<c:dLblPos val="{value}"/>"#))
                .unwrap_or_default();
            let xml = format!(
                r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea><c:scatterChart><c:ser>
    <c:dLbls><c:showVal val="1"/>{position}</c:dLbls>
    <c:xVal><c:numRef><c:numCache><c:pt idx="0"><c:v>1</c:v></c:pt></c:numCache></c:numRef></c:xVal>
    <c:yVal><c:numRef><c:numCache><c:pt idx="0"><c:v>10</c:v></c:pt></c:numCache></c:numRef></c:yVal>
  </c:ser></c:scatterChart></c:plotArea></c:chart>
</c:chartSpace>"#
            );
            data_label_frame(&parse_chart(&xml), "10")
        };
        let omitted = frame(None);
        let top = frame(Some("t"));
        let bottom = frame(Some("b"));
        let left = frame(Some("l"));
        let right = frame(Some("r"));
        let center = frame(Some("ctr"));
        assert_eq!(top, omitted);
        assert!(bottom.y > top.y + DATA_LABEL_SIZE);
        assert!(left.x < top.x);
        assert!(right.x > top.x);
        assert_eq!(center.x, top.x);
        assert!(center.y > top.y && center.y < bottom.y);
    }

    #[test]
    fn scatter_data_labels_show_legend_keys_next_to_the_final_frame() {
        let render = |key: Option<&str>| {
            let key = key
                .map(|value| format!(r#"<c:showLegendKey val="{value}"/>"#))
                .unwrap_or_default();
            let xml = format!(
                r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea><c:scatterChart><c:ser>
    <c:dLbls><c:showVal val="1"/>{key}</c:dLbls>
    <c:xVal><c:numRef><c:numCache><c:pt idx="0"><c:v>1</c:v></c:pt></c:numCache></c:numRef></c:xVal>
    <c:yVal><c:numRef><c:numCache><c:pt idx="0"><c:v>10</c:v></c:pt></c:numCache></c:numRef></c:yVal>
  </c:ser></c:scatterChart></c:plotArea></c:chart>
</c:chartSpace>"#
            );
            parse_chart(&xml)
        };
        let keys = |blocks: &[Block]| {
            shapes(blocks)
                .into_iter()
                .filter(|shape| {
                    if shape.fill != Some(PALETTE[0]) || shape.segments.len() != 5 {
                        return false;
                    }
                    match (&shape.segments[0], &shape.segments[1], &shape.segments[2]) {
                        (PathSeg::Move(x, y), PathSeg::Line(x2, _), PathSeg::Line(_, y2)) => {
                            (x2 - x - 5.0).abs() < 1e-6 && (y2 - y - 5.0).abs() < 1e-6
                        }
                        _ => false,
                    }
                })
                .count()
        };
        let blocks = render(Some("1"));
        assert_eq!(
            keys(&blocks),
            2,
            "point marker plus one series-coloured key"
        );
        assert_eq!(keys(&render(None)), 1, "point marker only");
        assert_eq!(keys(&render(Some("0"))), 1, "point marker only");
        let frame = data_label_frame(&blocks, "10");
        let expected = (frame.x - 7.0, CHART_H - frame.y - frame.h / 2.0 - 2.5);
        assert!(shapes(&blocks).iter().any(|shape| {
            matches!(shape.segments.first(), Some(PathSeg::Move(x, y)) if
                (x - expected.0).abs() < 1e-6 && (y - expected.1).abs() < 1e-6)
        }));
    }

    // #113 — a doughnut (a hole + a title) draws a centred label in the hole, so
    // the title text appears twice (top title + centre), while a solid pie with
    // the same title draws it only once.
    #[test]
    fn doughnut_draws_a_centre_label_from_the_title() {
        let doughnut = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"
              xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <c:chart>
    <c:title><c:tx><c:rich><a:p><a:r><a:t>Share</a:t></a:r></a:p></c:rich></c:tx></c:title>
    <c:plotArea>
      <c:doughnutChart>
        <c:ser>
          <c:cat><c:strRef><c:strCache><c:pt idx="0"><c:v>X</c:v></c:pt><c:pt idx="1"><c:v>Y</c:v></c:pt></c:strCache></c:strRef></c:cat>
          <c:val><c:numRef><c:numCache><c:pt idx="0"><c:v>6</c:v></c:pt><c:pt idx="1"><c:v>4</c:v></c:pt></c:numCache></c:numRef></c:val>
        </c:ser>
        <c:holeSize val="55"/>
      </c:doughnutChart>
    </c:plotArea>
  </c:chart>
</c:chartSpace>"#;
        let dblocks = parse_chart(doughnut);
        let dcount = label_texts(&dblocks)
            .iter()
            .filter(|t| *t == "Share")
            .count();
        assert!(
            dcount >= 2,
            "doughnut should add a centre label (title at top + centre), got {dcount}",
        );

        // A solid pie (no hole) draws the title only at the top.
        let pie = doughnut
            .replace(r#"<c:doughnutChart>"#, r#"<c:pieChart>"#)
            .replace(r#"</c:doughnutChart>"#, r#"</c:pieChart>"#)
            .replace(r#"<c:holeSize val="55"/>"#, "");
        let pblocks = parse_chart(&pie);
        let pcount = label_texts(&pblocks)
            .iter()
            .filter(|t| *t == "Share")
            .count();
        assert_eq!(pcount, 1, "a solid pie draws no centre label");
    }

    // #114 — a legend with many series wraps onto multiple rows: the swatches are
    // placed at more than one distinct Y (the strip grew taller).
    #[test]
    fn legend_wraps_many_series_onto_multiple_rows() {
        let mut xml = String::from(
            r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"
              xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <c:chart><c:plotArea><c:barChart><c:barDir val="col"/>"#,
        );
        // Twelve named series, each with a single category value.
        for i in 0..12 {
            xml.push_str(&format!(
                r#"<c:ser>
  <c:tx><c:strRef><c:strCache><c:pt idx="0"><c:v>SeriesNumber{i}</c:v></c:pt></c:strCache></c:strRef></c:tx>
  <c:cat><c:strRef><c:strCache><c:pt idx="0"><c:v>K</c:v></c:pt></c:strCache></c:strRef></c:cat>
  <c:val><c:numRef><c:numCache><c:pt idx="0"><c:v>{}</c:v></c:pt></c:numCache></c:numRef></c:val>
</c:ser>"#,
                i + 1
            ));
        }
        xml.push_str(
            r#"</c:barChart><c:catAx><c:axId val="1"/></c:catAx><c:valAx><c:axId val="2"/></c:valAx></c:plotArea><c:legend/></c:chart></c:chartSpace>"#,
        );
        let blocks = parse_chart(&xml);
        // Legend swatches are the 8×8 filled rects sitting in the bottom strip
        // (Y-up centre < LEGEND_H, i.e. their top in Y-down terms is large).
        // Collect distinct frame tops of the small legend labels instead: legend
        // labels are paragraphs named "SeriesNumberN"; rows differ in frame.y.
        let mut rows: Vec<i64> = blocks
            .iter()
            .filter_map(|b| match (&b.kind, b.frame) {
                (BlockKind::Paragraph(p), Some(f))
                    if p.runs.iter().any(|r| {
                        matches!(r, Inline::Run(ir)
                        if ir.text.starts_with("SeriesNumber"))
                    }) =>
                {
                    Some((f.y * 10.0).round() as i64)
                }
                _ => None,
            })
            .collect();
        rows.sort_unstable();
        rows.dedup();
        assert!(
            rows.len() >= 2,
            "legend with 12 series should wrap onto ≥2 rows, got {} distinct row(s)",
            rows.len(),
        );
    }

    // ── C5 — data labels (`c:dLbls`) ─────────────────────────────────────────

    /// The data-value labels only — the [`DATA_LABEL_SIZE`]-pt paragraphs —
    /// as `(text, frame)` in document order. Axis ticks / category / legend
    /// text is 8 pt, so the size is the discriminator.
    fn data_labels(blocks: &[Block]) -> Vec<(String, Rect)> {
        blocks
            .iter()
            .filter_map(|b| match (&b.kind, b.frame) {
                (BlockKind::Paragraph(p), Some(f)) => {
                    let is_data = p.runs.iter().any(|r| {
                        matches!(r, Inline::Run(ir)
                            if (ir.style.size_pt - DATA_LABEL_SIZE).abs() < 1e-9)
                    });
                    is_data.then(|| {
                        let mut s = String::new();
                        for run in &p.runs {
                            if let Inline::Run(r) = run {
                                s.push_str(&r.text);
                            }
                        }
                        (s, f)
                    })
                }
                _ => None,
            })
            .collect()
    }

    /// The frame of the data label whose text is exactly `text` (panics with a
    /// message when absent).
    fn data_label_frame(blocks: &[Block], text: &str) -> Rect {
        data_labels(blocks)
            .into_iter()
            .find(|(t, _)| t == text)
            .unwrap_or_else(|| panic!("expected a data label {text:?}"))
            .1
    }

    const BAR_CHART_SHOWVAL: &str = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea>
    <c:barChart>
      <c:barDir val="col"/>
      <c:ser>
        <c:dLbls><c:showVal val="1"/></c:dLbls>
        <c:cat><c:strRef><c:strCache>
          <c:pt idx="0"><c:v>Q1</c:v></c:pt>
          <c:pt idx="1"><c:v>Q2</c:v></c:pt>
          <c:pt idx="2"><c:v>Q3</c:v></c:pt>
        </c:strCache></c:strRef></c:cat>
        <c:val><c:numRef><c:numCache>
          <c:pt idx="0"><c:v>10</c:v></c:pt>
          <c:pt idx="1"><c:v>25</c:v></c:pt>
          <c:pt idx="2"><c:v>17</c:v></c:pt>
        </c:numCache></c:numRef></c:val>
      </c:ser>
    </c:barChart>
  </c:plotArea></c:chart>
</c:chartSpace>"#;

    // C5 — `c:showVal` puts one real-text label per column, sitting above the
    // column's top (taller column ⇒ higher label), left-to-right in category
    // order.
    #[test]
    fn bar_show_val_places_a_label_above_each_column() {
        let blocks = parse_chart(BAR_CHART_SHOWVAL);
        let labels = data_labels(&blocks);
        let texts: Vec<&str> = labels.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(texts, vec!["10", "25", "17"], "one label per bar, in order");

        let f10 = data_label_frame(&blocks, "10");
        let f25 = data_label_frame(&blocks, "25");
        let f17 = data_label_frame(&blocks, "17");
        // The tallest column's label is the highest on the page (smallest y).
        assert!(f25.y < f10.y, "label of 25 above label of 10");
        assert!(f25.y < f17.y, "label of 25 above label of 17");
        // Labels follow the category slots left to right.
        assert!(f10.x < f25.x && f25.x < f17.x, "labels in slot order");
        // All labels float above the category baseline (they cap the bars).
        for (t, f) in &labels {
            assert!(
                f.y + f.h < CHART_H - MARGIN_BOTTOM + 1.0,
                "label {t:?} must sit above the plot baseline",
            );
        }
    }

    #[test]
    fn unstacked_bar_data_label_positions_follow_dlbl_pos() {
        let frame = |horizontal: bool, position: Option<&str>| {
            let position = position
                .map(|value| format!(r#"<c:dLblPos val="{value}"/>"#))
                .unwrap_or_default();
            let xml = BAR_CHART_SHOWVAL.replace(
                "<c:dLbls><c:showVal val=\"1\"/></c:dLbls>",
                &format!(r#"<c:dLbls><c:showVal val="1"/>{position}</c:dLbls>"#),
            );
            let xml = if horizontal {
                xml.replace(r#"<c:barDir val="col"/>"#, r#"<c:barDir val="bar"/>"#)
            } else {
                xml
            };
            data_label_frame(&parse_chart(&xml), "25")
        };
        let column_out = frame(false, None);
        assert_eq!(frame(false, Some("outEnd")), column_out);
        let column_in_end = frame(false, Some("inEnd"));
        let column_in_base = frame(false, Some("inBase"));
        let column_center = frame(false, Some("ctr"));
        assert!(column_in_end.y > column_out.y);
        assert!(column_in_base.y > column_in_end.y);
        assert!(column_center.y > column_in_end.y && column_center.y < column_in_base.y);

        let bar_out = frame(true, None);
        assert_eq!(frame(true, Some("outEnd")), bar_out);
        let bar_in_end = frame(true, Some("inEnd"));
        let bar_in_base = frame(true, Some("inBase"));
        let bar_center = frame(true, Some("ctr"));
        assert!(bar_in_end.x < bar_out.x);
        assert!(bar_in_base.x < bar_in_end.x);
        assert!(bar_center.x > bar_in_base.x && bar_center.x < bar_in_end.x);
    }

    #[test]
    fn stacked_bar_data_label_positions_follow_dlbl_pos() {
        let frame = |horizontal: bool, position: Option<&str>| {
            let position = position
                .map(|value| format!(r#"<c:dLblPos val="{value}"/>"#))
                .unwrap_or_default();
            let xml = BAR_CHART_SHOWVAL
                .replace("<c:barChart>", "<c:barChart><c:grouping val=\"stacked\"/>")
                .replace(
                    "<c:dLbls><c:showVal val=\"1\"/></c:dLbls>",
                    &format!(r#"<c:dLbls><c:showVal val="1"/>{position}</c:dLbls>"#),
                );
            let xml = if horizontal {
                xml.replace(r#"<c:barDir val="col"/>"#, r#"<c:barDir val="bar"/>"#)
            } else {
                xml
            };
            data_label_frame(&parse_chart(&xml), "25")
        };
        let column_center = frame(false, None);
        assert_eq!(frame(false, Some("ctr")), column_center);
        assert_eq!(frame(false, Some("outEnd")), column_center);
        assert!(frame(false, Some("inEnd")).y < column_center.y);
        assert!(frame(false, Some("inBase")).y > column_center.y);

        let bar_center = frame(true, None);
        assert_eq!(frame(true, Some("ctr")), bar_center);
        assert_eq!(frame(true, Some("outEnd")), bar_center);
        assert!(frame(true, Some("inEnd")).x > bar_center.x);
        assert!(frame(true, Some("inBase")).x < bar_center.x);
    }

    // C5 — `c:showPercent` on a pie labels each slice with its integer share
    // of the series total, placed at the middle of the wedge's arc.
    #[test]
    fn pie_show_percent_labels_each_slice_inside_the_pie() {
        let xml = PIE_CHART.replace(
            "<c:ser>",
            "<c:ser><c:dLbls><c:showPercent val=\"1\"/></c:dLbls>",
        );
        let blocks = parse_chart(&xml);
        let labels = data_labels(&blocks);
        let mut texts: Vec<&str> = labels.iter().map(|(t, _)| t.as_str()).collect();
        texts.sort_unstable();
        assert_eq!(texts, vec!["20%", "30%", "50%"], "3 + 5 + 2 = shares of 10");

        // Each label's centre lies at the arc middle: inside the pie circle.
        let (x0, y0, w, h) = plot_rect();
        let (cx, cy) = (x0 + w / 2.0, y0 + h / 2.0);
        let radius = w.min(h) / 2.0 * 0.9;
        for (t, f) in &labels {
            let lx = f.x + f.w / 2.0;
            let ly_up = CHART_H - (f.y + f.h / 2.0);
            let dist = ((lx - cx).powi(2) + (ly_up - cy).powi(2)).sqrt();
            assert!(
                dist < radius,
                "label {t:?} should sit inside the pie (dist {dist:.1} ≥ r {radius:.1})",
            );
        }
    }

    #[test]
    fn pie_data_label_positions_follow_dlbl_pos() {
        let frame = |doughnut: bool, position: Option<&str>| {
            let position = position
                .map(|value| format!(r#"<c:dLblPos val="{value}"/>"#))
                .unwrap_or_default();
            let xml = PIE_CHART.replace(
                "<c:ser>",
                &format!(r#"<c:ser><c:dLbls><c:showVal val="1"/>{position}</c:dLbls>"#),
            );
            let xml = if doughnut {
                xml.replace("<c:pieChart>", "<c:doughnutChart>")
                    .replace("</c:pieChart>", "</c:doughnutChart>")
            } else {
                xml
            };
            data_label_frame(&parse_chart(&xml), "5")
        };
        let (x0, y0, w, h) = plot_rect();
        let (cx, cy) = (x0 + w / 2.0, y0 + h / 2.0);
        let radius = w.min(h) / 2.0 * 0.9;
        let distance = |frame: Rect| {
            let lx = frame.x + frame.w / 2.0;
            let ly_up = CHART_H - (frame.y + frame.h / 2.0);
            ((lx - cx).powi(2) + (ly_up - cy).powi(2)).sqrt()
        };

        let default = frame(false, None);
        assert_eq!(frame(false, Some("ctr")), default);
        assert_eq!(frame(false, Some("inBase")), default);
        assert!(distance(frame(false, Some("inEnd"))) > distance(default));
        assert_eq!(frame(false, Some("bestFit")), frame(false, Some("inEnd")));
        assert!(distance(frame(false, Some("inEnd"))) < radius);
        assert!(distance(frame(false, Some("outEnd"))) > radius);

        let doughnut = frame(true, None);
        for position in ["ctr", "bestFit", "inEnd", "inBase", "outEnd"] {
            assert_eq!(frame(true, Some(position)), doughnut);
        }
    }

    #[test]
    fn pie_leader_lines_connect_only_outside_labels() {
        fn straight_lines(blocks: &[Block]) -> Vec<(f64, f64, f64, f64)> {
            shapes(blocks)
                .into_iter()
                .filter_map(|shape| {
                    if shape.fill.is_some() || shape.segments.len() != 2 {
                        return None;
                    }
                    match (&shape.segments[0], &shape.segments[1]) {
                        (PathSeg::Move(x1, y1), PathSeg::Line(x2, y2)) => {
                            Some((*x1, *y1, *x2, *y2))
                        }
                        _ => None,
                    }
                })
                .collect()
        }
        let render = |doughnut: bool, position: Option<&str>, leader: Option<&str>| {
            let position = position
                .map(|value| format!(r#"<c:dLblPos val="{value}"/>"#))
                .unwrap_or_default();
            let leader = leader
                .map(|value| format!(r#"<c:showLeaderLines val="{value}"/>"#))
                .unwrap_or_default();
            let xml = PIE_CHART.replace(
                "<c:ser>",
                &format!(r#"<c:ser><c:dLbls><c:showVal val="1"/>{position}{leader}</c:dLbls>"#),
            );
            let xml = if doughnut {
                xml.replace("<c:pieChart>", "<c:doughnutChart>")
                    .replace("</c:pieChart>", "</c:doughnutChart>")
            } else {
                xml
            };
            parse_chart(&xml)
        };

        let blocks = render(false, Some("outEnd"), Some("1"));
        let leaders = straight_lines(&blocks);
        assert_eq!(leaders.len(), 3, "one leader per outside label");
        let (x0, y0, w, h) = plot_rect();
        let (cx, cy) = (x0 + w / 2.0, y0 + h / 2.0);
        let radius = w.min(h) / 2.0 * 0.9;
        for (sx, sy, ex, ey) in leaders {
            let start = ((sx - cx).powi(2) + (sy - cy).powi(2)).sqrt();
            let end = ((ex - cx).powi(2) + (ey - cy).powi(2)).sqrt();
            assert!((start - radius).abs() < 1e-6, "leader starts on the rim");
            assert!(end > radius, "leader ends at the outside label");
        }
        assert!(straight_lines(&render(false, Some("outEnd"), None)).is_empty());
        assert!(straight_lines(&render(false, Some("outEnd"), Some("0"))).is_empty());
        assert!(straight_lines(&render(false, Some("inEnd"), Some("1"))).is_empty());
        assert!(straight_lines(&render(true, Some("outEnd"), Some("1"))).is_empty());
    }

    // C5 — a per-point `c:dLbl` with `c:delete` suppresses exactly that
    // point's label; its neighbours keep theirs.
    #[test]
    fn point_dlbl_delete_suppresses_that_label_only() {
        let xml = BAR_CHART_SHOWVAL.replace(
            "<c:dLbls><c:showVal val=\"1\"/></c:dLbls>",
            "<c:dLbls><c:dLbl><c:idx val=\"1\"/><c:delete val=\"1\"/></c:dLbl><c:showVal val=\"1\"/></c:dLbls>",
        );
        let blocks = parse_chart(&xml);
        let texts: Vec<String> = data_labels(&blocks).into_iter().map(|(t, _)| t).collect();
        assert_eq!(
            texts,
            vec!["10", "17"],
            "the idx=1 point (value 25) is deleted, the others stay",
        );
    }

    // C5 — the simple-numeric `formatCode` subset formats values; anything
    // fancier falls back to the compact default instead of printing garbage.
    #[test]
    fn fmt_with_code_handles_simple_codes_and_falls_back() {
        assert_eq!(fmt_with_code(0.25, Some("0.0%")), "25.0%");
        assert_eq!(fmt_with_code(0.5, Some("0%")), "50%");
        assert_eq!(fmt_with_code(1234567.0, Some("#,##0")), "1,234,567");
        assert_eq!(fmt_with_code(1234.5, Some("#,##0.00")), "1,234.50");
        assert_eq!(fmt_with_code(3.456, Some("0.00")), "3.46");
        assert_eq!(fmt_with_code(12.0, Some("General")), "12");
        // Dates / currencies / conditions → compact fallback.
        assert_eq!(fmt_with_code(12.5, Some("mm/dd/yy")), "12.5");
        assert_eq!(fmt_with_code(7.0, None), "7");
    }

    // C5 — a `c:numFmt` inside `c:dLbls` formats the rendered value labels
    // (here a percent code on fractional values).
    #[test]
    fn numfmt_percent_code_formats_rendered_labels() {
        let xml = BAR_CHART_SHOWVAL
            .replace(
                "<c:dLbls><c:showVal val=\"1\"/></c:dLbls>",
                "<c:dLbls><c:numFmt formatCode=\"0.0%\" sourceLinked=\"0\"/><c:showVal val=\"1\"/></c:dLbls>",
            )
            .replace("<c:v>10</c:v>", "<c:v>0.25</c:v>")
            .replace("<c:v>25</c:v>", "<c:v>0.5</c:v>")
            .replace("<c:v>17</c:v>", "<c:v>0.1</c:v>");
        let blocks = parse_chart(&xml);
        let texts: Vec<String> = data_labels(&blocks).into_iter().map(|(t, _)| t).collect();
        assert_eq!(texts, vec!["25.0%", "50.0%", "10.0%"]);
    }

    // C5 — non-regression: without any `c:dLbls`, no data labels appear (the
    // Office default), so the existing chart fixtures render exactly as before.
    #[test]
    fn charts_without_dlbls_render_no_data_labels() {
        assert!(data_labels(&parse_chart(BAR_CHART)).is_empty());
        assert!(data_labels(&parse_chart(PIE_CHART)).is_empty());
        assert!(data_labels(&parse_chart(LINE_CHART)).is_empty());
    }

    // C5 — `c:showCatName` + `c:showVal` join Office-style with ", ".
    #[test]
    fn cat_name_and_value_join_with_a_comma() {
        let xml = BAR_CHART_SHOWVAL.replace(
            "<c:dLbls><c:showVal val=\"1\"/></c:dLbls>",
            "<c:dLbls><c:showVal val=\"1\"/><c:showCatName val=\"1\"/></c:dLbls>",
        );
        let blocks = parse_chart(&xml);
        let texts: Vec<String> = data_labels(&blocks).into_iter().map(|(t, _)| t).collect();
        assert_eq!(texts, vec!["Q1, 10", "Q2, 25", "Q3, 17"]);
    }

    #[test]
    fn data_label_parts_honour_a_custom_group_separator() {
        let xml = BAR_CHART_SHOWVAL.replace(
            "<c:dLbls><c:showVal val=\"1\"/></c:dLbls>",
            "<c:dLbls><c:showVal val=\"1\"/><c:showCatName val=\"1\"/><c:separator>; </c:separator></c:dLbls>",
        );
        let blocks = parse_chart(&xml);
        let texts: Vec<String> = data_labels(&blocks).into_iter().map(|(t, _)| t).collect();
        assert_eq!(texts, vec!["Q1; 10", "Q2; 25", "Q3; 17"]);
    }

    #[test]
    fn point_data_label_separator_overrides_the_group_for_that_point_only() {
        let xml = BAR_CHART_SHOWVAL.replace(
            "<c:dLbls><c:showVal val=\"1\"/></c:dLbls>",
            "<c:dLbls><c:dLbl><c:idx val=\"1\"/><c:separator> → </c:separator></c:dLbl><c:showVal val=\"1\"/><c:showCatName val=\"1\"/><c:separator>; </c:separator></c:dLbls>",
        );
        let blocks = parse_chart(&xml);
        let texts: Vec<String> = data_labels(&blocks).into_iter().map(|(t, _)| t).collect();
        assert_eq!(texts, vec!["Q1; 10", "Q2 → 25", "Q3; 17"]);
    }

    #[test]
    fn chart_group_data_labels_use_their_custom_separator() {
        let xml = BAR_CHART_SHOWVAL.replace("<c:dLbls><c:showVal val=\"1\"/></c:dLbls>", "");
        let xml = xml.replace(
            "</c:ser>",
            "</c:ser><c:dLbls><c:showVal val=\"1\"/><c:showCatName val=\"1\"/><c:separator> | </c:separator></c:dLbls>",
        );
        let blocks = parse_chart(&xml);
        let texts: Vec<String> = data_labels(&blocks).into_iter().map(|(t, _)| t).collect();
        assert_eq!(texts, vec!["Q1 | 10", "Q2 | 25", "Q3 | 17"]);
    }

    // C5 — line-chart labels sit just above their points (higher value ⇒
    // higher label).
    #[test]
    fn line_labels_sit_above_their_points() {
        let xml = LINE_CHART.replace(
            "<c:ser>",
            "<c:ser><c:dLbls><c:showVal val=\"1\"/></c:dLbls>",
        );
        let blocks = parse_chart(&xml);
        let labels = data_labels(&blocks);
        assert_eq!(labels.len(), 4, "one label per point");
        let f20 = data_label_frame(&blocks, "20");
        let f9 = data_label_frame(&blocks, "9");
        assert!(f20.y < f9.y, "the higher point's label is higher up");
    }

    #[test]
    fn line_data_label_positions_follow_dlbl_pos() {
        let frame = |position: Option<&str>| {
            let position = position
                .map(|value| format!(r#"<c:dLblPos val="{value}"/>"#))
                .unwrap_or_default();
            let xml = LINE_CHART.replace(
                "<c:ser>",
                &format!(r#"<c:ser><c:dLbls><c:showVal val="1"/>{position}</c:dLbls>"#),
            );
            data_label_frame(&parse_chart(&xml), "20")
        };
        let omitted = frame(None);
        let top = frame(Some("t"));
        let bottom = frame(Some("b"));
        let left = frame(Some("l"));
        let right = frame(Some("r"));
        let center = frame(Some("ctr"));
        assert_eq!(top, omitted, "explicit top preserves the existing default");
        assert!(
            bottom.y > top.y + DATA_LABEL_SIZE,
            "bottom is below the point"
        );
        assert!(left.x < top.x, "left is before the point");
        assert!(right.x > top.x, "right is after the point");
        assert_eq!(center.x, top.x);
        assert!(
            center.y > top.y && center.y < bottom.y,
            "centre is vertically centred"
        );
    }

    #[test]
    fn line_data_labels_show_legend_keys_next_to_the_final_frame() {
        fn legend_keys(blocks: &[Block]) -> Vec<(f64, f64)> {
            shapes(blocks)
                .into_iter()
                .filter_map(|shape| {
                    if shape.fill != Some(PALETTE[0]) || shape.segments.len() != 5 {
                        return None;
                    }
                    let (PathSeg::Move(x, y), PathSeg::Line(x2, _), PathSeg::Line(_, y2)) =
                        (&shape.segments[0], &shape.segments[1], &shape.segments[2])
                    else {
                        return None;
                    };
                    ((x2 - x - 5.0).abs() < 1e-6 && (y2 - y - 5.0).abs() < 1e-6).then_some((*x, *y))
                })
                .collect()
        }
        let render = |text: bool, key: Option<&str>| {
            let flags = if text {
                r#"<c:showVal val="1"/><c:showCatName val="1"/><c:separator> → </c:separator>"#
            } else {
                ""
            };
            let key = key
                .map(|value| format!(r#"<c:showLegendKey val="{value}"/>"#))
                .unwrap_or_default();
            let xml = LINE_CHART.replace(
                "<c:ser>",
                &format!(r#"<c:ser><c:dLbls>{flags}{key}</c:dLbls>"#),
            );
            parse_chart(&xml)
        };

        let blocks = render(true, Some("1"));
        let keys = legend_keys(&blocks);
        assert_eq!(keys.len(), 4, "one series-coloured key per data label");
        let frame = data_label_frame(&blocks, "Thu → 20");
        let expected = (frame.x - 7.0, CHART_H - frame.y - frame.h / 2.0 - 2.5);
        assert!(keys
            .iter()
            .any(|key| { (key.0 - expected.0).abs() < 1e-6 && (key.1 - expected.1).abs() < 1e-6 }));
        assert!(legend_keys(&render(true, None)).is_empty());
        assert!(legend_keys(&render(true, Some("0"))).is_empty());
        assert!(legend_keys(&render(false, Some("1"))).is_empty());
    }

    #[test]
    fn area_data_label_positions_only_honour_center() {
        let frame = |area: bool, position: Option<&str>| {
            let position = position
                .map(|value| format!(r#"<c:dLblPos val="{value}"/>"#))
                .unwrap_or_default();
            let xml = LINE_CHART.replace(
                "<c:ser>",
                &format!(r#"<c:ser><c:dLbls><c:showVal val="1"/><c:showCatName val="1"/><c:separator> → </c:separator>{position}</c:dLbls>"#),
            );
            let xml = if area {
                xml.replace("<c:lineChart>", "<c:areaChart>")
                    .replace("</c:lineChart>", "</c:areaChart>")
            } else {
                xml
            };
            data_label_frame(&parse_chart(&xml), "Thu → 20")
        };
        let default = frame(true, None);
        for position in ["t", "b", "l", "r", "inEnd", "inBase", "outEnd", "bestFit"] {
            assert_eq!(frame(true, Some(position)), default);
        }
        let center = frame(true, Some("ctr"));
        assert!(
            center.y > default.y,
            "centre remains supported on area charts"
        );
        assert!(frame(false, Some("l")).x < frame(false, None).x);
        assert!(frame(false, Some("r")).x > frame(false, None).x);
    }

    #[test]
    fn point_line_data_label_position_overrides_the_group() {
        let positioned = |point: &str| {
            let xml = LINE_CHART.replace(
                "<c:ser>",
                &format!(
                    r#"<c:ser><c:dLbls>{point}<c:showVal val="1"/><c:dLblPos val="t"/></c:dLbls>"#
                ),
            );
            parse_chart(&xml)
        };
        let group = positioned("");
        let point = positioned(r#"<c:dLbl><c:idx val="3"/><c:dLblPos val="b"/></c:dLbl>"#);
        assert!(data_label_frame(&point, "20").y > data_label_frame(&group, "20").y);
        assert_eq!(data_label_frame(&point, "9"), data_label_frame(&group, "9"));
    }

    // C5 — horizontal bars put the label past the bar's end: a longer bar's
    // label sits further right (clamped inside the canvas for the longest).
    #[test]
    fn horizontal_bar_labels_follow_the_bar_ends() {
        let xml = BAR_CHART_SHOWVAL.replace(r#"<c:barDir val="col"/>"#, r#"<c:barDir val="bar"/>"#);
        let blocks = parse_chart(&xml);
        let f10 = data_label_frame(&blocks, "10");
        let f25 = data_label_frame(&blocks, "25");
        assert!(
            f25.x > f10.x,
            "the longer bar's label sits further right ({} ≤ {})",
            f25.x,
            f10.x,
        );
        for (t, f) in data_labels(&blocks) {
            assert!(
                f.x >= 0.0 && f.x + f.w <= CHART_W + 1.0,
                "label {t:?} stays inside the canvas",
            );
        }
    }

    // C5 — a chart-group-level `c:dLbls` (sibling of the `c:ser`s, as
    // LibreOffice writes it) applies to series without their own group.
    #[test]
    fn chart_group_dlbls_apply_to_series_without_their_own() {
        let xml = BAR_CHART_SHOWVAL.replace("<c:dLbls><c:showVal val=\"1\"/></c:dLbls>", "");
        let xml = xml.replace(
            "</c:ser>",
            "</c:ser><c:dLbls><c:showVal val=\"1\"/></c:dLbls>",
        );
        let blocks = parse_chart(&xml);
        let texts: Vec<String> = data_labels(&blocks).into_iter().map(|(t, _)| t).collect();
        assert_eq!(
            texts,
            vec!["10", "25", "17"],
            "group defaults reach the series"
        );
    }

    // C5 — two labels landing on the same spot nudge apart vertically (the
    // best-effort de-collision), so both stay legible.
    #[test]
    fn coincident_labels_nudge_apart_vertically() {
        let xml = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea>
    <c:lineChart>
      <c:ser>
        <c:dLbls><c:showVal val="1"/></c:dLbls>
        <c:cat><c:strRef><c:strCache><c:pt idx="0"><c:v>A</c:v></c:pt></c:strCache></c:strRef></c:cat>
        <c:val><c:numRef><c:numCache><c:pt idx="0"><c:v>10</c:v></c:pt></c:numCache></c:numRef></c:val>
      </c:ser>
      <c:ser>
        <c:dLbls><c:showVal val="1"/></c:dLbls>
        <c:cat><c:strRef><c:strCache><c:pt idx="0"><c:v>A</c:v></c:pt></c:strCache></c:strRef></c:cat>
        <c:val><c:numRef><c:numCache><c:pt idx="0"><c:v>10</c:v></c:pt></c:numCache></c:numRef></c:val>
      </c:ser>
    </c:lineChart>
  </c:plotArea></c:chart>
</c:chartSpace>"#;
        let blocks = parse_chart(xml);
        let labels = data_labels(&blocks);
        assert_eq!(labels.len(), 2, "both series keep their label");
        assert_eq!(labels[0].0, "10");
        assert_eq!(labels[1].0, "10");
        assert!(
            (labels[0].1.y - labels[1].1.y).abs() > 1.0,
            "coincident labels must not stack on the same y",
        );
    }
}
