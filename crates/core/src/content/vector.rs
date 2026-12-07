//! Vector-path extraction (ISO 32000-1 §8.5): walk a page content stream and
//! return each painted path as geometry (segments in user space) plus the
//! graphics state in effect (fill/stroke colour, line width, alpha, dash). The
//! read-side counterpart of the SVG→PDF writer in [`super::svg_path`] — it
//! drives a host editor's shape layer without a rasteriser.

use std::collections::BTreeMap;

use super::interpret::{Bounds, BoundsBuilder, Matrix};
use super::Operation;
use crate::object::Object;

/// The ExtGState parameters that change how a path paints: the constant alphas
/// (`/ca`, `/CA`), the blend mode (`/BM`), and the soft-mask state (`/SMask`).
/// Each `Option` is `None` when the dictionary omits the key — the `gs`
/// operator then leaves the current value unchanged (ISO 32000-1 §8.4.5).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExtGStateInfo {
    /// `/ca` — non-stroking constant alpha.
    pub fill_alpha: Option<f64>,
    /// `/CA` — stroking constant alpha.
    pub stroke_alpha: Option<f64>,
    /// `/BM` — blend mode name.
    pub blend_mode: Option<String>,
    /// `/SMask` — `Some(true)` for a soft-mask dictionary, `Some(false)` for
    /// the explicit `/None` (which *clears* a previously set mask).
    pub soft_mask: Option<bool>,
}

/// A page's ExtGState resources by name.
pub type ExtGStateParams = BTreeMap<String, ExtGStateInfo>;

/// A single path segment in page user space (origin bottom-left, Y up). PDF's
/// path model has only cubic Béziers, so the `v`/`y` shorthands are expanded to
/// `Cubic` and rectangles (`re`) to `Move`+`Line`×3+`Close`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PathSeg {
    Move(f64, f64),
    Line(f64, f64),
    /// Cubic Bézier: `(cp1x, cp1y, cp2x, cp2y, endx, endy)`.
    Cubic(f64, f64, f64, f64, f64, f64),
    Close,
}

/// One painted vector path: its geometry plus the resolved graphics state.
#[derive(Debug, Clone)]
pub struct VectorPath {
    /// The path's addressable index. When produced via
    /// [`Document::page_vector_paths`](crate::Document::page_vector_paths) this is
    /// the **unified [`ContentElement`](super::ContentElement) index** — the same
    /// value accepted by `remove_element` / `transform_element` /
    /// `set_path_style`, so a host can extract a path and edit *that exact* path.
    /// When obtained directly from [`vector_paths_from_ops`] (no element
    /// correlation) it is the painted-path ordinal; use
    /// [`vector_paths_from_ops_with_pos`] to recover the unified index.
    pub index: usize,
    /// Bounding box over every segment point (user space), if non-empty.
    pub bounds: Option<Bounds>,
    /// The path geometry, in page user space.
    pub segments: Vec<PathSeg>,
    /// Fill colour (RGB `0..=1`) when the paint op fills; `None` for stroke-only.
    pub fill: Option<[f64; 3]>,
    /// The full gradient when the fill is an axial or supported radial shading
    /// pattern; `fill` then holds its flat representative stand-in. `None` for
    /// flat fills. Function-based and mesh shadings and tiling patterns carry a
    /// marker for faithful rasterisation during model reconstruction.
    pub fill_gradient: Option<PathGradient>,
    /// Stroke colour (RGB `0..=1`) when the paint op strokes; `None` for fill-only.
    pub stroke: Option<[f64; 3]>,
    /// The stroke uses a shading or tiling pattern and needs raster fallback.
    pub stroke_pattern: bool,
    /// Line width (`w`) in user-space units.
    pub stroke_width: f64,
    /// Non-stroking alpha (`/ca`), `0..=1`.
    pub fill_alpha: f64,
    /// Stroking alpha (`/CA`), `0..=1`.
    pub stroke_alpha: f64,
    /// Dash pattern (`d` array), empty for a solid line.
    pub dash: Vec<f64>,
    /// Phase into the dash pattern (`d`'s second operand), zero by default.
    pub dash_phase: f64,
    /// Blend mode (`/BM`) active when this path was painted (`"Normal"`,
    /// `"Multiply"`, `"Screen"`, …). `None` when the graphics state does not
    /// override the default. Lets the host match compositing behaviour.
    pub blend_mode: Option<String>,
    /// Whether the ExtGState active at paint time attached a soft mask
    /// (`/SMask` dictionary). The extracted fill/stroke carry no trace of the
    /// mask — a consumer that cannot re-apply it should treat the path as
    /// needing raster fallback rather than painting it raw.
    pub soft_masked: bool,
    /// Fill rule selected by the painting operator: `"evenodd"` for `f*`/`B*`/
    /// `b*`, `"nonzero"` otherwise (ISO 32000-1 §8.5.3.3). Determines how
    /// self-intersecting paths are filled.
    pub fill_rule: String,
    /// Line cap style (`J` operator): `"butt"` (0, default), `"round"` (1),
    /// or `"square"` (2). Controls how open subpath endpoints are drawn.
    pub line_cap: String,
    /// Line join style (`j` operator): `"miter"` (0, default), `"round"` (1),
    /// or `"bevel"` (2). Controls how consecutive segments are joined.
    pub line_join: String,
    /// Miter limit (`M` operator, default 10.0). When the join style is
    /// `"miter"`, joins exceeding this ratio are converted to bevel.
    pub miter_limit: f64,
}

/// Resolves a **named** colour space — a `cs`/`CS` operand keyed in the page's
/// `/Resources /ColorSpace` (e.g. `/Cs1` → `[/Separation /Black /DeviceCMYK …]`,
/// `/CS0` → `[/ICCBased …]`, an `/Indexed`/`/DeviceN`…) — together with its
/// `scn`/`sc` components to **device RGB floats** (`0..=1`).
///
/// This is the seam that lets the shape extractor produce the *exact* same
/// colour the rasterizer paints (running the Separation/DeviceN **tint
/// transform**, honouring ICCBased `/N`, looking up `/Indexed` palettes) instead
/// of guessing from the operand count. The implementor (the document) owns the
/// object graph and the PDF function evaluator; this module stays object-graph
/// free. Returning `None` (name not a resolvable colour space) makes the caller
/// fall back to arity-based Device inference — the previous behaviour.
pub trait NamedColorResolver {
    /// Resolve the named space `name` and convert `comps` to device RGB `0..=1`.
    fn resolve(&self, name: &[u8], comps: &[f64]) -> Option<[f64; 3]>;

    /// Resolve a `/Pattern` `scn`/`SCN` operand (the pattern resource `name`,
    /// e.g. `/P0`) to a single **representative** device-RGB colour (`0..=1`):
    /// for a shading pattern (PatternType 2) the gradient's mid colour, for a
    /// tiling pattern (PatternType 1) a colour sampled from the tile content.
    ///
    /// A shape extractor can't paint a gradient/tile into a flat `fill`, so this
    /// yields a faithful flat stand-in instead of leaving the *previous* path's
    /// colour in effect (the visible bug when `/Pn scn` carries no numeric
    /// component). The default returns `None` (callers without a document, and
    /// tests) — the fill then stays unchanged, the pre-existing behaviour.
    fn resolve_pattern(&self, _name: &[u8]) -> Option<[f64; 3]> {
        None
    }

    /// Resolve a `/Pattern` `scn` operand to the **full gradient** it paints
    /// (a PatternType-2 shading pattern wrapping an axial shading), with the
    /// axis already mapped into page user space. `ctm` is the extractor's CTM
    /// at the `scn`, forwarded for implementors whose pattern semantics need
    /// it; the document-backed resolver maps shading coords by the pattern's
    /// own `/Matrix` alone, matching the engine's rasterizer. The default
    /// returns `None` (function-based and tiling patterns), and the caller
    /// falls back to the
    /// [`resolve_pattern`](Self::resolve_pattern) flat stand-in.
    fn resolve_pattern_gradient(&self, _name: &[u8], _ctm: &Matrix) -> Option<PathGradient> {
        None
    }
}

/// An axial gradient recovered from a PDF shading pattern (PatternType 2
/// wrapping a ShadingType-2 shading), transported alongside the flat
/// representative `fill` so a consumer that *can* paint a gradient doesn't
/// have to settle for the flat stand-in.
#[derive(Debug, Clone, PartialEq)]
pub struct PathRadialGradient {
    pub center: [f64; 2],
    pub focus: [f64; 2],
    pub inner_radius: f64,
    pub radius: f64,
    pub extend: [bool; 2],
}

#[derive(Debug, Clone, PartialEq)]
pub struct PathGradient {
    /// Colour stops along the axis: `(t, rgb)` with `t` in `0..=1` ascending
    /// and components `0..=1`, simplified from the shading's colour ramp.
    pub stops: Vec<(f64, [f64; 3])>,
    /// Axis start point, in page user space (pattern `/Matrix` ∘ CTM applied).
    pub x0: f64,
    /// Axis start point, in page user space (pattern `/Matrix` ∘ CTM applied).
    pub y0: f64,
    /// Axis end point, in page user space (pattern `/Matrix` ∘ CTM applied).
    pub x1: f64,
    /// Axis end point, in page user space (pattern `/Matrix` ∘ CTM applied).
    pub y1: f64,
    /// `[extend_start, extend_end]` — the shading's `/Extend`: pad the end
    /// colours beyond `t<0` / `t>1`.
    pub extend: [bool; 2],
    pub radial: Option<PathRadialGradient>,
    /// Historical field name: `true` for type-1 function shadings, type 4–7
    /// mesh shadings, and tiling patterns, all rasterised during reconstruction
    /// because the unified shape model cannot represent their repeated colours.
    pub mesh: bool,
}

impl PathGradient {
    /// A flat stand-in colour: the stops linearly interpolated at the axis
    /// midpoint (`t = 0.5`) — the same "ramp mid" convention
    /// [`NamedColorResolver::resolve_pattern`] documents.
    pub fn representative(&self) -> [f64; 3] {
        let Some(first) = self.stops.first() else {
            return [0.0, 0.0, 0.0];
        };
        let Some(last) = self.stops.last() else {
            return first.1;
        };
        if self.stops.len() == 1 || last.0 <= first.0 {
            return first.1;
        }
        // Find the stop pair bracketing t = 0.5 and interpolate.
        let t = 0.5_f64.clamp(first.0, last.0);
        for pair in self.stops.windows(2) {
            let (t0, c0) = pair[0];
            let (t1, c1) = pair[1];
            if t >= t0 && t <= t1 {
                let f = if t1 > t0 { (t - t0) / (t1 - t0) } else { 0.0 };
                return [
                    c0[0] + f * (c1[0] - c0[0]),
                    c0[1] + f * (c1[1] - c0[1]),
                    c0[2] + f * (c1[2] - c0[2]),
                ];
            }
        }
        last.1
    }
}

/// A resolver that resolves nothing — every named space falls back to operand-
/// count inference. Used by callers without a document context (and by tests).
#[derive(Debug)]
pub struct NoNamedColors;

impl NamedColorResolver for NoNamedColors {
    fn resolve(&self, _name: &[u8], _comps: &[f64]) -> Option<[f64; 3]> {
        None
    }
}

/// The current colour space selected by `cs`/`CS`. Device/CIE families are
/// resolved inline by operand arity (already exact); a `/Resources` colour-space
/// **name** is kept verbatim so `scn`/`sc` can resolve it through a
/// [`NamedColorResolver`] (Separation tint, ICCBased `/N`, Indexed palette).
#[derive(Clone)]
pub(crate) enum CsKind {
    /// A device/CIE family (`DeviceGray/RGB/CMYK`, `Cal*`, `Lab`) — convert
    /// `scn` components inline via [`resolve_scn`].
    Device(ColorSpace),
    /// A named `/ColorSpace` resource — resolve `scn` components through the
    /// [`NamedColorResolver`], falling back to arity inference on `None`.
    Named(Vec<u8>),
}

#[derive(Clone)]
struct GfxState {
    ctm: Matrix,
    fill: [f64; 3],
    stroke: [f64; 3],
    /// The gradient the current non-stroking colour is a stand-in for (set by
    /// a shading-pattern `scn`, cleared by any flat fill-colour change).
    fill_gradient: Option<PathGradient>,
    /// A shading or tiling pattern is active on the stroking colour.
    stroke_pattern: bool,
    /// Current non-stroking / stroking colour spaces (set by `cs`/`CS`), used to
    /// interpret subsequent `scn`/`SCN` components.
    fill_space: CsKind,
    stroke_space: CsKind,
    line_width: f64,
    dash: Vec<f64>,
    dash_phase: f64,
    fill_alpha: f64,
    stroke_alpha: f64,
    /// Blend mode (`/BM`) from the active `/ExtGState`. `None` when default.
    blend_mode: Option<String>,
    /// Whether the active `/ExtGState` attaches a soft mask (`/SMask` dict).
    soft_masked: bool,
    /// Line cap style (`J`): 0 = butt, 1 = round, 2 = square.
    line_cap: u8,
    /// Line join style (`j`): 0 = miter, 1 = round, 2 = bevel.
    line_join: u8,
    /// Miter limit (`M`, default 10.0).
    miter_limit: f64,
}

/// Naive subtractive CMYK → RGB: `channel = (1 − ink)(1 − black)`.
fn cmyk_to_rgb(c: f64, m: f64, y: f64, k: f64) -> [f64; 3] {
    [
        (1.0 - c) * (1.0 - k),
        (1.0 - m) * (1.0 - k),
        (1.0 - y) * (1.0 - k),
    ]
}

/// The component model of the colour space selected by `cs`/`CS` (ISO 32000-1
/// §8.6). Device and CIE-based families resolve to a known channel count;
/// everything else (named resources, `ICCBased`, `Separation`, `Indexed`,
/// `Pattern`…) is `Unknown` and resolved best-effort from the operand count at
/// `scn`/`SCN` time — which, for `ICCBased`, equals the stream's `/N`.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum ColorSpace {
    Gray,
    Rgb,
    Cmyk,
    Unknown,
}

/// Classify a `cs`/`CS` colour-space name. Self-describing device/CIE names map
/// to a [`CsKind::Device`] family (converted inline by operand arity); every
/// other name is a `/Resources /ColorSpace` resource ([`CsKind::Named`]) —
/// `ICCBased`, `Separation`, `DeviceN`, `Indexed`, `Pattern`, … — to be resolved
/// through the [`NamedColorResolver`] at `scn`/`SCN` time.
pub(crate) fn cs_kind_for(name: &[u8]) -> CsKind {
    match name {
        b"DeviceGray" | b"CalGray" | b"G" => CsKind::Device(ColorSpace::Gray),
        b"DeviceRGB" | b"CalRGB" | b"Lab" | b"RGB" => CsKind::Device(ColorSpace::Rgb),
        b"DeviceCMYK" | b"CMYK" => CsKind::Device(ColorSpace::Cmyk),
        _ => CsKind::Named(name.to_vec()),
    }
}

impl CsKind {
    /// The PDF initial non-stroking colour space, `DeviceGray` (ISO 32000-1
    /// §8.6.3): the value to seed a fill-space tracker with before any `cs`.
    pub(crate) fn initial() -> CsKind {
        CsKind::Device(ColorSpace::Gray)
    }
}

/// Resolve `scn`/`sc` components against the current colour space, preferring the
/// document-backed [`NamedColorResolver`] for a named resource (exact: runs the
/// Separation/DeviceN tint transform, honours ICCBased `/N`, Indexed palettes)
/// and falling back to operand-count inference when the space is a device family
/// or the resolver can't resolve the name.
pub(crate) fn resolve_color(
    space: &CsKind,
    nums: &[f64],
    resolver: &dyn NamedColorResolver,
) -> Option<[f64; 3]> {
    match space {
        CsKind::Device(s) => resolve_scn(*s, nums),
        CsKind::Named(name) => resolver
            .resolve(name, nums)
            .or_else(|| resolve_scn(ColorSpace::Unknown, nums)),
    }
}

/// Resolve `scn`/`SCN` numeric components to RGB in the current colour space.
/// For an `Unknown` space (named/`ICCBased`/…), infer the model from the
/// component count: 1→gray, 3→RGB, 4→CMYK — for `ICCBased` this matches the
/// stream's `/N` exactly. Returns `None` when there is nothing numeric to set
/// (e.g. a `Pattern` colour: `/P0 scn`), leaving the previous colour in effect.
/// `Separation`/`DeviceN`/`Indexed` tints are not interpreted (no tint
/// transform/base here): a single-component value falls into the gray path,
/// a documented best-effort fallback.
fn resolve_scn(space: ColorSpace, nums: &[f64]) -> Option<[f64; 3]> {
    let space = match space {
        ColorSpace::Unknown => match nums.len() {
            1 => ColorSpace::Gray,
            3 => ColorSpace::Rgb,
            4 => ColorSpace::Cmyk,
            _ => return None,
        },
        s => s,
    };
    match space {
        ColorSpace::Gray if !nums.is_empty() => Some([nums[0], nums[0], nums[0]]),
        ColorSpace::Rgb if nums.len() >= 3 => Some([nums[0], nums[1], nums[2]]),
        ColorSpace::Cmyk if nums.len() >= 4 => {
            Some(cmyk_to_rgb(nums[0], nums[1], nums[2], nums[3]))
        }
        _ => None,
    }
}

fn nums(op: &Operation) -> Vec<f64> {
    op.operands
        .iter()
        .filter_map(|o| match o {
            Object::Integer(i) => Some(*i as f64),
            Object::Real(r) => Some(*r),
            _ => None,
        })
        .collect()
}

/// The pattern resource name in a `/Pattern`-space `scn`/`SCN` (`… /P0 scn`):
/// the last operand when it is a `Name`. `None` for a purely numeric `scn`.
fn pattern_operand(op: &Operation) -> Option<&[u8]> {
    match op.operands.last() {
        Some(Object::Name(name)) => Some(name),
        _ => None,
    }
}

fn is_paint(op: &[u8]) -> bool {
    matches!(
        op,
        b"S" | b"s" | b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*"
    )
}
fn paints_fill(op: &[u8]) -> bool {
    matches!(op, b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*")
}
fn paints_stroke(op: &[u8]) -> bool {
    matches!(op, b"S" | b"s" | b"B" | b"B*" | b"b" | b"b*")
}
/// The fill rule a painting operator selects (ISO 32000-1 §8.5.3.3): the
/// starred fills use even-odd, every other operator non-zero winding.
fn fill_rule_of(op: &[u8]) -> &'static str {
    if matches!(op, b"f*" | b"B*" | b"b*") {
        "evenodd"
    } else {
        "nonzero"
    }
}

fn path_bounds(path: &[PathSeg]) -> Option<Bounds> {
    let mut bb = BoundsBuilder::new();
    for seg in path {
        match *seg {
            PathSeg::Move(x, y) | PathSeg::Line(x, y) => bb.add(x, y),
            PathSeg::Cubic(x1, y1, x2, y2, x3, y3) => {
                bb.add(x1, y1);
                bb.add(x2, y2);
                bb.add(x3, y3);
            }
            PathSeg::Close => {}
        }
    }
    bb.build()
}

/// Extract every painted vector path from a parsed content stream. `gstate` maps
/// each `/ExtGState` resource name to its `(/ca, /CA)` alphas (each optional),
/// so `gs` operators resolve to the right fill/stroke opacity. Clip-only paths
/// (`W`/`W*` … `n`) are skipped; every fill/stroke/fill-stroke paint op emits a
/// [`VectorPath`] carrying the geometry transformed into user space by the CTM.
///
/// The returned `index` is the path's 0-based ordinal **among painted paths**;
/// callers that need the *unified* [`ContentElement`](super::ContentElement)
/// index (the one accepted by `remove_element`/`transform_element`/
/// `set_path_style`) should use [`vector_paths_from_ops_with_pos`] and correlate
/// each path's paint-operator position with the `op_end` of the corresponding
/// `Path`-kind element.
pub fn vector_paths_from_ops(
    operations: &[Operation],
    gstate: &ExtGStateParams,
    resolver: &dyn NamedColorResolver,
) -> Vec<VectorPath> {
    vector_paths_from_ops_with_pos(operations, gstate, resolver)
        .into_iter()
        .map(|(path, _pos)| path)
        .collect()
}

/// Like [`vector_paths_from_ops`], but pairs each painted [`VectorPath`] with the
/// **operation index of its paint operator** (`f`/`S`/`B`/…) in `operations`.
///
/// This is the robust correlation key for mapping paths to the unified
/// [`ContentElement`](super::ContentElement) model: the element walker emits a
/// `Path` element whose `op_end` is exactly that paint operator's index, so a
/// caller can assign each path its element's unified index regardless of any
/// count divergence (e.g. clip-only `… W n` paths produce a `Path` element but
/// **no** `VectorPath`, so they are simply skipped — never mis-correlated).
pub fn vector_paths_from_ops_with_pos(
    operations: &[Operation],
    gstate: &ExtGStateParams,
    resolver: &dyn NamedColorResolver,
) -> Vec<(VectorPath, usize)> {
    let mut out = Vec::new();
    let mut st = GfxState {
        ctm: Matrix::IDENTITY,
        fill: [0.0, 0.0, 0.0],
        stroke: [0.0, 0.0, 0.0],
        fill_gradient: None,
        stroke_pattern: false,
        // Initial colour space is DeviceGray (ISO 32000-1 §8.6.3): black fill.
        fill_space: CsKind::Device(ColorSpace::Gray),
        stroke_space: CsKind::Device(ColorSpace::Gray),
        line_width: 1.0,
        dash: Vec::new(),
        dash_phase: 0.0,
        fill_alpha: 1.0,
        stroke_alpha: 1.0,
        blend_mode: None,
        soft_masked: false,
        line_cap: 0,
        line_join: 0,
        miter_limit: 10.0,
    };
    let mut stack: Vec<GfxState> = Vec::new();

    // The path under construction (user space) + its current/subpath-start point.
    let mut path: Vec<PathSeg> = Vec::new();
    let mut cur = (0.0f64, 0.0f64);
    let mut start = (0.0f64, 0.0f64);

    for (op_pos, op) in operations.iter().enumerate() {
        let operator = op.operator.as_slice();
        let n = nums(op);
        match operator {
            b"q" => stack.push(st.clone()),
            b"Q" => {
                if let Some(s) = stack.pop() {
                    st = s;
                }
            }
            b"cm" if n.len() == 6 => {
                st.ctm = Matrix::new(n[0], n[1], n[2], n[3], n[4], n[5]).then(&st.ctm);
            }
            b"gs" => {
                if let Some(Object::Name(name)) = op.operands.first() {
                    let key = String::from_utf8_lossy(name);
                    if let Some(info) = gstate.get(key.as_ref()) {
                        if let Some(a) = info.fill_alpha {
                            st.fill_alpha = a;
                        }
                        if let Some(a) = info.stroke_alpha {
                            st.stroke_alpha = a;
                        }
                        // `/BM` (blend mode) from ExtGState — propagated to the path
                        // so a host editor can render vector overlays with the same
                        // compositing as the rasterizer.
                        if let Some(mode) = &info.blend_mode {
                            st.blend_mode = Some(mode.clone());
                        }
                        // `/SMask`: a mask dictionary sets the flag, an explicit
                        // `/None` clears it; an absent key leaves it unchanged.
                        if let Some(masked) = info.soft_mask {
                            st.soft_masked = masked;
                        }
                    }
                }
            }
            // Fill colour (RGB and Gray shorthands).
            b"rg" if n.len() == 3 => {
                st.fill = [n[0], n[1], n[2]];
                st.fill_space = CsKind::Device(ColorSpace::Rgb);
                st.fill_gradient = None;
            }
            b"g" if n.len() == 1 => {
                st.fill = [n[0], n[0], n[0]];
                st.fill_space = CsKind::Device(ColorSpace::Gray);
                st.fill_gradient = None;
            }
            b"k" if n.len() == 4 => {
                st.fill = cmyk_to_rgb(n[0], n[1], n[2], n[3]);
                st.fill_space = CsKind::Device(ColorSpace::Cmyk);
                st.fill_gradient = None;
            }
            // Stroke colour.
            b"RG" if n.len() == 3 => {
                st.stroke = [n[0], n[1], n[2]];
                st.stroke_space = CsKind::Device(ColorSpace::Rgb);
                st.stroke_pattern = false;
            }
            b"G" if n.len() == 1 => {
                st.stroke = [n[0], n[0], n[0]];
                st.stroke_space = CsKind::Device(ColorSpace::Gray);
                st.stroke_pattern = false;
            }
            b"K" if n.len() == 4 => {
                st.stroke = cmyk_to_rgb(n[0], n[1], n[2], n[3]);
                st.stroke_space = CsKind::Device(ColorSpace::Cmyk);
                st.stroke_pattern = false;
            }
            // Colour-space selection (`/Name cs|CS`). The name is a device/CIE
            // family (resolved inline by arity) or a `/ColorSpace` resource
            // (resolved through `resolver` at `scn` time — Separation tint,
            // ICCBased `/N`, Indexed palette, …).
            b"cs" => {
                if let Some(Object::Name(name)) = op.operands.first() {
                    st.fill_space = cs_kind_for(name);
                }
            }
            b"CS" => {
                st.stroke_pattern = false;
                if let Some(Object::Name(name)) = op.operands.first() {
                    st.stroke_space = cs_kind_for(name);
                }
            }
            // Set colour in the current space (`scn`/`SCN`). A trailing pattern
            // name (`/P0`) is ignored by `nums`; for such a `/Pattern` paint the
            // resolver maps the pattern to a representative flat colour, so the
            // shape no longer keeps the *previous* path's colour.
            b"scn" | b"sc" => {
                let base = resolve_color(&st.fill_space, &n, resolver);
                if let Some(p) = pattern_operand(op) {
                    // A pattern name takes precedence over its optional base
                    // components. The base still supplies the representative
                    // colour for an uncoloured tile if rasterisation fails.
                    if let Some(g) = resolver.resolve_pattern_gradient(p, &st.ctm) {
                        st.fill = base.unwrap_or_else(|| g.representative());
                        st.fill_gradient = Some(g);
                    } else if let Some(rgb) = resolver.resolve_pattern(p).or(base) {
                        st.fill = rgb;
                        st.fill_gradient = None;
                    }
                } else if let Some(rgb) = base {
                    st.fill = rgb;
                    st.fill_gradient = None;
                }
            }
            b"SCN" | b"SC" => {
                let base = resolve_color(&st.stroke_space, &n, resolver);
                if let Some(p) = pattern_operand(op) {
                    st.stroke_pattern = true;
                    if let Some(rgb) = resolver.resolve_pattern(p).or(base) {
                        st.stroke = rgb;
                    }
                } else {
                    st.stroke_pattern = false;
                    if let Some(rgb) = base {
                        st.stroke = rgb;
                    }
                }
            }
            b"w" if !n.is_empty() => st.line_width = n[0],
            // Line cap style (`J`, ISO 32000-1 §8.4.3.5): 0=butt, 1=round, 2=square.
            b"J" if !n.is_empty() => st.line_cap = n[0].clamp(0.0, 2.0) as u8,
            // Line join style (`j`, ISO 32000-1 §8.4.3.5): 0=miter, 1=round, 2=bevel.
            b"j" if !n.is_empty() => st.line_join = n[0].clamp(0.0, 2.0) as u8,
            // Miter limit (`M`, ISO 32000-1 §8.4.3.5): default 10.0, must be ≥ 1.
            b"M" if !n.is_empty() => st.miter_limit = n[0].max(1.0),
            // `W`/`W*` select the CLIPPING rule, not the fill rule (ISO 32000-1
            // §8.5.4); the fill rule is chosen by the painting operator itself
            // (`f*`/`B*`/`b*` = even-odd, §8.5.3.3), resolved at the paint site.
            // The path is NOT consumed here — a following paint op may still use it.
            b"W" | b"W*" => {}
            b"d" => {
                st.dash = match op.operands.first() {
                    Some(Object::Array(items)) => items
                        .iter()
                        .filter_map(|o| match o {
                            Object::Integer(i) => Some(*i as f64),
                            Object::Real(r) => Some(*r),
                            _ => None,
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                st.dash_phase = op
                    .operands
                    .get(1)
                    .and_then(|o| match o {
                        Object::Integer(i) => Some(*i as f64),
                        Object::Real(r) => Some(*r),
                        _ => None,
                    })
                    .unwrap_or(0.0)
                    .max(0.0);
            }
            // Path construction (operands transformed into user space by the CTM).
            b"m" if n.len() >= 2 => {
                let p = st.ctm.apply(n[0], n[1]);
                path.push(PathSeg::Move(p.0, p.1));
                cur = p;
                start = p;
            }
            b"l" if n.len() >= 2 => {
                let p = st.ctm.apply(n[0], n[1]);
                path.push(PathSeg::Line(p.0, p.1));
                cur = p;
            }
            b"c" if n.len() >= 6 => {
                let c1 = st.ctm.apply(n[0], n[1]);
                let c2 = st.ctm.apply(n[2], n[3]);
                let e = st.ctm.apply(n[4], n[5]);
                path.push(PathSeg::Cubic(c1.0, c1.1, c2.0, c2.1, e.0, e.1));
                cur = e;
            }
            // `v`: first control point is the current point.
            b"v" if n.len() >= 4 => {
                let c2 = st.ctm.apply(n[0], n[1]);
                let e = st.ctm.apply(n[2], n[3]);
                path.push(PathSeg::Cubic(cur.0, cur.1, c2.0, c2.1, e.0, e.1));
                cur = e;
            }
            // `y`: second control point is the end point.
            b"y" if n.len() >= 4 => {
                let c1 = st.ctm.apply(n[0], n[1]);
                let e = st.ctm.apply(n[2], n[3]);
                path.push(PathSeg::Cubic(c1.0, c1.1, e.0, e.1, e.0, e.1));
                cur = e;
            }
            b"re" if n.len() >= 4 => {
                let (x, y, w, h) = (n[0], n[1], n[2], n[3]);
                let p0 = st.ctm.apply(x, y);
                let p1 = st.ctm.apply(x + w, y);
                let p2 = st.ctm.apply(x + w, y + h);
                let p3 = st.ctm.apply(x, y + h);
                path.push(PathSeg::Move(p0.0, p0.1));
                path.push(PathSeg::Line(p1.0, p1.1));
                path.push(PathSeg::Line(p2.0, p2.1));
                path.push(PathSeg::Line(p3.0, p3.1));
                path.push(PathSeg::Close);
                cur = p0;
                start = p0;
            }
            b"h" => {
                path.push(PathSeg::Close);
                cur = start;
            }
            // `n` ends the path (often after a `W` clip) without painting.
            b"n" => path.clear(),
            // `W`/`W*` are handled above; the path is preserved for the
            // following paint op.
            _ if is_paint(operator) => {
                if path.is_empty() {
                    continue;
                }
                // `s`/`b`/`b*` close the subpath before painting.
                if matches!(operator, b"s" | b"b" | b"b*")
                    && !matches!(path.last(), Some(PathSeg::Close))
                {
                    path.push(PathSeg::Close);
                }
                let fill = paints_fill(operator).then_some(st.fill);
                let fill_gradient = if paints_fill(operator) {
                    st.fill_gradient.clone()
                } else {
                    None
                };
                let stroke = paints_stroke(operator).then_some(st.stroke);
                let bounds = path_bounds(&path);
                let line_cap = match st.line_cap {
                    1 => "round",
                    2 => "square",
                    _ => "butt",
                }
                .to_string();
                let line_join = match st.line_join {
                    1 => "round",
                    2 => "bevel",
                    _ => "miter",
                }
                .to_string();
                out.push((
                    VectorPath {
                        index: out.len(),
                        bounds,
                        segments: std::mem::take(&mut path),
                        fill,
                        fill_gradient,
                        stroke,
                        stroke_pattern: paints_stroke(operator) && st.stroke_pattern,
                        stroke_width: st.line_width * ctm_scale(&st.ctm),
                        fill_alpha: st.fill_alpha,
                        stroke_alpha: st.stroke_alpha,
                        dash: st.dash.clone(),
                        dash_phase: st.dash_phase,
                        blend_mode: st.blend_mode.clone(),
                        soft_masked: st.soft_masked,
                        fill_rule: fill_rule_of(operator).to_string(),
                        line_cap,
                        line_join,
                        miter_limit: st.miter_limit,
                    },
                    op_pos,
                ));
            }
            _ => {}
        }
    }
    out
}

fn ctm_scale(ctm: &Matrix) -> f64 {
    let (ox, oy) = ctm.apply(0.0, 0.0);
    let (px, py) = ctm.apply(1.0, 0.0);
    let (qx, qy) = ctm.apply(0.0, 1.0);
    let sx = ((px - ox).powi(2) + (py - oy).powi(2)).sqrt();
    let sy = ((qx - ox).powi(2) + (qy - oy).powi(2)).sqrt();
    (sx + sy) / 2.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::parse_content;

    fn paths(content: &[u8]) -> Vec<VectorPath> {
        let ops = parse_content(content).unwrap();
        vector_paths_from_ops(&ops, &BTreeMap::new(), &NoNamedColors)
    }

    #[test]
    fn filled_rectangle_is_captured_with_colour_and_bounds() {
        // Red rectangle (10,20)-(110,70), filled.
        let p = paths(b"1 0 0 rg 10 20 100 50 re f");
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].fill, Some([1.0, 0.0, 0.0]));
        assert_eq!(p[0].stroke, None);
        let b = p[0].bounds.unwrap();
        assert!((b.x - 10.0).abs() < 1e-9 && (b.y - 20.0).abs() < 1e-9);
        assert!((b.width - 100.0).abs() < 1e-9 && (b.height - 50.0).abs() < 1e-9);
    }

    #[test]
    fn stroked_line_carries_width_and_stroke_colour_only() {
        let p = paths(b"0 0 1 RG 3 w 10 10 m 90 10 l S");
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].stroke, Some([0.0, 0.0, 1.0]));
        assert_eq!(p[0].fill, None);
        assert!((p[0].stroke_width - 3.0).abs() < 1e-9);
        assert_eq!(p[0].segments.len(), 2, "Move + Line");
    }

    #[test]
    fn fill_rule_follows_the_painting_operator_not_the_clip() {
        // `f*`/`B*`/`b*` fill even-odd; `f`/`B`/`b`/`S` non-zero. A preceding
        // `W*` clip must neither leak into a later `f` nor override `f*`.
        let p = paths(
            b"0 0 10 10 re f* 0 0 10 10 re B* 0 0 10 10 re b* \
              0 0 10 10 re f 0 0 10 10 re S \
              0 0 50 50 re W* n 0 0 10 10 re f \
              0 0 50 50 re W n 0 0 10 10 re f*",
        );
        let rules: Vec<&str> = p.iter().map(|v| v.fill_rule.as_str()).collect();
        assert_eq!(
            rules,
            ["evenodd", "evenodd", "evenodd", "nonzero", "nonzero", "nonzero", "evenodd"]
        );
    }

    #[test]
    fn line_cap_join_and_miter_limit_are_reported() {
        let p = paths(b"1 J 2 j 4 M 0 0 m 10 10 l S 9 J 9 j 0.5 M 0 0 m 5 5 l S");
        assert_eq!(
            (p[0].line_cap.as_str(), p[0].line_join.as_str()),
            ("round", "bevel")
        );
        assert!((p[0].miter_limit - 4.0).abs() < 1e-9);
        // Out-of-range operands clamp to the last valid style; `M` floors at 1.
        assert_eq!(
            (p[1].line_cap.as_str(), p[1].line_join.as_str()),
            ("square", "bevel")
        );
        assert!((p[1].miter_limit - 1.0).abs() < 1e-9);
    }

    #[test]
    fn clip_only_path_is_not_emitted() {
        // `W n` clips without painting → no shape.
        assert!(paths(b"0 0 50 50 re W n").is_empty());
    }

    #[test]
    fn cm_scales_stroke_width_into_user_space() {
        let scale = 1.0 / 508.0;
        let content = format!("508 w {scale} 0 0 {scale} 0 0 cm 0 0 m 508 0 l S");
        let p = paths(content.as_bytes());
        assert!((p[0].stroke_width - 1.0).abs() < 1e-9);
        let identity = paths(b"3 w 0 0 m 10 0 l S");
        assert_eq!(identity[0].stroke_width, 3.0);
    }

    #[test]
    fn cm_transforms_geometry_into_user_space() {
        // Translate by (100, 200) then draw a unit square at the origin.
        let p = paths(b"1 0 0 1 100 200 cm 0 0 10 10 re f");
        let b = p[0].bounds.unwrap();
        assert!((b.x - 100.0).abs() < 1e-9, "x translated, got {}", b.x);
        assert!((b.y - 200.0).abs() < 1e-9, "y translated, got {}", b.y);
    }

    #[test]
    fn fill_stroke_op_reports_both_colours() {
        let p = paths(b"1 0 0 rg 0 1 0 RG 0 0 20 20 re B");
        assert_eq!(p[0].fill, Some([1.0, 0.0, 0.0]));
        assert_eq!(p[0].stroke, Some([0.0, 1.0, 0.0]));
    }

    #[test]
    fn device_rgb_cs_scn_sets_fill_colour() {
        // `/DeviceRGB cs 1 0 0 scn` paints red via the colour-space machinery.
        let p = paths(b"/DeviceRGB cs 1 0 0 scn 0 0 10 10 re f");
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].fill, Some([1.0, 0.0, 0.0]));
    }

    #[test]
    fn icc_based_n4_cmyk_scn_converts_to_rgb() {
        // A named (ICCBased) space with four `scn` components is interpreted as
        // CMYK (N=4) and converted to RGB. Pure cyan → (0,1,1).
        let p = paths(b"/CS0 cs 1 0 0 0 scn 0 0 10 10 re f");
        let fill = p[0].fill.unwrap();
        assert!((fill[0] - 0.0).abs() < 1e-9, "C inks out red: {fill:?}");
        assert!((fill[1] - 1.0).abs() < 1e-9 && (fill[2] - 1.0).abs() < 1e-9);
    }

    #[test]
    fn icc_based_n3_scn_is_rgb_on_stroke() {
        // Named stroke space with three components → RGB (e.g. ICCBased N=3).
        let p = paths(b"/CS0 CS 0 0 1 SCN 1 w 0 0 m 50 0 l S");
        assert_eq!(p[0].stroke, Some([0.0, 0.0, 1.0]));
        assert_eq!(p[0].fill, None);
    }

    #[test]
    fn device_gray_cs_scn_sets_gray_fill() {
        let p = paths(b"/DeviceGray cs 0.5 scn 0 0 10 10 re f");
        assert_eq!(p[0].fill, Some([0.5, 0.5, 0.5]));
    }

    #[test]
    fn device_cmyk_cs_scn_converts_to_rgb() {
        // Pure magenta in DeviceCMYK → (1,0,1).
        let p = paths(b"/DeviceCMYK cs 0 1 0 0 scn 0 0 10 10 re f");
        let fill = p[0].fill.unwrap();
        assert!((fill[0] - 1.0).abs() < 1e-9 && (fill[1] - 0.0).abs() < 1e-9);
        assert!((fill[2] - 1.0).abs() < 1e-9, "magenta keeps blue: {fill:?}");
    }

    #[test]
    fn pattern_scn_without_components_keeps_previous_colour() {
        // `1 0 0 rg` then a component-less `/P0 scn` (pattern): with no resolver
        // for patterns (`NoNamedColors`), the fill stays red rather than being
        // cleared — the documented best-effort fallback.
        let p = paths(b"1 0 0 rg /Pattern cs /P0 scn 0 0 10 10 re f");
        assert_eq!(p[0].fill, Some([1.0, 0.0, 0.0]));
    }

    /// A resolver that knows one pattern (`/P0` → green) and nothing else, to
    /// exercise the `resolve_pattern` seam without a document.
    #[derive(Debug)]
    struct GreenPattern;
    impl NamedColorResolver for GreenPattern {
        fn resolve(&self, _name: &[u8], _comps: &[f64]) -> Option<[f64; 3]> {
            None
        }
        fn resolve_pattern(&self, name: &[u8]) -> Option<[f64; 3]> {
            (name == b"P0").then_some([0.0, 1.0, 0.0])
        }
    }

    fn paths_with(content: &[u8], resolver: &dyn NamedColorResolver) -> Vec<VectorPath> {
        let ops = parse_content(content).unwrap();
        vector_paths_from_ops(&ops, &BTreeMap::new(), resolver)
    }

    #[test]
    fn pattern_fill_resolves_to_representative_colour_not_previous() {
        // `1 0 0 rg` (red) then `/Pattern cs /P0 scn`: the resolver maps the
        // pattern to its representative green, so the fill is GREEN — not the
        // stale red, the visible bug this seam fixes.
        let p = paths_with(
            b"1 0 0 rg /Pattern cs /P0 scn 0 0 10 10 re f",
            &GreenPattern,
        );
        assert_eq!(p.len(), 1);
        assert_eq!(
            p[0].fill,
            Some([0.0, 1.0, 0.0]),
            "pattern fill ≠ previous red"
        );
    }

    #[test]
    fn pattern_stroke_resolves_to_representative_colour() {
        // Same on the stroke side via `/Pattern CS /P0 SCN`.
        let p = paths_with(
            b"0 0 1 RG /Pattern CS /P0 SCN 1 w 0 0 m 50 0 l S",
            &GreenPattern,
        );
        assert_eq!(p[0].stroke, Some([0.0, 1.0, 0.0]));
        assert_eq!(p[0].fill, None);
    }

    #[test]
    fn unknown_pattern_keeps_previous_colour() {
        // An unknown pattern name the resolver can't map leaves the fill as-is.
        let p = paths_with(
            b"1 0 0 rg /Pattern cs /PX scn 0 0 10 10 re f",
            &GreenPattern,
        );
        assert_eq!(p[0].fill, Some([1.0, 0.0, 0.0]));
    }

    /// A resolver that maps `/P0` to a red→blue axial gradient. The endpoints
    /// are pushed through the CTM the extractor hands over, so the test proves
    /// the extractor forwards the pattern-instantiation matrix.
    #[derive(Debug)]
    struct AxialPattern;
    impl NamedColorResolver for AxialPattern {
        fn resolve(&self, _name: &[u8], _comps: &[f64]) -> Option<[f64; 3]> {
            None
        }
        fn resolve_pattern_gradient(&self, name: &[u8], ctm: &Matrix) -> Option<PathGradient> {
            if name != b"P0" {
                return None;
            }
            let (x0, y0) = ctm.apply(0.0, 0.0);
            let (x1, y1) = ctm.apply(100.0, 0.0);
            Some(PathGradient {
                stops: vec![(0.0, [1.0, 0.0, 0.0]), (1.0, [0.0, 0.0, 1.0])],
                x0,
                y0,
                x1,
                y1,
                extend: [true, true],
                radial: None,
                mesh: false,
            })
        }
    }

    #[test]
    fn pattern_fill_transports_gradient_with_user_space_axis() {
        // `/Pattern cs /P0 scn` under a CTM: the path carries the full gradient
        // (stops + axis in user space), and `fill` keeps a flat representative
        // stand-in (the ramp's mid colour) for gradient-unaware consumers.
        let p = paths_with(
            b"2 0 0 2 10 20 cm /Pattern cs /P0 scn 0 0 10 10 re f",
            &AxialPattern,
        );
        assert_eq!(p.len(), 1);
        let g = p[0]
            .fill_gradient
            .as_ref()
            .expect("shading pattern must transport a gradient, not only a flat fill");
        assert_eq!(g.stops.len(), 2);
        assert_eq!(g.stops[0], (0.0, [1.0, 0.0, 0.0]));
        assert_eq!(g.stops[1], (1.0, [0.0, 0.0, 1.0]));
        // Axis transformed by the CTM at pattern-instantiation time.
        assert_eq!((g.x0, g.y0), (10.0, 20.0));
        assert_eq!((g.x1, g.y1), (210.0, 20.0));
        assert_eq!(g.extend, [true, true]);
        // Flat fallback: the gradient's mid colour, not the previous colour.
        assert_eq!(p[0].fill, Some([0.5, 0.0, 0.5]));
    }

    #[test]
    fn flat_colour_after_pattern_clears_the_gradient() {
        // A gradient pattern followed by a plain `rg`: the second paint must
        // not inherit the first's gradient.
        let p = paths_with(
            b"/Pattern cs /P0 scn 0 1 0 rg 0 0 10 10 re f",
            &AxialPattern,
        );
        assert!(p[0].fill_gradient.is_none(), "flat fill clears gradient");
        assert_eq!(p[0].fill, Some([0.0, 1.0, 0.0]));
    }
}
