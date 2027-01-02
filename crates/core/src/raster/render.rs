//! Vector content rasterizer: interpret a page's content stream (paths, fills,
//! strokes, colours, CTM) and paint into a [`Canvas`]. Zero dependencies.
//!
//! This is slice 1 of the renderer — vector graphics only. Text glyphs and
//! images are drawn by later slices on top of the same canvas and fill engine.
//! Clipping (`W`/`W*`) is intersected with every subsequent paint operation.

use std::collections::BTreeMap;

use super::canvas::{BlendMode, Canvas, ClipMask, Edge};
use crate::content::{parse_content, Operation, PageMatrix as Matrix};
use crate::font::cmap::TextDecoder;
use crate::font::GlyphSource;
use crate::object::Object;

/// One vertex of a mesh-shading triangle: a position in the shading's own
/// coordinate space plus its already-resolved device-RGB colour. The colour is
/// baked at parse time (the `/ColorSpace` / `/Function` is evaluated by the
/// document, exactly like the axial/radial ramp) so the rasterizer stays free of
/// the object graph and only interpolates.
#[derive(Debug, Clone, Copy)]
pub struct MeshVertex {
    /// X in shading space.
    pub x: f64,
    /// Y in shading space.
    pub y: f64,
    /// Resolved device-RGB colour at this vertex.
    pub color: [u8; 3],
}

/// The shape of a PDF shading (ISO 32000-1 §8.7.4.5): a function-based (type 1)
/// shading, an axial (type 2) gradient, a radial (type 3) gradient, or a mesh
/// (types 4–7) reduced to a list of Gouraud-shaded triangles. Coordinates are in
/// the shading's own space; for function-based/axial/radial the renderer maps
/// device pixels back into this space to evaluate the colour, while a mesh maps
/// each triangle *forward* to device space and barycentric-interpolates the
/// per-vertex colours.
#[derive(Debug, Clone)]
pub enum ShadingKind {
    /// Function-based (type 1): a 2-in→N-out `/Function` colours each point of a
    /// 2-D `/Domain`. The colour grid is pre-sampled into [`Shading::func_grid`]
    /// (a `grid_w × grid_h` lattice over the domain); `inv_matrix` maps a point
    /// in the shading's target coordinate space back into domain space (the
    /// inverse of the shading's `/Matrix`). A point outside the domain is not
    /// painted.
    Function {
        /// `/Domain` `[x0 x1 y0 y1]` in domain space.
        domain: [f64; 4],
        /// Columns of the pre-sampled colour grid (x axis of the domain).
        grid_w: usize,
        /// Rows of the pre-sampled colour grid (y axis of the domain).
        grid_h: usize,
        /// Shading-target space → domain space (inverse of `/Matrix`).
        inv_matrix: Matrix,
    },
    /// Axial: the gradient runs along the segment `(x0,y0)→(x1,y1)`.
    Axial { x0: f64, y0: f64, x1: f64, y1: f64 },
    /// Radial: between circle `(x0,y0,r0)` and circle `(x1,y1,r1)`.
    Radial {
        x0: f64,
        y0: f64,
        r0: f64,
        x1: f64,
        y1: f64,
        r1: f64,
    },
    /// Mesh (types 4–7): a flat list of Gouraud triangles. Free-form (4) and
    /// lattice (5) Gouraud meshes contribute their triangles directly; Coons (6)
    /// and tensor (7) patches are subdivided into a triangle grid by the parser.
    /// Each triple of [`MeshVertex`] is one triangle (`triangles.len()` is a
    /// multiple of 3).
    Mesh { triangles: Vec<MeshVertex> },
}

/// A resolved shading ready to paint: its geometry, a pre-sampled 256-entry RGB
/// colour ramp across `t ∈ [0,1]` (the `/Function` already evaluated), the two
/// `/Extend` flags, and the matrix mapping shading space to the device.
#[derive(Debug, Clone)]
pub struct Shading {
    /// Gradient geometry, in shading space.
    pub kind: ShadingKind,
    /// 256 RGB triples sampled across the colour function (`t = i/255`). Used by
    /// axial/radial; empty for function-based (type 1, see `func_grid`) and mesh.
    pub ramp: Vec<[u8; 3]>,
    /// Pre-sampled `grid_w × grid_h` RGB colour grid over the 2-D `/Domain` of a
    /// function-based (type 1) shading, row-major (`y * grid_w + x`). Empty for
    /// every other shading kind.
    pub func_grid: Vec<[u8; 3]>,
    /// `[extend_start, extend_end]` — paint beyond `t<0` / `t>1`.
    pub extend: [bool; 2],
    /// Maps shading space → device pixels (composed by the caller).
    pub to_device: Matrix,
}

impl Shading {
    /// Look up the ramp colour for a `t` in `[0,1]`.
    fn color_at(&self, t: f64) -> [u8; 3] {
        let n = self.ramp.len();
        if n == 0 {
            return [0, 0, 0];
        }
        let idx = ((t.clamp(0.0, 1.0) * (n - 1) as f64).round() as usize).min(n - 1);
        self.ramp[idx]
    }
}

/// A form XObject (`/Subtype /Form`) resolved for rasterization: its content
/// bytes, `/Matrix`, `/BBox`, the fonts and images of its own `/Resources`, and a
/// child resource context for any forms/shadings *it* invokes. Returned by
/// [`ResourceCtx::form_xobject`] and reused for type-1 tiling patterns.
//
// `Debug` is hand-written (below): the `ctx` field is a `Box<dyn ResourceCtx>`,
// which has no `Debug` bound, so the field is summarised rather than printed.
// The lifetime `'a` ties the child context to the provider that produced it
// (typically the document borrow), so a nested form can resolve its own names.
pub struct FormXObject<'a> {
    /// Decoded content stream of the form.
    pub content: Vec<u8>,
    /// The form's `/Matrix` (form space → the space where `Do` was invoked).
    pub matrix: Matrix,
    /// The form's `/BBox` `[x0 y0 x1 y1]` (a clip on the form's own marks).
    pub bbox: [f64; 4],
    /// Tiling-pattern `/XStep`; zero for an ordinary form XObject.
    pub x_step: f64,
    /// Tiling-pattern `/YStep`; zero for an ordinary form XObject.
    pub y_step: f64,
    /// Whether this is a `PaintType 2` pattern using the invoking base colour.
    pub uncoloured: bool,
    /// Fonts of the form's own `/Resources`.
    pub fonts: RenderFonts,
    /// Images of the form's own `/Resources`.
    pub images: RenderImages,
    /// Resource context for nested resources of *this* form.
    pub ctx: Box<dyn ResourceCtx + 'a>,
}

impl std::fmt::Debug for FormXObject<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FormXObject")
            .field("content_len", &self.content.len())
            .field("matrix", &self.matrix)
            .field("bbox", &self.bbox)
            .field("fonts", &self.fonts.len())
            .field("images", &self.images.len())
            .finish_non_exhaustive()
    }
}

/// Parameters pulled from an ExtGState (`gs`) that affect compositing: constant
/// non-stroking/stroking alphas (`/ca`, `/CA`), a blend mode (`/BM`),
/// and an optional soft mask resolved to a full-page device-resolution alpha buffer.
#[derive(Debug, Clone, Default)]
pub struct ExtGStateParams {
    /// `/ca` non-stroking constant alpha, if present.
    pub fill_alpha: Option<f64>,
    /// `/CA` stroking constant alpha, if present.
    pub stroke_alpha: Option<f64>,
    /// `/BM` blend mode, if present.
    pub blend: Option<BlendMode>,
    /// `/SMask`: `None` when absent, `Some(None)` for `/None`, or a resolved mask.
    pub soft_mask: Option<Option<ClipMask>>,
}

/// Resolves the named resources a content stream refers to (form XObjects,
/// shadings, patterns, ExtGStates) into ready-to-render data. Implemented by the
/// document, which owns the object graph; the rasterizer stays object-graph-free.
///
/// Every method is keyed by the resource *name* used in the stream (e.g. the `Fm0`
/// in `/Fm0 Do`) and resolved against the **current** resources scope — a nested
/// form's context resolves names against that form's `/Resources`.
pub trait ResourceCtx {
    /// Resolve a `/Form` XObject named `name` (for the `Do` operator).
    fn form_xobject(&self, name: &[u8]) -> Option<FormXObject<'_>>;
    /// Resolve a shading named `name` in the `/Shading` sub-dictionary (`sh`).
    fn shading(&self, name: &[u8]) -> Option<Shading>;
    /// Resolve a shading **pattern** (PatternType 2) named `name`, returning the
    /// shading already carrying its pattern matrix in `to_device` *relative to the
    /// page base* (the caller composes the base in). For `scn`/`SCN`.
    fn pattern_shading(&self, name: &[u8]) -> Option<Shading>;
    /// Resolve a **tiling** pattern (PatternType 1) named `name` as a form to
    /// repeat at `/XStep`/`/YStep` across the filled area.
    fn tiling_pattern(&self, name: &[u8]) -> Option<FormXObject<'_>>;
    /// Resolve an ExtGState named `name` (the `gs` operator).
    fn ext_gstate(&self, name: &[u8]) -> Option<ExtGStateParams>;
    /// Resolve a *named* colour space (`cs`/`CS` operand) from the current
    /// `/Resources /ColorSpace` dictionary and convert `comps` to device RGB.
    /// Returns `None` when the name isn't a colour space the document can resolve
    /// (the interpreter then falls back to an arity-based Device interpretation).
    /// Device-space names (`DeviceGray`/`DeviceRGB`/`DeviceCMYK`) are resolved
    /// here too so a `cs /DeviceCMYK … scn` path is exact.
    fn resolve_color(&self, name: &[u8], comps: &[f64]) -> Option<[u8; 3]>;
    /// Decode an inline image (the `raw` bytes the content parser captured for a
    /// `BI`…`EI` operation: everything after `BI` up to and including `EI`) into a
    /// ready-to-blit [`RenderImage`], reusing the document's image pipeline.
    /// The default returns `None` (contexts that don't own the object graph can't
    /// decode); the document-backed context overrides it. ISO 32000-1 §8.9.7.
    fn inline_image(&self, _raw: &[u8]) -> Option<RenderImage> {
        None
    }

    /// Whether the optional-content (layer) referenced by a `/OC … BDC` marked
    /// sequence is **visible** in the default configuration (ISO 32000-1 §8.11).
    /// `prop` is the second operand of `/OC <prop> BDC`: a `/Name` keyed in the
    /// current `/Resources /Properties` (resolving to an OCG or OCMD), or an
    /// inline OCG/OCMD dictionary. A `false` return makes the rasterizer skip
    /// every painting operator up to the matching `EMC`.
    ///
    /// The default returns `true` (contexts without an object graph can't tell
    /// what's hidden, so they show everything) — the prior behaviour.
    fn oc_marked_visible(&self, _prop: &Object) -> bool {
        true
    }

    /// Whether an XObject named `name` (in the current `/Resources /XObject`) is
    /// **visible** given its own `/OC` entry (ISO 32000-1 §8.11.3.3). A `Do`
    /// targeting a hidden XObject paints nothing. The default returns `true`.
    fn oc_xobject_visible(&self, _name: &[u8]) -> bool {
        true
    }
}

/// A resource context that resolves nothing — used by [`render_content_into`],
/// which keeps the simple (page-content-only, no nested forms/shadings) behaviour
/// for callers that don't supply a document-backed [`ResourceCtx`].
#[derive(Debug)]
pub struct NoResources;

impl ResourceCtx for NoResources {
    fn form_xobject(&self, _name: &[u8]) -> Option<FormXObject<'_>> {
        None
    }
    fn shading(&self, _name: &[u8]) -> Option<Shading> {
        None
    }
    fn pattern_shading(&self, _name: &[u8]) -> Option<Shading> {
        None
    }
    fn tiling_pattern(&self, _name: &[u8]) -> Option<FormXObject<'_>> {
        None
    }
    fn ext_gstate(&self, _name: &[u8]) -> Option<ExtGStateParams> {
        None
    }
    fn resolve_color(&self, _name: &[u8], _comps: &[f64]) -> Option<[u8; 3]> {
        None
    }
}

/// A font ready to render: its embedded glyph program (TrueType or CFF, when
/// available) and the code→Unicode decoder used to pick glyphs for simple fonts.
#[derive(Debug, Clone)]
pub struct RenderFont {
    /// The parsed embedded glyph program, if the font embeds one.
    pub program: Option<GlyphSource>,
    /// Code→Unicode decoder (drives glyph lookup for simple fonts).
    pub decoder: TextDecoder,
    /// Composite (Type0) font: 2-byte codes, glyph id taken as the CID.
    pub two_byte: bool,
    /// Composite-font `/Encoding` CMap mapping a 2-byte code → CID (a predefined
    /// CJK CMap or an embedded CMap stream). `None` ⇒ Identity-H (code == CID),
    /// the common case. Applied before `cid_to_gid` resolves CID → glyph id.
    pub code_to_cid: Option<crate::font::cmap::Cmap>,
    /// Simple-font character-code → glyph-id map, resolved from the PDF
    /// `/Encoding` (base + `/Differences`) against the program's own charset.
    /// Primary glyph-selection path for simple fonts whose program has no usable
    /// Unicode cmap (notably subset CFF, where `gid_for_unicode` is unavailable).
    /// `None` falls back to the code→Unicode→cmap path.
    pub code_to_gid: Option<BTreeMap<u32, u16>>,
    /// Composite-font CID → glyph-id map from a non-identity `/CIDToGIDMap`
    /// stream. `None` means identity (CID is the glyph id), the common case.
    pub cid_to_gid: Option<Vec<u16>>,
    /// `/Type3` font payload: each glyph is a PDF content stream in `/CharProcs`,
    /// drawn under `/FontMatrix`. `Some` only for Type3 fonts, which carry no
    /// `program`; [`show_text`] then executes the per-code glyph procedure
    /// instead of filling an outline. `None` for all other font types.
    pub type3: Option<Type3Glyphs>,
}

/// A `/Type3` font's drawable glyph descriptions (ISO 32000-1 §9.6.5). Unlike
/// every other font kind, a Type3 glyph is **not** an outline in an embedded
/// program: it's a small PDF content stream (`/CharProcs`) positioned by the
/// font's `/FontMatrix` and selected by `/Encoding` `/Differences`. The fields
/// are fully owned (no document borrow) so a [`RenderFont`] stays `'static` and
/// `Clone`; [`show_text`] runs each proc through the same content-stream
/// rasterizer used for page content and form XObjects.
#[derive(Debug, Clone)]
pub struct Type3Glyphs {
    /// The font's `/FontMatrix` `[a b c d e f]` (glyph space → text space).
    pub font_matrix: [f64; 6],
    /// Character code → decoded `/CharProcs` content stream. A code absent here
    /// (no `/Differences` entry, or a name with no matching proc) draws nothing
    /// but still advances by its `/Widths` entry.
    pub char_procs: BTreeMap<u32, Vec<u8>>,
    /// Fonts of the font's `/Resources` (a glyph proc may set `Tf` and show
    /// nested text). Empty when the font declares no `/Resources /Font`.
    pub fonts: RenderFonts,
    /// Images of the font's `/Resources` (a glyph proc may `Do` an image).
    pub images: RenderImages,
}

/// Per-page render fonts, keyed by font resource name (as used by `Tf`).
pub type RenderFonts = BTreeMap<Vec<u8>, RenderFont>;

/// A decoded image XObject ready to blit (8-bit RGBA, row-major top-to-bottom).
#[derive(Debug, Clone)]
pub struct RenderImage {
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// `width*height*4` RGBA bytes.
    pub rgba: Vec<u8>,
    /// `/ImageMask true`: a 1-bit stencil. The RGB samples are ignored and the
    /// *current fill colour* of the graphics state is painted through the
    /// unmasked pixels (their alpha is the stencil coverage). `false` for an
    /// ordinary image whose own RGB is painted.
    pub stencil: bool,
}

/// Per-page image XObjects, keyed by resource name (as used by `Do`).
pub type RenderImages = BTreeMap<Vec<u8>, RenderImage>;

/// Blit an image XObject into the canvas. The image fills the unit square in
/// user space, mapped to the device by `ctm` then `base`; we inverse-map each
/// device pixel to a texel so up- and down-scaling both work without gaps.
/// `global_alpha` (`0.0..=1.0`) scales the image's own per-pixel alpha — used to
/// honour an annotation appearance's `/CA` opacity. An optional `clip` (active
/// `W` clip ∩ soft mask) further modulates each pixel, and `blend` selects the
/// compositing mode. For an `/ImageMask` stencil (`image.stencil`), `fill` is the
/// current fill colour painted through the unmasked pixels (the texel RGB is
/// ignored); for an ordinary image `fill` is unused.
#[allow(clippy::too_many_arguments)]
fn blit_image_clipped(
    canvas: &mut Canvas,
    image: &RenderImage,
    ctm: &Matrix,
    base: &Matrix,
    global_alpha: f64,
    clip: Option<&ClipMask>,
    blend: BlendMode,
    fill: [u8; 3],
) {
    if image.width == 0 || image.height == 0 {
        return;
    }
    let m = ctm.then(base); // (u, v) in [0,1]² → device
    let [a, b, c, d, e, f] = m.0;
    let det = a * d - b * c;
    if det.abs() < 1e-12 {
        return;
    }

    let corners = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)].map(|(u, v)| m.apply(u, v));
    let min_x = corners
        .iter()
        .map(|p| p.0)
        .fold(f64::INFINITY, f64::min)
        .floor()
        .max(0.0) as i32;
    let max_x = corners
        .iter()
        .map(|p| p.0)
        .fold(f64::NEG_INFINITY, f64::max)
        .ceil()
        .min(canvas.width as f64) as i32;
    let min_y = corners
        .iter()
        .map(|p| p.1)
        .fold(f64::INFINITY, f64::min)
        .floor()
        .max(0.0) as i32;
    let max_y = corners
        .iter()
        .map(|p| p.1)
        .fold(f64::NEG_INFINITY, f64::max)
        .ceil()
        .min(canvas.height as f64) as i32;

    let (w, h) = (image.width as usize, image.height as usize);
    for py in min_y..max_y {
        for px in min_x..max_x {
            let dx = px as f64 + 0.5 - e;
            let dy = py as f64 + 0.5 - f;
            let u = (d * dx - c * dy) / det;
            let v = (-b * dx + a * dy) / det;
            if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) {
                continue;
            }
            let col = ((u * w as f64) as usize).min(w - 1);
            // Image row 0 is the top of the image, which is v = 1.
            let row = (((1.0 - v) * h as f64) as usize).min(h - 1);
            let idx = (row * w + col) * 4;
            // A stencil mask paints the current fill colour through its unmasked
            // pixels; an ordinary image paints its own RGB texel.
            let color = if image.stencil {
                fill
            } else {
                [image.rgba[idx], image.rgba[idx + 1], image.rgba[idx + 2]]
            };
            let mut alpha = image.rgba[idx + 3] as f64 / 255.0 * global_alpha;
            if let Some(cmask) = clip {
                alpha *= cmask.at(px, py);
            }
            if alpha >= 1.0 && blend == BlendMode::Normal && !image.stencil {
                let di = ((py as usize) * (canvas.width as usize) + px as usize) * 4;
                canvas.pixels[di] = color[0];
                canvas.pixels[di + 1] = color[1];
                canvas.pixels[di + 2] = color[2];
                canvas.pixels[di + 3] = 0xFF;
            } else {
                canvas.blend_mode(px, py, color, alpha, blend);
            }
        }
    }
}

#[derive(Clone)]
struct GState {
    ctm: Matrix,
    fill: [u8; 3],
    stroke: [u8; 3],
    line_width: f64,
    /// Line cap style (`J`): 0 butt, 1 round, 2 projecting square.
    line_cap: u8,
    /// Line join style (`j`): 0 miter, 1 round, 2 bevel.
    line_join: u8,
    /// Miter limit (`M`), used when a miter join would be too long.
    miter_limit: f64,
    /// PDF dash array (`d`), empty for a solid stroke.
    dash: Vec<f64>,
    /// Phase into the dash array (`d`'s second operand).
    dash_phase: f64,
    /// Active clip mask (per-pixel coverage). `None` = unclipped.
    clip: Option<ClipMask>,
    /// Current separable blend mode (from an ExtGState `/BM`).
    blend: BlendMode,
    /// Constant non-stroking alpha (`/ca`), `1.0` = opaque.
    fill_alpha: f64,
    /// Constant stroking alpha (`/CA`), `1.0` = opaque.
    stroke_alpha: f64,
    /// Active soft mask as a device-resolution alpha buffer (`/SMask`).
    soft_mask: Option<ClipMask>,
    /// Name of the fill colour's shading pattern, if the fill colour space is
    /// `/Pattern` and `scn` named a pattern (axial/radial or tiling).
    fill_pattern: Option<Vec<u8>>,
    /// Name of the stroking pattern selected by `SCN`, if any.
    stroke_pattern: Option<Vec<u8>>,
    /// Name of the current *non-stroking* colour space set by `cs`, used to
    /// resolve `sc`/`scn` operands through [`ResourceCtx::resolve_color`] (named
    /// Separation/DeviceN/Indexed/ICCBased/Lab spaces). `None` = device space
    /// implied by `g`/`rg`/`k` or by `sc`/`scn` arity.
    fill_cs: Option<Vec<u8>>,
    /// Name of the current *stroking* colour space set by `CS` (for `SC`/`SCN`).
    stroke_cs: Option<Vec<u8>>,
}

impl GState {
    fn new(ctm: Matrix) -> Self {
        GState {
            ctm,
            fill: [0, 0, 0],
            stroke: [0, 0, 0],
            line_width: 1.0,
            line_cap: 0,
            line_join: 0,
            miter_limit: 10.0,
            dash: Vec::new(),
            dash_phase: 0.0,
            clip: None,
            blend: BlendMode::Normal,
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            soft_mask: None,
            fill_pattern: None,
            stroke_pattern: None,
            fill_cs: None,
            stroke_cs: None,
        }
    }

    /// The combined per-pixel clip for painting: the active clip ∩ soft mask
    /// (`None` when neither is set, so callers can skip the multiply fast-path).
    fn paint_clip(&self) -> Option<ClipMask> {
        match (&self.clip, &self.soft_mask) {
            (Some(c), Some(m)) => Some(c.intersect(m)),
            (Some(c), None) => Some(c.clone()),
            (None, Some(m)) => Some(m.clone()),
            (None, None) => None,
        }
    }
}

fn nums(op: &Operation) -> Vec<f64> {
    op.operands.iter().filter_map(Object::as_f64).collect()
}

fn cmyk_to_rgb(c: f64, m: f64, y: f64, k: f64) -> [u8; 3] {
    // Clamp each component first: an out-of-range value (e.g. c = 1.5 or
    // k = -0.5) would otherwise push r/g/b outside [0, 1] and the `as u8`
    // cast would wrap (e.g. -127.5 → 129) instead of saturating.
    let (c, m, y, k) = (
        c.clamp(0.0, 1.0),
        m.clamp(0.0, 1.0),
        y.clamp(0.0, 1.0),
        k.clamp(0.0, 1.0),
    );
    let r = (1.0 - c) * (1.0 - k);
    let g = (1.0 - m) * (1.0 - k);
    let b = (1.0 - y) * (1.0 - k);
    [
        (r * 255.0).round() as u8,
        (g * 255.0).round() as u8,
        (b * 255.0).round() as u8,
    ]
}

fn gray(v: f64) -> [u8; 3] {
    let g = (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    [g, g, g]
}

/// Resolve an `sc`/`scn`/`SC`/`SCN` colour. When a named colour space is active
/// (`cs_name`), resolve through the document (`ResourceCtx`) so Separation,
/// DeviceN, Indexed, ICCBased and Lab spaces convert correctly. Otherwise — or
/// when the name can't be resolved — fall back to the Device space implied by
/// the operand count (1=Gray, 3=RGB, 4=CMYK). `None` only when neither path
/// yields a colour (caller keeps the previous fill/stroke).
fn resolve_set_color(
    ctx: &dyn ResourceCtx,
    cs_name: Option<&[u8]>,
    comps: &[f64],
) -> Option<[u8; 3]> {
    if let Some(name) = cs_name {
        if let Some(rgb) = ctx.resolve_color(name, comps) {
            return Some(rgb);
        }
    }
    match comps.len() {
        1 => Some(gray(comps[0])),
        3 => Some(rgb(comps[0], comps[1], comps[2])),
        4 => Some(cmyk_to_rgb(comps[0], comps[1], comps[2], comps[3])),
        _ => None,
    }
}

fn rgb(r: f64, g: f64, b: f64) -> [u8; 3] {
    [
        (r.clamp(0.0, 1.0) * 255.0).round() as u8,
        (g.clamp(0.0, 1.0) * 255.0).round() as u8,
        (b.clamp(0.0, 1.0) * 255.0).round() as u8,
    ]
}

/// Flatten a cubic Bézier into line segments, appending device points.
fn flatten_cubic(
    p0: (f64, f64),
    p1: (f64, f64),
    p2: (f64, f64),
    p3: (f64, f64),
    to_device: &dyn Fn(f64, f64) -> (f64, f64),
    out: &mut Vec<(f64, f64)>,
) {
    const STEPS: usize = 16;
    for i in 1..=STEPS {
        let t = i as f64 / STEPS as f64;
        let mt = 1.0 - t;
        let x = mt * mt * mt * p0.0
            + 3.0 * mt * mt * t * p1.0
            + 3.0 * mt * t * t * p2.0
            + t * t * t * p3.0;
        let y = mt * mt * mt * p0.1
            + 3.0 * mt * mt * t * p1.1
            + 3.0 * mt * t * t * p2.1
            + t * t * t * p3.1;
        out.push(to_device(x, y));
    }
}

fn close_current_subpath(subpaths: &mut [Vec<(f64, f64)>]) {
    if let Some(subpath) = subpaths.last_mut() {
        if let Some(&first) = subpath.first() {
            if subpath.last() != Some(&first) {
                subpath.push(first);
            }
        }
    }
}

fn subpath_edges(subpaths: &[Vec<(f64, f64)>]) -> Vec<Edge> {
    let mut edges = Vec::new();
    for sub in subpaths {
        if sub.len() < 2 {
            continue;
        }
        for i in 0..sub.len() {
            let (x0, y0) = sub[i];
            let (x1, y1) = sub[(i + 1) % sub.len()]; // implicit close for fill
            edges.push(Edge { x0, y0, x1, y1 });
        }
    }
    edges
}

/// Build fill edges for a stroked path: one quad per painted dash segment,
/// joins and round or projecting-square caps. The dash phase runs continuously
/// across each subpath.
fn stroke_edges(
    subpaths: &[Vec<(f64, f64)>],
    width: f64,
    dash: &[f64],
    dash_phase: f64,
    line_cap: u8,
    line_join: u8,
    miter_limit: f64,
) -> Vec<Edge> {
    fn push_quad(edges: &mut Vec<Edge>, p0: (f64, f64), p1: (f64, f64), half: f64) {
        let (x0, y0) = p0;
        let (x1, y1) = p1;
        let (dx, dy) = (x1 - x0, y1 - y0);
        let len = (dx * dx + dy * dy).sqrt();
        if len < 1e-9 {
            return;
        }
        let (nx, ny) = (-dy / len * half, dx / len * half);
        let quad = [
            (x0 + nx, y0 + ny),
            (x1 + nx, y1 + ny),
            (x1 - nx, y1 - ny),
            (x0 - nx, y0 - ny),
        ];
        for i in 0..4 {
            edges.push(Edge {
                x0: quad[i].0,
                y0: quad[i].1,
                x1: quad[(i + 1) % 4].0,
                y1: quad[(i + 1) % 4].1,
            });
        }
    }

    fn push_round_cap(edges: &mut Vec<Edge>, center: (f64, f64), radius: f64) {
        const SEGMENTS: usize = 16;
        let points: Vec<(f64, f64)> = (0..SEGMENTS)
            .map(|i| {
                let angle = i as f64 * std::f64::consts::TAU / SEGMENTS as f64;
                (
                    center.0 + radius * angle.cos(),
                    center.1 + radius * angle.sin(),
                )
            })
            .collect();
        for i in 0..SEGMENTS {
            edges.push(Edge {
                x0: points[i].0,
                y0: points[i].1,
                x1: points[(i + 1) % SEGMENTS].0,
                y1: points[(i + 1) % SEGMENTS].1,
            });
        }
    }

    fn extend(
        start: (f64, f64),
        end: (f64, f64),
        half: f64,
        at_start: bool,
        at_end: bool,
    ) -> ((f64, f64), (f64, f64)) {
        let (dx, dy) = (end.0 - start.0, end.1 - start.1);
        let len = (dx * dx + dy * dy).sqrt();
        if len < 1e-9 {
            return (start, end);
        }
        let (ux, uy) = (dx / len, dy / len);
        (
            if at_start {
                (start.0 - ux * half, start.1 - uy * half)
            } else {
                start
            },
            if at_end {
                (end.0 + ux * half, end.1 + uy * half)
            } else {
                end
            },
        )
    }

    fn push_polygon(edges: &mut Vec<Edge>, points: &[(f64, f64)]) {
        for i in 0..points.len() {
            edges.push(Edge {
                x0: points[i].0,
                y0: points[i].1,
                x1: points[(i + 1) % points.len()].0,
                y1: points[(i + 1) % points.len()].1,
            });
        }
    }

    fn push_join(
        edges: &mut Vec<Edge>,
        previous: (f64, f64),
        vertex: (f64, f64),
        next: (f64, f64),
        half: f64,
        line_join: u8,
        miter_limit: f64,
    ) {
        let incoming = (vertex.0 - previous.0, vertex.1 - previous.1);
        let outgoing = (next.0 - vertex.0, next.1 - vertex.1);
        let incoming_len = (incoming.0 * incoming.0 + incoming.1 * incoming.1).sqrt();
        let outgoing_len = (outgoing.0 * outgoing.0 + outgoing.1 * outgoing.1).sqrt();
        if incoming_len < 1e-9 || outgoing_len < 1e-9 {
            return;
        }
        let cross = incoming.0 * outgoing.1 - incoming.1 * outgoing.0;
        if cross.abs() < 1e-9 {
            return;
        }
        if line_join == 1 {
            push_round_cap(edges, vertex, half);
            return;
        }

        let side = if cross > 0.0 { -1.0 } else { 1.0 };
        let normal0 = (
            -incoming.1 / incoming_len * half * side,
            incoming.0 / incoming_len * half * side,
        );
        let normal1 = (
            -outgoing.1 / outgoing_len * half * side,
            outgoing.0 / outgoing_len * half * side,
        );
        let first = (vertex.0 + normal0.0, vertex.1 + normal0.1);
        let second = (vertex.0 + normal1.0, vertex.1 + normal1.1);

        if line_join == 0 {
            let cosine =
                (incoming.0 * outgoing.0 + incoming.1 * outgoing.1) / (incoming_len * outgoing_len);
            let denominator = 1.0 + cosine;
            let ratio = 1.0 / ((1.0 - cosine).max(0.0) * 0.5).sqrt();
            if denominator > 1e-9 && ratio <= miter_limit {
                let miter = (
                    vertex.0 + (normal0.0 + normal1.0) / denominator,
                    vertex.1 + (normal0.1 + normal1.1) / denominator,
                );
                push_polygon(edges, &[vertex, first, miter, second]);
                return;
            }
        }
        push_polygon(edges, &[vertex, first, second]);
    }

    fn dash_on_at(pattern: &[f64], total: f64, phase: f64, distance: f64) -> bool {
        let mut position = (phase.max(0.0) + distance) % total;
        let mut index = 0usize;
        for _ in 0..pattern.len() {
            if (position - pattern[index]).abs() < 1e-9 {
                return false;
            }
            if position < pattern[index] {
                return index.is_multiple_of(2);
            }
            position -= pattern[index];
            index = (index + 1) % pattern.len();
        }
        index.is_multiple_of(2)
    }

    let half = (width / 2.0).max(0.35);
    let pattern: Vec<f64> = dash.iter().map(|v| v.max(0.0)).collect();
    let total: f64 = pattern.iter().sum();
    let mut edges = Vec::new();
    for sub in subpaths {
        let closed = sub.len() > 2 && sub.first() == sub.last();
        let mut travelled = 0.0;
        for (seg_index, seg) in sub.windows(2).enumerate() {
            let (x0, y0) = seg[0];
            let (x1, y1) = seg[1];
            let (dx, dy) = (x1 - x0, y1 - y0);
            let len = (dx * dx + dy * dy).sqrt();
            if len < 1e-6 {
                continue;
            }
            if total <= 1e-12 {
                let first = seg_index == 0;
                let last = seg_index + 2 == sub.len();
                let (start, end) = if line_cap == 2 && !closed {
                    extend((x0, y0), (x1, y1), half, first, last)
                } else {
                    ((x0, y0), (x1, y1))
                };
                push_quad(&mut edges, start, end, half);
                if line_cap == 1 && !closed {
                    if first {
                        push_round_cap(&mut edges, (x0, y0), half);
                    }
                    if last {
                        push_round_cap(&mut edges, (x1, y1), half);
                    }
                }
                if seg_index + 2 < sub.len() {
                    push_join(
                        &mut edges,
                        (x0, y0),
                        (x1, y1),
                        sub[seg_index + 2],
                        half,
                        line_join,
                        miter_limit,
                    );
                }
                travelled += len;
                continue;
            }

            let mut travelled_phase = travelled % total;
            if travelled_phase <= 1e-9 {
                travelled_phase = 0.0;
            }
            let mut phase = (dash_phase.max(0.0) + travelled_phase) % total;
            let mut index = 0usize;
            for _ in 0..pattern.len() {
                if phase < pattern[index]
                    || (phase == 0.0 && pattern[index] == 0.0 && index.is_multiple_of(2))
                {
                    break;
                }
                phase -= pattern[index];
                index = (index + 1) % pattern.len();
            }
            let mut remaining = pattern[index] - phase;
            let mut position = 0.0;
            while position < len - 1e-9 {
                let step = remaining.min(len - position);
                if index.is_multiple_of(2) && step > 1e-9 {
                    let a = position / len;
                    let b = (position + step) / len;
                    let start = (x0 + dx * a, y0 + dy * a);
                    let end = (x0 + dx * b, y0 + dy * b);
                    let (start, end) = if line_cap == 2 {
                        extend(start, end, half, true, true)
                    } else {
                        (start, end)
                    };
                    push_quad(&mut edges, start, end, half);
                    if line_cap == 1 {
                        push_round_cap(&mut edges, start, half);
                        push_round_cap(&mut edges, end, half);
                    }
                } else if index.is_multiple_of(2) && line_cap == 1 && remaining <= 1e-9 {
                    let a = position / len;
                    push_round_cap(&mut edges, (x0 + dx * a, y0 + dy * a), half);
                }
                position += step;
                remaining -= step;
                if remaining <= 1e-9 {
                    index = (index + 1) % pattern.len();
                    remaining = pattern[index];
                }
            }
            if seg_index + 2 < sub.len() && dash_on_at(&pattern, total, dash_phase, travelled + len)
            {
                push_join(
                    &mut edges,
                    (x0, y0),
                    (x1, y1),
                    sub[seg_index + 2],
                    half,
                    line_join,
                    miter_limit,
                );
            }
            travelled += len;
        }
        if closed && (total <= 1e-12 || dash_on_at(&pattern, total, dash_phase, travelled)) {
            push_join(
                &mut edges,
                sub[sub.len() - 2],
                sub[0],
                sub[1],
                half,
                line_join,
                miter_limit,
            );
        }
    }
    edges
}

/// Rasterize a decoded content stream onto a fresh canvas of `width × height`
/// device pixels. `base` maps page user space (origin bottom-left, y up) to the
/// device (origin top-left, y down). `fonts` provides glyph outlines per font
/// resource name; an empty map renders vector graphics only.
pub fn render_content(
    content: &[u8],
    width: u32,
    height: u32,
    base: Matrix,
    fonts: &RenderFonts,
    images: &RenderImages,
) -> Canvas {
    let mut canvas = Canvas::new(width, height);
    render_content_into(&mut canvas, content, base, fonts, images, 1.0);
    canvas
}

/// Rasterize a decoded content stream onto an **existing** canvas, painting over
/// whatever is already there. `base` maps the stream's user space to the device;
/// `global_alpha` (`0.0..=1.0`) scales every paint operation's coverage/alpha so
/// a caller can honour a constant opacity (an annotation appearance's `/CA`).
///
/// This is the simple entry point: it resolves no nested resources, so form
/// XObjects (`Do`), shadings (`sh`/pattern fills) and ExtGState soft masks are
/// not drawn. Use [`render_content_into_ctx`] with a document-backed
/// [`ResourceCtx`] for full fidelity.
pub fn render_content_into(
    canvas: &mut Canvas,
    content: &[u8],
    base: Matrix,
    fonts: &RenderFonts,
    images: &RenderImages,
    global_alpha: f64,
) {
    render_content_into_ctx(
        canvas,
        content,
        base,
        fonts,
        images,
        global_alpha,
        &NoResources,
        0,
        None,
        false,
        &[],
    );
}

/// The full content-stream rasterizer: like [`render_content_into`] but resolves
/// nested resources through `ctx` — form XObjects (`Do`), axial/radial shadings
/// (`sh` and shading-pattern fills), and ExtGState blend modes + soft masks
/// (`gs`). `depth` is the current form-nesting depth (cycle/recursion guard);
/// `init_clip` seeds the graphics-state clip (a parent form's `/BBox` + active
/// clip when recursing).
///
/// When `skip_text` is true, the text-showing operators (`Tj`, `'`, `"`, `TJ`)
/// paint nothing: all text-state bookkeeping (the text matrix advances driven by
/// `'`/`"`/`Td`/`Tm`/…) still runs, but the glyph fills are suppressed. Text
/// clipping from Tr 4..7 remains active for subsequent non-text paints. Vector,
/// shading, image and pattern painting are unaffected. The flag is threaded into
/// nested form XObjects and tiling patterns so the whole content tree honours it.
///
/// `excluded` is an optional per-operation mask (indexed by this stream's parsed
/// op position): when `excluded[i]` is true, the **painting** of op `i` is
/// suppressed — fills/strokes/shadings/images/text — while all state bookkeeping
/// still runs (so positions of following content are unchanged). It applies to
/// the **top-level** stream only (nested forms/patterns are passed an empty mask,
/// since unified element op ranges are top-level), and generalises `skip_text` to
/// arbitrary element op ranges. An empty slice means "exclude nothing".
#[allow(clippy::too_many_arguments)]
pub fn render_content_into_ctx(
    canvas: &mut Canvas,
    content: &[u8],
    base: Matrix,
    fonts: &RenderFonts,
    images: &RenderImages,
    global_alpha: f64,
    ctx: &dyn ResourceCtx,
    depth: usize,
    init_clip: Option<&ClipMask>,
    skip_text: bool,
    excluded: &[bool],
) {
    render_content_inherited_into_ctx(
        canvas,
        content,
        base,
        fonts,
        images,
        global_alpha,
        ctx,
        depth,
        init_clip,
        skip_text,
        excluded,
        None,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_content_inherited_into_ctx(
    canvas: &mut Canvas,
    content: &[u8],
    base: Matrix,
    fonts: &RenderFonts,
    images: &RenderImages,
    global_alpha: f64,
    ctx: &dyn ResourceCtx,
    depth: usize,
    init_clip: Option<&ClipMask>,
    skip_text: bool,
    excluded: &[bool],
    initial_state: Option<&GState>,
) {
    let global_alpha = global_alpha.clamp(0.0, 1.0);
    if global_alpha <= 0.0 {
        return;
    }
    let operations = match parse_content(content) {
        Ok(ops) => ops,
        Err(_) => return,
    };

    let type3_d1 = initial_state.is_some()
        && operations
            .first()
            .is_some_and(|op| op.operator.as_slice() == b"d1");
    let mut state = initial_state
        .cloned()
        .unwrap_or_else(|| GState::new(Matrix::IDENTITY));
    if type3_d1 {
        state.stroke = state.fill;
        state.stroke_alpha = state.fill_alpha;
        state.stroke_pattern = state.fill_pattern.clone();
        state.stroke_cs = state.fill_cs.clone();
    }
    state.ctm = Matrix::IDENTITY;
    if initial_state.is_none() {
        state.clip = init_clip.cloned();
    }
    struct SavedTextState<'a> {
        font: Option<&'a RenderFont>,
        font_size: f64,
        leading: f64,
        char_spacing: f64,
        word_spacing: f64,
        h_scale: f64,
        text_rise: f64,
        rendering_mode: u8,
    }
    let mut stack: Vec<(GState, SavedTextState<'_>)> = Vec::new();

    // Path being constructed, in device space, split into sub-paths.
    let mut subpaths: Vec<Vec<(f64, f64)>> = Vec::new();
    let mut cur_user = (0.0, 0.0);
    let mut subpath_start_user = (0.0, 0.0);
    let mut start_new_subpath = false;
    // Pending clip armed by `W`/`W*`, applied at the next path-painting operator.
    let mut pending_clip: Option<bool> = None; // Some(even_odd)
                                               // Glyph outlines accumulated by Tr 4..7 within the current BT..ET object.
    let mut text_clip_edges: Vec<Edge> = Vec::new();

    // Text state.
    let mut tm = Matrix::IDENTITY;
    let mut tlm = Matrix::IDENTITY;
    let mut font: Option<&RenderFont> = None;
    let mut font_size = 0.0f64;
    let mut leading = 0.0f64;
    let mut char_spacing = 0.0f64;
    let mut word_spacing = 0.0f64;
    let mut h_scale = 1.0f64;
    // Text rise (`Ts`, ISO 32000-1 §9.3.1): baseline shift in text-space units.
    // Positive values move the baseline up (superscripts), negative down (subscripts).
    // This is text state, not text-object state: it persists across BT/ET and is
    // saved/restored by q/Q. Applied as a y-translation on `tm` before each text-show.
    let mut text_rise = 0.0f64;
    // Text rendering mode (`Tr`, ISO 32000-1 §9.3.6): 0 fill, 1 stroke, 2 fill+stroke,
    // 3 invisible, 4/5/6 add a clip path (paint bits of 0/1/2), 7 clip-only (invisible).
    // Like `Ts` it is text state: it persists across BT/ET and is saved/restored by q/Q.
    let mut rendering_mode = 0u8;

    // Optional-content (layer) visibility stack (ISO 32000-1 §8.11.3.2). Each
    // open marked-content sequence (`BDC`/`BMC`) pushes whether it is *visible*:
    // a `/OC` sequence whose group is OFF pushes `false`, every other marked
    // sequence pushes `true`. `oc_hidden` counts the currently-open hidden
    // frames, so painting is suppressed whenever **any** enclosing `/OC` is off
    // (nested layers: an inner ON inside an outer OFF stays hidden).
    let mut oc_stack: Vec<bool> = Vec::new();
    let mut oc_hidden: usize = 0usize;

    for (op_index, op) in operations.iter().enumerate() {
        let n = nums(op);
        // When this op falls inside an excluded element's range, suppress its
        // painting (like `skip_text`, but for arbitrary op ranges) while still
        // running all graphics/text-state bookkeeping below. An enclosing hidden
        // optional-content layer suppresses painting just the same.
        let op_excluded = excluded.get(op_index).copied().unwrap_or(false);
        let skip_paint = op_excluded || oc_hidden > 0;
        if type3_d1
            && matches!(
                op.operator.as_slice(),
                b"rg"
                    | b"RG"
                    | b"g"
                    | b"G"
                    | b"k"
                    | b"K"
                    | b"cs"
                    | b"CS"
                    | b"sc"
                    | b"scn"
                    | b"SC"
                    | b"SCN"
                    | b"gs"
            )
        {
            continue;
        }
        match op.operator.as_slice() {
            b"q" => stack.push((
                state.clone(),
                SavedTextState {
                    font,
                    font_size,
                    leading,
                    char_spacing,
                    word_spacing,
                    h_scale,
                    text_rise,
                    rendering_mode,
                },
            )),
            b"Q" => {
                if let Some((s, text)) = stack.pop() {
                    state = s;
                    font = text.font;
                    font_size = text.font_size;
                    leading = text.leading;
                    char_spacing = text.char_spacing;
                    word_spacing = text.word_spacing;
                    h_scale = text.h_scale;
                    text_rise = text.text_rise;
                    rendering_mode = text.rendering_mode;
                }
            }
            b"cm" if n.len() == 6 => {
                state.ctm = Matrix::new(n[0], n[1], n[2], n[3], n[4], n[5]).then(&state.ctm);
            }
            b"w" if !n.is_empty() => state.line_width = n[0],
            b"J" if !n.is_empty() => state.line_cap = n[0].clamp(0.0, 2.0) as u8,
            b"j" if !n.is_empty() => state.line_join = n[0].clamp(0.0, 2.0) as u8,
            b"M" if !n.is_empty() => state.miter_limit = n[0].max(1.0),
            b"d" => {
                state.dash = op
                    .operands
                    .first()
                    .and_then(Object::as_array)
                    .map(|items| items.iter().filter_map(Object::as_f64).collect())
                    .unwrap_or_default();
                state.dash_phase = op
                    .operands
                    .get(1)
                    .and_then(Object::as_f64)
                    .unwrap_or(0.0)
                    .max(0.0);
            }
            // The device-colour operators also reset the current colour space to
            // their device space (ISO 32000-1 §8.6.8), clearing any named `cs`.
            b"rg" if n.len() == 3 => {
                state.fill = rgb(n[0], n[1], n[2]);
                state.fill_pattern = None;
                state.fill_cs = None;
            }
            b"RG" if n.len() == 3 => {
                state.stroke = rgb(n[0], n[1], n[2]);
                state.stroke_cs = None;
                state.stroke_pattern = None;
            }
            b"g" if !n.is_empty() => {
                state.fill = gray(n[0]);
                state.fill_pattern = None;
                state.fill_cs = None;
            }
            b"G" if !n.is_empty() => {
                state.stroke = gray(n[0]);
                state.stroke_cs = None;
                state.stroke_pattern = None;
            }
            b"k" if n.len() == 4 => {
                state.fill = cmyk_to_rgb(n[0], n[1], n[2], n[3]);
                state.fill_pattern = None;
                state.fill_cs = None;
            }
            b"K" if n.len() == 4 => {
                state.stroke = cmyk_to_rgb(n[0], n[1], n[2], n[3]);
                state.stroke_cs = None;
                state.stroke_pattern = None;
            }
            // Non-stroking colour space: remember the name so `sc`/`scn` can
            // resolve it. `/Pattern` flips the fill into pattern mode; any other
            // space resets the colour to its initial value (black for the device
            // spaces; the spec's "initial value" otherwise).
            b"cs" => {
                state.fill_pattern = None;
                let name = op.operands.first().and_then(Object::as_name);
                if name == Some(b"Pattern".as_slice()) {
                    state.fill_cs = None;
                } else {
                    state.fill_cs = name.map(|n| n.to_vec());
                    state.fill = [0, 0, 0];
                }
            }
            // Stroking colour space.
            b"CS" => {
                let name = op.operands.first().and_then(Object::as_name);
                if name == Some(b"Pattern".as_slice()) {
                    state.stroke_cs = None;
                    state.stroke_pattern = None;
                } else {
                    state.stroke_cs = name.map(|n| n.to_vec());
                    state.stroke = [0, 0, 0];
                }
            }
            // Set the fill colour from components, or name a pattern (last operand
            // is a `/Name` when the colour space is `/Pattern`).
            b"sc" | b"scn" => {
                if let Some(Object::Name(name)) = op.operands.last() {
                    // Uncoloured patterns use the numeric base components before
                    // the pattern name; coloured patterns simply ignore them.
                    state.fill =
                        resolve_set_color(ctx, state.fill_cs.as_deref(), &n).unwrap_or(state.fill);
                    state.fill_pattern = Some(name.clone());
                } else {
                    state.fill_pattern = None;
                    state.fill =
                        resolve_set_color(ctx, state.fill_cs.as_deref(), &n).unwrap_or(state.fill);
                }
            }
            b"SC" | b"SCN" => {
                if let Some(Object::Name(name)) = op.operands.last() {
                    state.stroke = resolve_set_color(ctx, state.stroke_cs.as_deref(), &n)
                        .unwrap_or(state.stroke);
                    state.stroke_pattern = Some(name.clone());
                } else {
                    state.stroke_pattern = None;
                    state.stroke = resolve_set_color(ctx, state.stroke_cs.as_deref(), &n)
                        .unwrap_or(state.stroke);
                }
            }
            b"gs" => {
                if let Some(Object::Name(name)) = op.operands.first() {
                    if let Some(params) = ctx.ext_gstate(name) {
                        if let Some(blend) = params.blend {
                            state.blend = blend;
                        }
                        if let Some(a) = params.fill_alpha {
                            state.fill_alpha = a.clamp(0.0, 1.0);
                        }
                        if let Some(a) = params.stroke_alpha {
                            state.stroke_alpha = a.clamp(0.0, 1.0);
                        }
                        if let Some(mask) = params.soft_mask {
                            state.soft_mask = mask;
                        }
                    }
                }
            }
            b"m" if n.len() == 2 => {
                cur_user = (n[0], n[1]);
                subpath_start_user = cur_user;
                start_new_subpath = false;
                let ctm = state.ctm;
                subpaths.push(vec![device(&ctm, &base, n[0], n[1])]);
            }
            b"l" if n.len() == 2 => {
                let ctm = state.ctm;
                if start_new_subpath {
                    subpaths.push(vec![device(&ctm, &base, cur_user.0, cur_user.1)]);
                    start_new_subpath = false;
                }
                cur_user = (n[0], n[1]);
                if let Some(last) = subpaths.last_mut() {
                    last.push(device(&ctm, &base, n[0], n[1]));
                }
            }
            b"c" | b"v" | b"y" => {
                let ctm = state.ctm;
                let to_dev = |x: f64, y: f64| device(&ctm, &base, x, y);
                if start_new_subpath {
                    subpaths.push(vec![to_dev(cur_user.0, cur_user.1)]);
                    start_new_subpath = false;
                }
                let (p1, p2, p3) = bezier_control_points(op.operator.as_slice(), &n, cur_user);
                if let (Some(p1), Some(p2), Some(p3)) = (p1, p2, p3) {
                    if let Some(last) = subpaths.last_mut() {
                        flatten_cubic(cur_user, p1, p2, p3, &to_dev, last);
                    }
                    cur_user = p3;
                }
            }
            b"re" if n.len() == 4 => {
                let (x, y, w, h) = (n[0], n[1], n[2], n[3]);
                let ctm = state.ctm;
                subpaths.push(vec![
                    device(&ctm, &base, x, y),
                    device(&ctm, &base, x + w, y),
                    device(&ctm, &base, x + w, y + h),
                    device(&ctm, &base, x, y + h),
                    device(&ctm, &base, x, y),
                ]);
                cur_user = (x, y);
                subpath_start_user = cur_user;
                start_new_subpath = true;
            }
            b"h" => {
                if !subpaths.is_empty() {
                    close_current_subpath(&mut subpaths);
                    cur_user = subpath_start_user;
                    start_new_subpath = true;
                }
            }
            // `W`/`W*` arm a clip from the current path; it takes effect at the
            // next path-painting op (which may be `n`, a no-op paint).
            b"W" => pending_clip = Some(false),
            b"W*" => pending_clip = Some(true),
            b"f" | b"F" | b"f*" | b"b" | b"b*" | b"B" | b"B*" => {
                if matches!(op.operator.as_slice(), b"b" | b"b*") {
                    close_current_subpath(&mut subpaths);
                }
                let even_odd = op.operator.ends_with(b"*");
                let clip = state.paint_clip();
                // Excluded element: skip the actual fill/stroke paint, but still
                // commit the clip and clear the path so the stream stays correct.
                if !skip_paint {
                    if let Some(pat) = state.fill_pattern.clone() {
                        paint_pattern_fill(
                            canvas,
                            &subpaths,
                            even_odd,
                            false,
                            &pat,
                            &state,
                            &base,
                            global_alpha,
                            ctx,
                            depth,
                            skip_text,
                        );
                    } else {
                        canvas.fill_ext(
                            &subpath_edges(&subpaths),
                            state.fill,
                            even_odd,
                            global_alpha * state.fill_alpha,
                            clip.as_ref(),
                            state.blend,
                        );
                    }
                    if matches!(op.operator.as_slice(), b"b" | b"b*" | b"B" | b"B*") {
                        if let Some(pat) = state.stroke_pattern.clone() {
                            paint_pattern_fill(
                                canvas,
                                &subpaths,
                                false,
                                true,
                                &pat,
                                &state,
                                &base,
                                global_alpha,
                                ctx,
                                depth,
                                skip_text,
                            );
                        } else {
                            let lw = device_scale(&state.ctm, &base) * state.line_width;
                            canvas.fill_ext(
                                &stroke_edges(
                                    &subpaths,
                                    lw,
                                    &state.dash,
                                    state.dash_phase,
                                    state.line_cap,
                                    state.line_join,
                                    state.miter_limit,
                                ),
                                state.stroke,
                                false,
                                global_alpha * state.stroke_alpha,
                                clip.as_ref(),
                                state.blend,
                            );
                        }
                    }
                }
                commit_pending_clip(&mut state, &subpaths, &mut pending_clip, canvas);
                subpaths.clear();
                start_new_subpath = false;
            }
            b"S" | b"s" => {
                if op.operator.as_slice() == b"s" {
                    close_current_subpath(&mut subpaths);
                }
                let clip = state.paint_clip();
                if !skip_paint {
                    if let Some(pat) = state.stroke_pattern.clone() {
                        paint_pattern_fill(
                            canvas,
                            &subpaths,
                            false,
                            true,
                            &pat,
                            &state,
                            &base,
                            global_alpha,
                            ctx,
                            depth,
                            skip_text,
                        );
                    } else {
                        let lw = device_scale(&state.ctm, &base) * state.line_width;
                        canvas.fill_ext(
                            &stroke_edges(
                                &subpaths,
                                lw,
                                &state.dash,
                                state.dash_phase,
                                state.line_cap,
                                state.line_join,
                                state.miter_limit,
                            ),
                            state.stroke,
                            false,
                            global_alpha * state.stroke_alpha,
                            clip.as_ref(),
                            state.blend,
                        );
                    }
                }
                commit_pending_clip(&mut state, &subpaths, &mut pending_clip, canvas);
                subpaths.clear();
                start_new_subpath = false;
            }
            b"n" => {
                commit_pending_clip(&mut state, &subpaths, &mut pending_clip, canvas);
                subpaths.clear();
                start_new_subpath = false;
            }

            // Paint a shading directly across the current clip region.
            b"sh" if !skip_paint => {
                if let Some(Object::Name(name)) = op.operands.first() {
                    if let Some(mut shading) = ctx.shading(name) {
                        // `sh` paints in the current user space → device.
                        shading.to_device = state.ctm.then(&base);
                        let clip = state.paint_clip();
                        paint_shading(
                            canvas,
                            &shading,
                            clip.as_ref(),
                            global_alpha * state.fill_alpha,
                            state.blend,
                        );
                    }
                }
            }

            // A `Do` whose XObject carries an `/OC` that is OFF (ISO 32000-1
            // §8.11.3.3) paints nothing, exactly like an enclosing hidden `/OC`
            // marked sequence — applies to both image and form XObjects.
            b"Do"
                if !skip_paint
                    && op
                        .operands
                        .first()
                        .and_then(Object::as_name)
                        .is_none_or(|name| ctx.oc_xobject_visible(name)) =>
            {
                if let Some(Object::Name(name)) = op.operands.first() {
                    if let Some(image) = images.get(name) {
                        let clip = state.paint_clip();
                        blit_image_clipped(
                            canvas,
                            image,
                            &state.ctm,
                            &base,
                            global_alpha * state.fill_alpha,
                            clip.as_ref(),
                            state.blend,
                            state.fill,
                        );
                    } else if depth < crate::content::MAX_FORM_DEPTH {
                        if let Some(form) = ctx.form_xobject(name) {
                            draw_form(canvas, &form, &state, &base, global_alpha, depth, skip_text);
                        }
                    }
                }
            }

            // Inline image (`BI`…`ID`<data>`EI`, §8.9.7): the content parser stored
            // the captured body as this op's single string operand. Decode it
            // through the same pipeline as `/Image` XObjects and blit it over the
            // unit square, exactly like a `Do` image. An `/IM true` stencil paints
            // the current fill colour through its mask.
            b"BI" if !skip_paint => {
                if let Some(Object::String(raw, _)) = op.operands.first() {
                    if let Some(image) = ctx.inline_image(raw) {
                        let clip = state.paint_clip();
                        blit_image_clipped(
                            canvas,
                            &image,
                            &state.ctm,
                            &base,
                            global_alpha * state.fill_alpha,
                            clip.as_ref(),
                            state.blend,
                            state.fill,
                        );
                    }
                }
            }

            // ── text ──
            b"BT" => {
                text_clip_edges.clear();
                tm = Matrix::IDENTITY;
                tlm = Matrix::IDENTITY;
            }
            b"ET" => commit_text_clip(&mut state, &mut text_clip_edges, canvas),
            b"Tf" => {
                if let Some(Object::Name(name)) = op.operands.first() {
                    font = fonts.get(name);
                }
                if let Some(&sz) = n.last() {
                    font_size = sz;
                }
            }
            b"Td" if n.len() == 2 => {
                tlm = Matrix::translate(n[0], n[1]).then(&tlm);
                tm = tlm;
            }
            b"TD" if n.len() == 2 => {
                leading = -n[1];
                tlm = Matrix::translate(n[0], n[1]).then(&tlm);
                tm = tlm;
            }
            b"Tm" if n.len() == 6 => {
                tlm = Matrix::new(n[0], n[1], n[2], n[3], n[4], n[5]);
                tm = tlm;
            }
            b"T*" => {
                tlm = Matrix::translate(0.0, -leading).then(&tlm);
                tm = tlm;
            }
            b"TL" if !n.is_empty() => leading = n[0],
            b"Tc" if !n.is_empty() => char_spacing = n[0],
            b"Tw" if !n.is_empty() => word_spacing = n[0],
            b"Tz" if !n.is_empty() => h_scale = n[0] / 100.0,
            // ISO 32000-1 §9.3.1: text rise (baseline shift). Positive values
            // move the baseline up (superscripts), negative down (subscripts).
            // Applied as a y-translation on `tm` before each text-show so
            // glyphs are placed at the shifted baseline.
            b"Ts" if !n.is_empty() => text_rise = n[0],
            // Text rendering mode (`Tr`, ISO 32000-1 §9.3.6). Text state: persists
            // across BT/ET and is saved/restored by q/Q (see `SavedTextState`).
            b"Tr" if !n.is_empty() => rendering_mode = n[0].clamp(0.0, 7.0) as u8,
            b"Tj" | b"'" | b"\"" => {
                if op.operator.as_slice() != b"Tj" {
                    // ' and " move to the next line first; " also sets spacing.
                    if op.operator.as_slice() == b"\"" && op.operands.len() >= 3 {
                        word_spacing = op.operands[0].as_f64().unwrap_or(word_spacing);
                        char_spacing = op.operands[1].as_f64().unwrap_or(char_spacing);
                    }
                    tlm = Matrix::translate(0.0, -leading).then(&tlm);
                    tm = tlm;
                }
                if let (Some(f), Some(Object::String(bytes, _))) = (font, op.operands.last()) {
                    if !skip_paint {
                        show_text(
                            canvas,
                            f,
                            font_size,
                            &mut tm,
                            &state,
                            &base,
                            rendering_mode,
                            skip_text,
                            char_spacing,
                            word_spacing,
                            h_scale,
                            text_rise,
                            global_alpha,
                            bytes,
                            &mut text_clip_edges,
                            ctx,
                            depth,
                        );
                    }
                }
            }
            b"TJ" => {
                if let (Some(f), Some(Object::Array(items))) = (font, op.operands.first()) {
                    for item in items {
                        if let Object::String(bytes, _) = item {
                            if !skip_paint {
                                show_text(
                                    canvas,
                                    f,
                                    font_size,
                                    &mut tm,
                                    &state,
                                    &base,
                                    rendering_mode,
                                    skip_text,
                                    char_spacing,
                                    word_spacing,
                                    h_scale,
                                    text_rise,
                                    global_alpha,
                                    bytes,
                                    &mut text_clip_edges,
                                    ctx,
                                    depth,
                                );
                            }
                        } else if let Some(adj) = item.as_f64() {
                            let dx = -adj / 1000.0 * font_size * h_scale;
                            tm = Matrix::translate(dx, 0.0).then(&tm);
                        }
                    }
                }
            }

            // ── marked content (optional-content visibility, §8.11.3.2) ──
            // `BDC`/`BMC` open a sequence; `EMC` closes the innermost one. A
            // `/OC <prop> BDC` gates the enclosed operators on the referenced
            // group's visibility — push `false` (hidden) when the group is OFF.
            // Every other marked sequence (`/Span … BDC`, `BMC`) pushes `true`,
            // so the stack stays balanced and a hidden ancestor keeps its
            // descendants hidden regardless of their own tag.
            b"BDC" | b"BMC" => {
                let visible = if op.operator.as_slice() == b"BDC"
                    && op.operands.first().and_then(Object::as_name) == Some(b"OC".as_slice())
                {
                    op.operands
                        .get(1)
                        .is_none_or(|prop| ctx.oc_marked_visible(prop))
                } else {
                    true
                };
                oc_stack.push(visible);
                if !visible {
                    oc_hidden += 1;
                }
            }
            b"EMC" => {
                if let Some(visible) = oc_stack.pop() {
                    if !visible {
                        oc_hidden = oc_hidden.saturating_sub(1);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Commit a pending `W`/`W*` clip (armed earlier) using the current path, at a
/// path-painting operator. The new clip intersects the existing one (PDF clips
/// only shrink). Clears `pending`.
fn commit_pending_clip(
    state: &mut GState,
    subpaths: &[Vec<(f64, f64)>],
    pending: &mut Option<bool>,
    canvas: &Canvas,
) {
    let Some(even_odd) = pending.take() else {
        return;
    };
    let edges = subpath_edges(subpaths);
    if edges.is_empty() {
        return;
    }
    let mask = ClipMask::from_edges(canvas.width, canvas.height, &edges, even_odd);
    state.clip = Some(match &state.clip {
        Some(existing) => existing.intersect(&mask),
        None => mask,
    });
}

fn commit_text_clip(state: &mut GState, pending: &mut Vec<Edge>, canvas: &Canvas) {
    let edges = std::mem::take(pending);
    if edges.is_empty() {
        return;
    }
    let mask = ClipMask::from_edges(canvas.width, canvas.height, &edges, false);
    state.clip = Some(match &state.clip {
        Some(existing) => existing.intersect(&mask),
        None => mask,
    });
}

/// Draw a form XObject: compose its `/Matrix` onto the invoking CTM, clip to its
/// `/BBox`, and recurse through the content renderer with the form's own
/// resources and child context. The composed `/BBox` ∩ active clip is seeded as
/// the child's initial clip so the form's marks stay inside its box. `depth+1`
/// bounds nesting (cycle guard).
#[allow(clippy::too_many_arguments)]
fn draw_form(
    canvas: &mut Canvas,
    form: &FormXObject,
    state: &GState,
    base: &Matrix,
    global_alpha: f64,
    depth: usize,
    skip_text: bool,
) {
    // Form space → invoking user space → device base. The form draws in this
    // composed coordinate system, so we fold it into a new base for the recursion.
    let form_ctm = form.matrix.then(&state.ctm);
    let form_base = form_ctm.then(base);

    // Clip to the form's /BBox (its corners mapped through the form CTM), then
    // intersect with the currently active clip + soft mask.
    let [x0, y0, x1, y1] = form.bbox;
    let corners =
        [(x0, y0), (x1, y0), (x1, y1), (x0, y1)].map(|(x, y)| device(&form_ctm, base, x, y));
    let bbox_edges: Vec<Edge> = (0..4)
        .map(|i| {
            let (ax, ay) = corners[i];
            let (bx, by) = corners[(i + 1) % 4];
            Edge {
                x0: ax,
                y0: ay,
                x1: bx,
                y1: by,
            }
        })
        .collect();
    let bbox_mask = ClipMask::from_edges(canvas.width, canvas.height, &bbox_edges, false);
    let clip = match state.paint_clip() {
        Some(active) => active.intersect(&bbox_mask),
        None => bbox_mask,
    };
    let mut form_state = GState::new(Matrix::IDENTITY);
    form_state.blend = state.blend;
    form_state.clip = Some(clip.clone());

    render_content_inherited_into_ctx(
        canvas,
        &form.content,
        form_base,
        &form.fonts,
        &form.images,
        global_alpha * state.fill_alpha,
        form.ctx.as_ref(),
        depth + 1,
        None,
        skip_text,
        // Exclusion masks address top-level element op ranges only; nested form
        // content carries no such index, so it always paints.
        &[],
        Some(&form_state),
    );
}

/// Render a text-show string: for each character code, look up its glyph and
/// paint it per the text rendering mode (`Tr`), advancing the text matrix by the
/// glyph's width in **every** mode (even the invisible ones). `state` supplies the
/// CTM, fill/stroke colours, line style, clip, blend and constant alphas;
/// `global_alpha` (annotation `/CA` opacity) scales both fill and stroke coverage.
/// `ctx`/`depth` are forwarded to the content-stream rasterizer for `/Type3`
/// glyph procedures (whose marks may invoke nested form/shading resources).
#[allow(clippy::too_many_arguments)]
fn show_text(
    canvas: &mut Canvas,
    font: &RenderFont,
    size: f64,
    tm: &mut Matrix,
    state: &GState,
    base: &Matrix,
    rendering_mode: u8,
    suppress_paint: bool,
    char_spacing: f64,
    word_spacing: f64,
    h_scale: f64,
    // Text rise (`Ts`, ISO 32000-1 §9.3.1): baseline shift in text-space units.
    // Applied as a y-translation on the text matrix before each glyph placement.
    text_rise: f64,
    global_alpha: f64,
    bytes: &[u8],
    text_clip: &mut Vec<Edge>,
    ctx: &dyn ResourceCtx,
    depth: usize,
) {
    let ctm = &state.ctm;
    let clip = state.paint_clip();
    let fill_alpha = global_alpha * state.fill_alpha;
    // `/Type3` fonts draw each glyph as a content stream, not an outline — split
    // off to the dedicated path that executes the `/CharProcs` procedure under
    // `FontMatrix · Tm · CTM · base`.
    if let Some(type3) = &font.type3 {
        show_text_type3(
            canvas,
            font,
            type3,
            size,
            tm,
            state,
            base,
            rendering_mode,
            suppress_paint,
            char_spacing,
            word_spacing,
            h_scale,
            text_rise,
            global_alpha,
            bytes,
            ctx,
            depth,
        );
        return;
    }
    // Paint bits of the rendering mode (ISO 32000-1 §9.3.6). Modes 4–7 also
    // accumulate glyph outlines for the clip committed at ET. Mode 3 (and 7,
    // which is clip-only) paints nothing but still advances the pen below.
    let paint_fill = !suppress_paint && matches!(rendering_mode, 0 | 2 | 4 | 6);
    let paint_stroke = !suppress_paint && matches!(rendering_mode, 1 | 2 | 5 | 6);
    let add_clip = rendering_mode >= 4;
    // Vertical writing mode (ISO 32000-1 §9.4.4): a composite font whose
    // `/Encoding` CMap is `*-V`/`Identity-V`/`/WMode 1`. Each glyph is offset from
    // the pen by its `/W2`/`/DW2` position vector (so it centres on the vertical
    // baseline) and the pen steps top-to-bottom by the vertical displacement `w1y`
    // (≤ 0) rather than rightward by `w0`. Horizontal fonts keep the unchanged path.
    let vertical = font.decoder.wmode() == 1;
    let mut i = 0;
    while i < bytes.len() {
        let (code, consumed): (u32, usize) = if font.two_byte && i + 1 < bytes.len() {
            (((bytes[i] as u32) << 8) | bytes[i + 1] as u32, 2)
        } else {
            (bytes[i] as u32, 1)
        };
        let code_bytes = &bytes[i..i + consumed];
        i += consumed;

        // Composite-font CID for this code: map code → CID through the `/Encoding`
        // CMap when it isn't `Identity-H` (a predefined CJK or embedded CMap), else
        // the code *is* the CID. This CID keys both the `/W` width table and the
        // `/CIDToGIDMap` glyph lookup below. (Unused for simple fonts.)
        let cid = match &font.code_to_cid {
            Some(cmap) => cmap.cid(code as u16).unwrap_or(code as u16) as u32,
            None => code,
        };

        // Vertical mode: place the glyph so its **vertical** origin (origin 1) sits
        // at the pen — shift the outline by `-v` (the position vector from origin 0
        // to origin 1) — and step the pen by `w1y` afterwards. `(w1y, vx, vy)` come
        // back in user-space points (already font-size scaled). Both offsets are 0
        // for a horizontal font, leaving the path below unchanged.
        let (v_w1y, off_x, off_y) = if vertical {
            let (w1y, vx, vy) = font.decoder.vertical_metric(code as u16, size);
            (w1y, -vx * h_scale, -vy)
        } else {
            (0.0, 0.0, 0.0)
        };

        // Authoritative pen advance from the PDF width table (`/Widths` keyed by
        // code for simple fonts, `/W`+`/DW` keyed by **CID** for composite ones).
        // ISO 32000-1 §9.2.4 makes these widths the displacement of record; the
        // embedded program's own metric is only a fallback, and a subset CFF that
        // omits the charstring width operand can otherwise report 0 and collapse
        // whole words. `None` → no width table → use the program's `advance_width`
        // (filled below), else the 0.5-em guess.
        let width_key = if font.two_byte { cid } else { code };
        let dict_advance = font
            .decoder
            .widths
            .as_ref()
            .map(|w| w.advance(width_key) * size / 1000.0);

        let mut advance = dict_advance.unwrap_or(size * 0.5); // fallback width
        if let Some(ttf) = &font.program {
            let upem = ttf.units_per_em();
            let gid = if font.two_byte {
                // Composite font: map CID → glyph id through a non-identity
                // `/CIDToGIDMap` when present, else the CID is the glyph id
                // directly (the Identity case).
                match &font.cid_to_gid {
                    Some(map) => map.get(cid as usize).copied().unwrap_or(0),
                    None => cid as u16,
                }
            } else if let Some(gid) = font
                .code_to_gid
                .as_ref()
                .and_then(|m| m.get(&code).copied())
            {
                // Simple font: PDF `/Encoding` → charset glyph id (handles subset
                // CFF, whose program carries no Unicode cmap).
                gid
            } else {
                let decoded = font.decoder.decode(code_bytes);
                let scalar = decoded.chars().next().map(|c| c as u32).unwrap_or(code);
                ttf.gid_for_unicode(scalar).unwrap_or(0)
            };
            let s = size / upem;
            // Accumulate ALL contours of the glyph into one edge set and fill
            // ONCE. Filling each contour separately painted glyph counters (the
            // holes in O, e, a, 0, 8, B…) solid, because an isolated inner
            // contour has no outer contour to subtract from. TrueType/CFF
            // outlines wind their outer and inner contours in opposite
            // directions, so a single non-zero fill carves the counters out.
            //
            // Skip glyph id 0 (`.notdef`): an unresolved code must render as
            // *nothing*, never the notdef box — drawing it would litter the page
            // with tofu wherever a code didn't map (e.g. a glyph absent from a
            // subset). The cursor still advances by the notdef width below.
            // ISO 32000-1 §9.3.1: text rise (`Ts`) translates the baseline
            // along the y-axis in text space before each glyph is placed.
            // Compose as a pre-multiplication on a local copy of `tm` so the
            // cursor advance below remains unaffected (rise is a per-glyph
            // offset, not a persistent shift of the text line).
            let tm_with_rise = if text_rise.abs() > 1e-12 {
                Matrix::translate(0.0, text_rise).then(tm)
            } else {
                *tm
            };
            // Build the glyph's device-space contours once, then paint them per the
            // mode's fill/stroke bits and/or accumulate them into the ET text clip.
            if paint_fill || paint_stroke || add_clip {
                let polygons = if gid == 0 {
                    Vec::new()
                } else {
                    ttf.glyph_polygons(gid)
                };
                let mut contours: Vec<Vec<(f64, f64)>> = Vec::new();
                for poly in polygons {
                    if poly.len() < 3 {
                        continue;
                    }
                    let dev: Vec<(f64, f64)> = poly
                        .iter()
                        .map(|&(gx, gy)| {
                            // `off_x`/`off_y` are 0 horizontally; in vertical mode they
                            // shift the glyph by `-v` so origin 1 lands at the pen.
                            let (ux, uy) =
                                tm_with_rise.apply(gx * s * h_scale + off_x, gy * s + off_y);
                            device(ctm, base, ux, uy)
                        })
                        .collect();
                    contours.push(dev);
                }
                if paint_fill || add_clip {
                    // One non-zero fill across all contours carves the counters out.
                    let mut edges = Vec::new();
                    for dev in &contours {
                        for k in 0..dev.len() {
                            let (x0, y0) = dev[k];
                            let (x1, y1) = dev[(k + 1) % dev.len()];
                            edges.push(Edge { x0, y0, x1, y1 });
                        }
                    }
                    if add_clip {
                        text_clip.extend(edges.iter().copied());
                    }
                    if paint_fill && !edges.is_empty() {
                        canvas.fill_ext(
                            &edges,
                            state.fill,
                            false,
                            fill_alpha,
                            clip.as_ref(),
                            state.blend,
                        );
                    }
                }
                if paint_stroke {
                    // Stroke each contour as an explicitly closed subpath so
                    // `stroke_edges` joins (rather than caps) the outline. The line
                    // width is the graphics-state width scaled to device space by the
                    // CTM — independent of the font size, per §9.3.6.
                    let subpaths: Vec<Vec<(f64, f64)>> = contours
                        .iter()
                        .map(|dev| {
                            let mut sub = dev.clone();
                            let first = sub[0];
                            if sub.last() != Some(&first) {
                                sub.push(first);
                            }
                            sub
                        })
                        .collect();
                    let lw = device_scale(ctm, base) * state.line_width;
                    let edges = stroke_edges(
                        &subpaths,
                        lw,
                        &state.dash,
                        state.dash_phase,
                        state.line_cap,
                        state.line_join,
                        state.miter_limit,
                    );
                    if !edges.is_empty() {
                        canvas.fill_ext(
                            &edges,
                            state.stroke,
                            false,
                            global_alpha * state.stroke_alpha,
                            clip.as_ref(),
                            state.blend,
                        );
                    }
                }
            }
            // The PDF width table wins when present (already in `advance`); only
            // fall back to the program's own glyph metric when the font carries
            // no `/Widths`/`/W`.
            if dict_advance.is_none() {
                advance = ttf.advance_width(gid) / upem * size;
            }
        }

        if vertical {
            // Vertical pen step: the glyph's vertical displacement `w1y` (≤ 0)
            // plus `Tc`/`Tw` applied along the text-space y-axis. `Tw` only acts on
            // the single-byte code 32 (never produced by a 2-byte composite font,
            // so it is inert here, matching the spec).
            let mut step = v_w1y - char_spacing;
            if consumed == 1 && code == 32 {
                step -= word_spacing;
            }
            *tm = Matrix::translate(0.0, step).then(tm);
        } else {
            let mut step = advance + char_spacing;
            if consumed == 1 && code == 32 {
                step += word_spacing;
            }
            *tm = Matrix::translate(step * h_scale, 0.0).then(tm);
        }
    }
}

fn type3_d1_device_bounds(
    content: &[u8],
    glyph_base: &Matrix,
    canvas: &Canvas,
) -> Option<(i32, i32, i32, i32)> {
    let operations = parse_content(content).ok()?;
    let first = operations.first()?;
    if first.operator.as_slice() != b"d1" {
        return None;
    }
    let n = nums(first);
    if n.len() != 6 {
        return None;
    }
    let corners = [(n[2], n[3]), (n[4], n[3]), (n[4], n[5]), (n[2], n[5])]
        .map(|(x, y)| glyph_base.apply(x, y));
    let min_x = corners
        .iter()
        .map(|point| point.0)
        .fold(f64::INFINITY, f64::min)
        .floor() as i32
        - 2;
    let min_y = corners
        .iter()
        .map(|point| point.1)
        .fold(f64::INFINITY, f64::min)
        .floor() as i32
        - 2;
    let max_x = corners
        .iter()
        .map(|point| point.0)
        .fold(f64::NEG_INFINITY, f64::max)
        .ceil() as i32
        + 2;
    let max_y = corners
        .iter()
        .map(|point| point.1)
        .fold(f64::NEG_INFINITY, f64::max)
        .ceil() as i32
        + 2;
    Some((
        min_x.max(0),
        min_y.max(0),
        max_x.min(canvas.width as i32),
        max_y.min(canvas.height as i32),
    ))
}

/// Draw a `/Type3` text-show string (ISO 32000-1 §9.6.5). Each character code is
/// a glyph whose description is a PDF content stream in `/CharProcs`, drawn in
/// **glyph space** mapped to text space by the font's `/FontMatrix`. For each
/// code we compose the glyph render matrix
/// `FontMatrix · scale(fontSize·h_scale, fontSize) · Ts-adjusted Tm · CTM` and run the proc
/// through the same content-stream rasterizer used for page content and form
/// XObjects (so its fills, strokes, colours, images and even nested text all
/// honour the engine's full machinery). `d0` inherits the text-show graphics state
/// and lets the charproc override its colours; `d1` ignores colour-setting
/// operators and uses the text-show colour. The metrics operators themselves emit
/// no paint. The pen advances by the `/Widths` value transformed
/// through the `/FontMatrix` into text space — never the fixed 1000-unit divisor
/// the outline path uses, because a Type3 `/FontMatrix` is arbitrary.
#[allow(clippy::too_many_arguments)]
fn show_text_type3(
    canvas: &mut Canvas,
    font: &RenderFont,
    type3: &Type3Glyphs,
    size: f64,
    tm: &mut Matrix,
    state: &GState,
    base: &Matrix,
    rendering_mode: u8,
    suppress_paint: bool,
    char_spacing: f64,
    word_spacing: f64,
    h_scale: f64,
    text_rise: f64,
    global_alpha: f64,
    bytes: &[u8],
    ctx: &dyn ResourceCtx,
    depth: usize,
) {
    // ISO 32000-1 §9.3.6: only Tr 3 affects Type3 text. Every other mode,
    // including 4..7, runs the charproc as mode 0 and creates no text clip.
    let invisible = suppress_paint || rendering_mode == 3;
    let fm = Matrix(type3.font_matrix);
    // The width table for a Type3 font holds raw glyph-space advances; convert to
    // text space via the FontMatrix linear part (`(w,0)` displacement), then by
    // the font size. Falls back to half-em in text space when no `/Widths`.
    let width_table = font.decoder.widths.as_ref();
    for &byte in bytes {
        let code = byte as u32;

        // Glyph-space advance → text-space x displacement. `FontMatrix·(w,0)`
        // gives the per-glyph vector in text space; we take its magnitude in the
        // text x direction (a) since text advances horizontally.
        let glyph_w = width_table.map(|w| w.advance(code));
        let advance = match glyph_w {
            Some(w) => fm.0[0] * w * size,
            None => size * 0.5,
        };

        if let Some(content) = type3.char_procs.get(&code).filter(|_| !invisible) {
            // Glyph space → text space (FontMatrix), scaled by the font size and
            // horizontal scaling, then through the text matrix and CTM. The proc
            // is rendered with this composition as its `base` (user→device map),
            // intersecting the active clip so the glyph stays inside any W clip.
            let glyph_to_text = fm.then(&Matrix::new(size * h_scale, 0.0, 0.0, size, 0.0, 0.0));
            let tm_with_rise = if text_rise.abs() > 1e-12 {
                Matrix::translate(0.0, text_rise).then(tm)
            } else {
                *tm
            };
            let glyph_base = glyph_to_text
                .then(&tm_with_rise)
                .then(&state.ctm)
                .then(base);
            if depth < crate::content::MAX_FORM_DEPTH {
                let coverage_bounds = if state.fill_pattern.is_some()
                    || global_alpha * state.fill_alpha < 1.0
                    || state.blend != BlendMode::Normal
                    || state.clip.is_some()
                    || state.soft_mask.is_some()
                {
                    type3_d1_device_bounds(content, &glyph_base, canvas)
                } else {
                    None
                };
                if let Some((min_x, min_y, max_x, max_y)) = coverage_bounds {
                    if min_x < max_x && min_y < max_y {
                        let mut mask = Canvas::new((max_x - min_x) as u32, (max_y - min_y) as u32);
                        let mut mask_state = state.clone();
                        mask_state.fill = [0, 0, 0];
                        mask_state.stroke = [0, 0, 0];
                        mask_state.fill_alpha = 1.0;
                        mask_state.stroke_alpha = 1.0;
                        mask_state.blend = BlendMode::Normal;
                        mask_state.clip = None;
                        mask_state.soft_mask = None;
                        mask_state.fill_pattern = None;
                        mask_state.stroke_pattern = None;
                        mask_state.fill_cs = None;
                        mask_state.stroke_cs = None;
                        let crop_base =
                            glyph_base.then(&Matrix::translate(-(min_x as f64), -(min_y as f64)));
                        render_content_inherited_into_ctx(
                            &mut mask,
                            content,
                            crop_base,
                            &type3.fonts,
                            &type3.images,
                            1.0,
                            ctx,
                            depth + 1,
                            None,
                            false,
                            &[],
                            Some(&mask_state),
                        );
                        if let Some(pattern) = state.fill_pattern.clone() {
                            let mut coverage_mask = ClipMask {
                                width: canvas.width,
                                height: canvas.height,
                                cover: vec![
                                    0.0;
                                    (canvas.width as usize) * (canvas.height as usize)
                                ],
                            };
                            for local_y in 0..mask.height as i32 {
                                for local_x in 0..mask.width as i32 {
                                    let index = ((local_y as usize) * mask.width as usize
                                        + local_x as usize)
                                        * 4;
                                    let darkest = mask.pixels[index]
                                        .min(mask.pixels[index + 1])
                                        .min(mask.pixels[index + 2]);
                                    let px = min_x + local_x;
                                    let py = min_y + local_y;
                                    let output =
                                        (py as usize) * canvas.width as usize + px as usize;
                                    coverage_mask.cover[output] = 1.0 - f32::from(darkest) / 255.0;
                                }
                            }
                            let pattern_clip = match state.paint_clip() {
                                Some(active) => active.intersect(&coverage_mask),
                                None => coverage_mask,
                            };
                            paint_pattern_coverage(
                                canvas,
                                &pattern_clip,
                                false,
                                &pattern,
                                state,
                                &glyph_base,
                                global_alpha,
                                ctx,
                                depth + 1,
                                false,
                            );
                        } else {
                            let clip = state.paint_clip();
                            let alpha = (global_alpha * state.fill_alpha).clamp(0.0, 1.0);
                            for local_y in 0..mask.height as i32 {
                                for local_x in 0..mask.width as i32 {
                                    let index = ((local_y as usize) * mask.width as usize
                                        + local_x as usize)
                                        * 4;
                                    let darkest = mask.pixels[index]
                                        .min(mask.pixels[index + 1])
                                        .min(mask.pixels[index + 2]);
                                    let coverage = 1.0 - f64::from(darkest) / 255.0;
                                    if coverage <= 0.0 {
                                        continue;
                                    }
                                    let px = min_x + local_x;
                                    let py = min_y + local_y;
                                    let mut alpha = coverage * alpha;
                                    if let Some(clip) = &clip {
                                        alpha *= clip.at(px, py);
                                    }
                                    canvas.blend_mode(px, py, state.fill, alpha, state.blend);
                                }
                            }
                        }
                    }
                } else {
                    render_content_inherited_into_ctx(
                        canvas,
                        content,
                        glyph_base,
                        &type3.fonts,
                        &type3.images,
                        global_alpha,
                        ctx,
                        depth + 1,
                        None,
                        false,
                        &[],
                        Some(state),
                    );
                }
            }
        }

        let mut step = advance + char_spacing;
        if code == 32 {
            step += word_spacing;
        }
        *tm = Matrix::translate(step * h_scale, 0.0).then(tm);
    }
}

/// Invert an affine matrix `[a b c d e f]`. Returns `None` if it's singular.
fn invert(m: &Matrix) -> Option<Matrix> {
    let [a, b, c, d, e, f] = m.0;
    let det = a * d - b * c;
    if det.abs() < 1e-12 {
        return None;
    }
    let inv = 1.0 / det;
    let ia = d * inv;
    let ib = -b * inv;
    let ic = -c * inv;
    let id = a * inv;
    // Translation: -(e,f) mapped through the inverse linear part.
    let ie = -(e * ia + f * ic);
    let if_ = -(e * ib + f * id);
    Some(Matrix::new(ia, ib, ic, id, ie, if_))
}

/// The `[x_min, y_min, x_max, y_max]` device pixel bounds where a clip admits
/// anything; `None`/empty → the whole canvas. Lets shading/pattern paints scan
/// only the relevant region instead of every pixel.
fn clip_bounds(clip: Option<&ClipMask>, width: u32, height: u32) -> (i32, i32, i32, i32) {
    match clip {
        Some(c) => {
            let (mut x0, mut y0, mut x1, mut y1) = (width as i32, height as i32, 0i32, 0i32);
            for y in 0..height as i32 {
                for x in 0..width as i32 {
                    if c.at(x, y) > 0.0 {
                        x0 = x0.min(x);
                        y0 = y0.min(y);
                        x1 = x1.max(x + 1);
                        y1 = y1.max(y + 1);
                    }
                }
            }
            if x1 <= x0 || y1 <= y0 {
                (0, 0, 0, 0)
            } else {
                (x0, y0, x1, y1)
            }
        }
        None => (0, 0, width as i32, height as i32),
    }
}

/// Evaluate the gradient parameter `t ∈ [0,1]` (or out of range) for a point in
/// shading space, plus whether it should paint given the `/Extend` flags. Returns
/// `(t_clamped, paint?)`.
fn shading_param(kind: &ShadingKind, x: f64, y: f64, extend: [bool; 2]) -> (f64, bool) {
    match *kind {
        ShadingKind::Axial { x0, y0, x1, y1 } => {
            let dx = x1 - x0;
            let dy = y1 - y0;
            let len2 = dx * dx + dy * dy;
            if len2 < 1e-12 {
                return (0.0, false);
            }
            let t = ((x - x0) * dx + (y - y0) * dy) / len2;
            extended(t, extend)
        }
        ShadingKind::Radial {
            x0,
            y0,
            r0,
            x1,
            y1,
            r1,
        } => {
            // Find the largest s ∈ [0,1] (with Extend) such that the point lies on
            // circle C(s): centre lerp((x0,y0),(x1,y1),s), radius lerp(r0,r1,s).
            // Solve |P - C(s)| = R(s) → quadratic a s² + b s + c = 0.
            let cdx = x1 - x0;
            let cdy = y1 - y0;
            let dr = r1 - r0;
            let px = x - x0;
            let py = y - y0;
            let a = cdx * cdx + cdy * cdy - dr * dr;
            // |P − C(s)|² = R(s)² expands to a·s² + b·s + c = 0 with
            // b = −2·(px·cdx + py·cdy + r0·dr) (the sign matters: the
            // previous `+2·(… − r0·dr)` form gave the wrong root).
            let b = -2.0 * (px * cdx + py * cdy + r0 * dr);
            let c = px * px + py * py - r0 * r0;
            // Prefer the larger root (paints the circle nearer the end colour on
            // top), but only if its radius is non-negative and it paints under the
            // Extend flags.
            let mut best: Option<f64> = None;
            let mut consider = |s: f64| {
                if r0 + s * dr < 0.0 {
                    return; // negative-radius circle doesn't exist
                }
                if !extended(s, extend).1 {
                    return; // outside [0,1] and not extended on that side
                }
                if best.map(|prev| s > prev).unwrap_or(true) {
                    best = Some(s);
                }
            };
            if a.abs() < 1e-9 {
                if b.abs() > 1e-12 {
                    consider(-c / b);
                } else if c.abs() < 1e-12 {
                    // a = b = c = 0: the point lies on every interpolated
                    // circle (e.g. the start centre when r0 = 0 and the
                    // centre moves radially outward). Paint at s = 0.
                    consider(0.0);
                }
            } else {
                let disc = b * b - 4.0 * a * c;
                if disc >= 0.0 {
                    let sq = disc.sqrt();
                    consider((-b + sq) / (2.0 * a));
                    consider((-b - sq) / (2.0 * a));
                }
            }
            match best {
                Some(s) => extended(s, extend),
                None => (0.0, false),
            }
        }
        // Mesh shadings are painted triangle-by-triangle (forward-mapped), and
        // function-based shadings sample a 2-D colour grid directly; neither uses
        // this 1-D gradient-parameter inverse map.
        ShadingKind::Mesh { .. } | ShadingKind::Function { .. } => (0.0, false),
    }
}

/// Clamp `t` into `[0,1]` honouring the two `/Extend` flags: a `t<0` paints the
/// start colour only if `extend[0]`, `t>1` paints the end colour only if
/// `extend[1]`. Returns `(t_clamped, paint?)`.
fn extended(t: f64, extend: [bool; 2]) -> (f64, bool) {
    if t < 0.0 {
        (0.0, extend[0])
    } else if t > 1.0 {
        (1.0, extend[1])
    } else {
        (t, true)
    }
}

/// Paint a shading across the clip region: for each device pixel admitted by
/// `clip`, map it back into shading space, evaluate the gradient colour, and
/// blend it through the clip coverage. Used by `sh` (clip = active clip) and by
/// shading-pattern fills (clip = the painted path ∩ active clip).
fn paint_shading(
    canvas: &mut Canvas,
    shading: &Shading,
    clip: Option<&ClipMask>,
    global_alpha: f64,
    blend: BlendMode,
) {
    // Mesh shadings (types 4–7) are painted by forward-mapping each Gouraud
    // triangle to device space and barycentric-interpolating its colours, so they
    // take a separate path from the axial/radial per-pixel inverse map.
    if let ShadingKind::Mesh { triangles } = &shading.kind {
        paint_mesh(
            canvas,
            triangles,
            &shading.to_device,
            clip,
            global_alpha,
            blend,
        );
        return;
    }
    let Some(inv) = invert(&shading.to_device) else {
        return;
    };
    // Function-based shadings (type 1) also inverse-map each pixel into the
    // shading's space, but then index the pre-sampled 2-D `/Domain` colour grid
    // instead of evaluating a 1-D gradient parameter.
    if let ShadingKind::Function {
        domain,
        grid_w,
        grid_h,
        inv_matrix,
    } = &shading.kind
    {
        paint_function(
            canvas,
            &shading.func_grid,
            *domain,
            *grid_w,
            *grid_h,
            &inv,
            inv_matrix,
            clip,
            global_alpha,
            blend,
        );
        return;
    }
    let (x0, y0, x1, y1) = clip_bounds(clip, canvas.width, canvas.height);
    for py in y0..y1 {
        for px in x0..x1 {
            let cov = match clip {
                Some(c) => c.at(px, py),
                None => 1.0,
            };
            if cov <= 0.0 {
                continue;
            }
            let (sx, sy) = inv.apply(px as f64 + 0.5, py as f64 + 0.5);
            let (t, paint) = shading_param(&shading.kind, sx, sy, shading.extend);
            if !paint {
                continue;
            }
            let color = shading.color_at(t);
            canvas.blend_mode(px, py, color, cov * global_alpha, blend);
        }
    }
}

/// Paint a function-based (type 1) shading. For each device pixel admitted by
/// `clip`, map it back into the shading's target space (`dev_inv`), then into the
/// function's domain space (`inv_matrix` = inverse of `/Matrix`). Pixels whose
/// domain point lies inside `domain` are coloured from the pre-sampled `grid`
/// (`grid_w × grid_h`, row-major) and blended; points outside the domain are
/// left untouched. The grid lookup is nearest-cell — a cheap, deterministic
/// stand-in for re-evaluating the `/Function` per pixel.
#[allow(clippy::too_many_arguments)]
fn paint_function(
    canvas: &mut Canvas,
    grid: &[[u8; 3]],
    domain: [f64; 4],
    grid_w: usize,
    grid_h: usize,
    dev_inv: &Matrix,
    inv_matrix: &Matrix,
    clip: Option<&ClipMask>,
    global_alpha: f64,
    blend: BlendMode,
) {
    let [dx0, dx1, dy0, dy1] = domain;
    let span_x = dx1 - dx0;
    let span_y = dy1 - dy0;
    if grid_w == 0 || grid_h == 0 || grid.len() < grid_w * grid_h {
        return;
    }
    let (x0, y0, x1, y1) = clip_bounds(clip, canvas.width, canvas.height);
    for py in y0..y1 {
        for px in x0..x1 {
            let cov = match clip {
                Some(c) => c.at(px, py),
                None => 1.0,
            };
            if cov <= 0.0 {
                continue;
            }
            // Device → shading-target space → domain space.
            let (sx, sy) = dev_inv.apply(px as f64 + 0.5, py as f64 + 0.5);
            let (u, v) = inv_matrix.apply(sx, sy);
            // Reject points outside the (possibly reversed) domain rectangle.
            if u < dx0.min(dx1) || u > dx0.max(dx1) || v < dy0.min(dy1) || v > dy0.max(dy1) {
                continue;
            }
            // Map the domain point to a nearest grid cell.
            let fx = if span_x.abs() < 1e-12 {
                0.0
            } else {
                (u - dx0) / span_x
            };
            let fy = if span_y.abs() < 1e-12 {
                0.0
            } else {
                (v - dy0) / span_y
            };
            let gx =
                ((fx * (grid_w - 1) as f64).round() as i64).clamp(0, grid_w as i64 - 1) as usize;
            let gy =
                ((fy * (grid_h - 1) as f64).round() as i64).clamp(0, grid_h as i64 - 1) as usize;
            let color = grid[gy * grid_w + gx];
            canvas.blend_mode(px, py, color, cov * global_alpha, blend);
        }
    }
}

/// Paint a mesh shading: forward-map every Gouraud triangle from shading space to
/// device pixels and fill it with barycentric-interpolated vertex colours, honouring
/// the clip coverage and global/blend compositing. Triangles are taken three vertices
/// at a time (Coons/tensor patches have already been tessellated by the parser).
fn paint_mesh(
    canvas: &mut Canvas,
    triangles: &[MeshVertex],
    to_device: &Matrix,
    clip: Option<&ClipMask>,
    global_alpha: f64,
    blend: BlendMode,
) {
    for tri in triangles.chunks_exact(3) {
        // Map the three vertices into device space; their colours travel unchanged.
        let p: [(f64, f64); 3] = [
            to_device.apply(tri[0].x, tri[0].y),
            to_device.apply(tri[1].x, tri[1].y),
            to_device.apply(tri[2].x, tri[2].y),
        ];
        fill_gouraud_triangle(canvas, &p, tri, clip, global_alpha, blend);
    }
}

/// Fill one device-space triangle `p[0..3]` (with the matching `verts` colours)
/// using barycentric interpolation. Pixels whose centre lies inside the triangle
/// are blended with the interpolated colour scaled by the clip coverage. A
/// degenerate (zero-area) triangle paints nothing.
fn fill_gouraud_triangle(
    canvas: &mut Canvas,
    p: &[(f64, f64); 3],
    verts: &[MeshVertex],
    clip: Option<&ClipMask>,
    global_alpha: f64,
    blend: BlendMode,
) {
    // Signed area ×2 (the barycentric denominator). Near-zero ⇒ no fill.
    let (ax, ay) = p[0];
    let (bx, by) = p[1];
    let (cx, cy) = p[2];
    let denom = (by - cy) * (ax - cx) + (cx - bx) * (ay - cy);
    if denom.abs() < 1e-9 {
        return;
    }
    let inv_denom = 1.0 / denom;
    // Device-pixel bounding box of the triangle, clamped to the canvas.
    let min_x = ax.min(bx).min(cx).floor().max(0.0) as i32;
    let max_x = ax.max(bx).max(cx).ceil().min(canvas.width as f64) as i32;
    let min_y = ay.min(by).min(cy).floor().max(0.0) as i32;
    let max_y = ay.max(by).max(cy).ceil().min(canvas.height as f64) as i32;
    for py in min_y..max_y {
        for px in min_x..max_x {
            let cov = match clip {
                Some(c) => c.at(px, py),
                None => 1.0,
            };
            if cov <= 0.0 {
                continue;
            }
            let sx = px as f64 + 0.5;
            let sy = py as f64 + 0.5;
            // Barycentric weights of the pixel centre w.r.t. the triangle.
            let w0 = ((by - cy) * (sx - cx) + (cx - bx) * (sy - cy)) * inv_denom;
            let w1 = ((cy - ay) * (sx - cx) + (ax - cx) * (sy - cy)) * inv_denom;
            let w2 = 1.0 - w0 - w1;
            // A small epsilon admits edge/shared-vertex pixels so neighbouring
            // triangles tile without leaving background-coloured seams.
            const EPS: f64 = -1e-6;
            if w0 < EPS || w1 < EPS || w2 < EPS {
                continue;
            }
            let lerp = |i: usize| {
                w0 * verts[0].color[i] as f64
                    + w1 * verts[1].color[i] as f64
                    + w2 * verts[2].color[i] as f64
            };
            let color = [
                lerp(0).round().clamp(0.0, 255.0) as u8,
                lerp(1).round().clamp(0.0, 255.0) as u8,
                lerp(2).round().clamp(0.0, 255.0) as u8,
            ];
            canvas.blend_mode(px, py, color, cov * global_alpha, blend);
        }
    }
}

/// Paint the current fill or stroke with a `/Pattern` colour: build the matching
/// coverage mask, intersect with the active clip, and either paint a shading
/// pattern (PatternType 2) or repeat a tiling pattern (PatternType 1) through it.
/// Falls back to nothing if the pattern can't be resolved.
#[allow(clippy::too_many_arguments)]
fn paint_pattern_fill(
    canvas: &mut Canvas,
    subpaths: &[Vec<(f64, f64)>],
    even_odd: bool,
    stroke: bool,
    name: &[u8],
    state: &GState,
    base: &Matrix,
    global_alpha: f64,
    ctx: &dyn ResourceCtx,
    depth: usize,
    skip_text: bool,
) {
    let path_mask = if stroke {
        let lw = device_scale(&state.ctm, base) * state.line_width;
        ClipMask::from_edges(
            canvas.width,
            canvas.height,
            &stroke_edges(
                subpaths,
                lw,
                &state.dash,
                state.dash_phase,
                state.line_cap,
                state.line_join,
                state.miter_limit,
            ),
            false,
        )
    } else {
        ClipMask::from_edges(
            canvas.width,
            canvas.height,
            &subpath_edges(subpaths),
            even_odd,
        )
    };
    let clip = match state.paint_clip() {
        Some(active) => active.intersect(&path_mask),
        None => path_mask,
    };

    paint_pattern_coverage(
        canvas,
        &clip,
        stroke,
        name,
        state,
        base,
        global_alpha,
        ctx,
        depth,
        skip_text,
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_pattern_coverage(
    canvas: &mut Canvas,
    clip: &ClipMask,
    stroke: bool,
    name: &[u8],
    state: &GState,
    base: &Matrix,
    global_alpha: f64,
    ctx: &dyn ResourceCtx,
    depth: usize,
    skip_text: bool,
) {
    let alpha = if stroke {
        global_alpha * state.stroke_alpha
    } else {
        global_alpha * state.fill_alpha
    };
    if let Some(mut shading) = ctx.pattern_shading(name) {
        // The pattern's matrix (already in `to_device` relative to the page base)
        // composes with `base`: shading space → page user space → device.
        shading.to_device = shading.to_device.then(base);
        paint_shading(canvas, &shading, Some(clip), alpha, state.blend);
        return;
    }
    if depth < crate::content::MAX_FORM_DEPTH {
        if let Some(form) = ctx.tiling_pattern(name) {
            const MAX_TILES: usize = 65_536;
            let x_step = form.x_step.abs();
            let y_step = form.y_step.abs();
            if x_step < 1e-9 || y_step < 1e-9 {
                return;
            }
            let form_ctm = form.matrix;
            let form_base = form_ctm.then(base);
            let Some(inverse) = invert(&form_base) else {
                return;
            };
            let corners = [
                (0.0, 0.0),
                (canvas.width as f64, 0.0),
                (canvas.width as f64, canvas.height as f64),
                (0.0, canvas.height as f64),
            ]
            .map(|(x, y)| inverse.apply(x, y));
            let (mut min_x, mut max_x) = (f64::INFINITY, f64::NEG_INFINITY);
            let (mut min_y, mut max_y) = (f64::INFINITY, f64::NEG_INFINITY);
            for (x, y) in corners {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
            let first_x = (min_x / x_step).floor() as i64 - 1;
            let last_x = (max_x / x_step).ceil() as i64 + 1;
            let first_y = (min_y / y_step).floor() as i64 - 1;
            let last_y = (max_y / y_step).ceil() as i64 + 1;
            let count_x = (last_x - first_x + 1).max(0) as usize;
            let count_y = (last_y - first_y + 1).max(0) as usize;
            if count_x == 0 || count_y == 0 || count_x > MAX_TILES / count_y {
                return;
            }

            let mut content = form.content.clone();
            if form.uncoloured {
                let f = state.fill.map(|c| c as f64 / 255.0);
                let s = state.stroke.map(|c| c as f64 / 255.0);
                let mut based = format!(
                    "{:.6} {:.6} {:.6} rg\n{:.6} {:.6} {:.6} RG\n",
                    f[0], f[1], f[2], s[0], s[1], s[2]
                )
                .into_bytes();
                based.extend_from_slice(&content);
                content = based;
            }
            for iy in first_y..=last_y {
                for ix in first_x..=last_x {
                    let translation =
                        Matrix::new(1.0, 0.0, 0.0, 1.0, ix as f64 * x_step, iy as f64 * y_step);
                    let tile_ctm = translation.then(&form_ctm);
                    let tile_base = tile_ctm.then(base);
                    let [x0, y0, x1, y1] = form.bbox;
                    let bbox_corners = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
                        .map(|(x, y)| device(&tile_ctm, base, x, y));
                    let bbox_edges: Vec<Edge> = (0..4)
                        .map(|i| {
                            let (ax, ay) = bbox_corners[i];
                            let (bx, by) = bbox_corners[(i + 1) % 4];
                            Edge {
                                x0: ax,
                                y0: ay,
                                x1: bx,
                                y1: by,
                            }
                        })
                        .collect();
                    let bbox_mask =
                        ClipMask::from_edges(canvas.width, canvas.height, &bbox_edges, false);
                    let tile_clip = clip.intersect(&bbox_mask);
                    let mut tile_state = GState::new(Matrix::IDENTITY);
                    tile_state.blend = state.blend;
                    tile_state.clip = Some(tile_clip.clone());
                    render_content_inherited_into_ctx(
                        canvas,
                        &content,
                        tile_base,
                        &form.fonts,
                        &form.images,
                        alpha,
                        form.ctx.as_ref(),
                        depth + 1,
                        None,
                        skip_text,
                        &[],
                        Some(&tile_state),
                    );
                }
            }
        }
    }
}

fn device(ctm: &Matrix, base: &Matrix, x: f64, y: f64) -> (f64, f64) {
    let (ux, uy) = ctm.apply(x, y);
    base.apply(ux, uy)
}

/// Approximate device-space length of a unit user-space vector, for line width.
fn device_scale(ctm: &Matrix, base: &Matrix) -> f64 {
    let o = device(ctm, base, 0.0, 0.0);
    let p = device(ctm, base, 1.0, 0.0);
    let q = device(ctm, base, 0.0, 1.0);
    let sx = ((p.0 - o.0).powi(2) + (p.1 - o.1).powi(2)).sqrt();
    let sy = ((q.0 - o.0).powi(2) + (q.1 - o.1).powi(2)).sqrt();
    (sx + sy) / 2.0
}

type Pt = (f64, f64);
/// The three control points of a cubic (`P1`, `P2`, `P3`), each present or not.
type Cubic = (Option<Pt>, Option<Pt>, Option<Pt>);

fn bezier_control_points(operator: &[u8], n: &[f64], cur: Pt) -> Cubic {
    match operator {
        b"c" if n.len() == 6 => (Some((n[0], n[1])), Some((n[2], n[3])), Some((n[4], n[5]))),
        // v: first control point = current point.
        b"v" if n.len() == 4 => (Some(cur), Some((n[0], n[1])), Some((n[2], n[3]))),
        // y: second control point = end point.
        b"y" if n.len() == 4 => (Some((n[0], n[1])), Some((n[2], n[3])), Some((n[2], n[3]))),
        _ => (None, None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Page user space → device for a 200pt-tall page at scale 1 (y-flip).
    fn base() -> Matrix {
        Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 200.0)
    }

    #[test]
    fn cmyk_to_rgb_clamps_out_of_range_components() {
        // In-range values are unchanged.
        assert_eq!(cmyk_to_rgb(0.0, 0.0, 0.0, 0.0), [255, 255, 255]);
        assert_eq!(cmyk_to_rgb(1.0, 1.0, 1.0, 1.0), [0, 0, 0]);
        assert_eq!(cmyk_to_rgb(0.5, 0.0, 0.0, 0.0), [128, 255, 255]);
        // Out-of-range components saturate instead of wrapping through the
        // `as u8` cast: c = 1.5 → 0 (not -127.5 → 129), k = -0.5 → 0.
        assert_eq!(cmyk_to_rgb(1.5, 0.0, 0.0, 0.0), [0, 255, 255]);
        assert_eq!(cmyk_to_rgb(0.0, 0.0, 0.0, -0.5), [255, 255, 255]);
        assert_eq!(cmyk_to_rgb(-1.0, 2.0, 0.5, 0.5), [128, 0, 64]);
    }

    #[test]
    fn radial_shading_param_uses_correct_quadratic_sign() {
        // Radial shading from circle (0,0,r=0) to (10,0,r=10): the point (5,0)
        // lies on the interpolated circle at s = 1/4 (centre (2.5,0), radius
        // 2.5). The quadratic's linear coefficient is
        // 2·(px·cdx + py·cdy − r0·dr); with the wrong sign the only root is
        // s = −1/4, which `extended` rejects, so the pixel would not paint at all.
        let kind = ShadingKind::Radial {
            x0: 0.0,
            y0: 0.0,
            r0: 0.0,
            x1: 10.0,
            y1: 0.0,
            r1: 10.0,
        };
        let (t, paint) = shading_param(&kind, 5.0, 0.0, [false, false]);
        assert!(paint, "point on the s=1/4 circle must paint");
        assert!((t - 0.25).abs() < 1e-9, "expected t=0.25, got {t}");
        // The start circle itself (s=0) and the end circle (s=1) also paint.
        // (10,0) is the final centre, not the final circle: it lies on the
        // s=1/2 circle (centre (5,0), radius 5). The s=1 circle passes
        // through (20,0) (distance 10 from the final centre (10,0)).
        assert_eq!(shading_param(&kind, 0.0, 0.0, [false, false]), (0.0, true));
        assert_eq!(shading_param(&kind, 10.0, 0.0, [false, false]), (0.5, true));
        assert_eq!(shading_param(&kind, 20.0, 0.0, [false, false]), (1.0, true));
        // A point on the s=1/2 circle (centre (5,0), radius 5) paints at t=1/2.
        let (t, paint) = shading_param(&kind, 5.0, 5.0, [false, false]);
        assert!(paint && (t - 0.5).abs() < 1e-9, "expected t=0.5, got {t}");
    }

    #[test]
    fn fills_a_red_rectangle_from_content() {
        // User-space rect (50,50)-(150,130) → device rows 70..150, cols 50..150.
        let canvas = render_content(
            b"1 0 0 rg 50 50 100 80 re f",
            200,
            200,
            base(),
            &RenderFonts::new(),
            &RenderImages::new(),
        );
        let idx = (110 * 200 + 100) * 4;
        assert_eq!(
            &canvas.pixels[idx..idx + 3],
            &[255, 0, 0],
            "interior is red"
        );
        assert_eq!(&canvas.pixels[0..3], &[255, 255, 255], "corner stays white");
    }

    #[test]
    fn stroked_closed_paths_paint_all_four_edges() {
        let cases: &[(&[u8], &str)] = &[
            (b"0 0 1 RG 5 w 40 120 120 60 re S", "rectangle"),
            (
                b"0 0 1 RG 5 w 40 120 m 160 120 l 160 180 l 40 180 l h S",
                "closepath then stroke",
            ),
            (
                b"0 0 1 RG 5 w 40 120 m 160 120 l 160 180 l 40 180 l s",
                "close and stroke",
            ),
            (
                b"0 0 1 RG 0.5 0.5 0.8 rg 5 w 40 120 m 160 120 l 160 180 l 40 180 l b",
                "close fill and stroke",
            ),
        ];
        for &(content, name) in cases {
            let canvas = render_content(
                content,
                200,
                200,
                base(),
                &RenderFonts::new(),
                &RenderImages::new(),
            );
            let at = |x: usize, y: usize| {
                let i = (y * 200 + x) * 4;
                [canvas.pixels[i], canvas.pixels[i + 1], canvas.pixels[i + 2]]
            };
            assert_eq!(at(100, 80), [0, 0, 255], "{name}: bottom edge");
            assert_eq!(at(160, 50), [0, 0, 255], "{name}: right edge");
            assert_eq!(at(100, 20), [0, 0, 255], "{name}: top edge");
            assert_eq!(at(40, 50), [0, 0, 255], "{name}: closing edge");
        }
    }

    #[test]
    fn zero_length_round_dashes_paint_dots() {
        let edges = stroke_edges(
            &[vec![(20.0, 100.0), (65.0, 100.0)]],
            4.0,
            &[0.0, 15.0],
            0.0,
            1,
            0,
            10.0,
        );
        assert_eq!(edges.len(), 3 * 16, "three round dots");
        let canvas = render_content(
            b"1 0 0 RG 4 w 1 J [0 15] 0 d 20 100 m 65 100 l S",
            200,
            200,
            base(),
            &RenderFonts::new(),
            &RenderImages::new(),
        );
        let at = |x: usize| {
            let i = (100 * 200 + x) * 4;
            [canvas.pixels[i], canvas.pixels[i + 1], canvas.pixels[i + 2]]
        };
        for x in [20, 35, 50] {
            assert_eq!(at(x), [255, 0, 0], "missing round dot at x={x}");
        }
        assert_eq!(at(27), [255, 255, 255], "gap between dots stays white");
        assert_eq!(at(65), [255, 255, 255], "path endpoint stays white");
    }

    #[test]
    fn positive_dash_phase_does_not_emit_leading_zero_length_dot() {
        let canvas = render_content(
            b"1 0 0 RG 4 w 1 J [0 15] 0.000000001 d 20 100 m 65 100 l S",
            200,
            200,
            base(),
            &RenderFonts::new(),
            &RenderImages::new(),
        );
        let i = (100 * 200 + 20) * 4;
        assert_eq!(
            &canvas.pixels[i..i + 3],
            &[255, 255, 255],
            "a positive phase starts after the zero-length dash"
        );
    }

    #[test]
    fn positive_dash_phase_survives_later_segment_boundaries() {
        let canvas = render_content(
            b"1 0 0 RG 4 w 1 J [0 15] 0.0000000001 d 20 100 m 35 100 l 50 100 l S",
            200,
            200,
            base(),
            &RenderFonts::new(),
            &RenderImages::new(),
        );
        let i = (100 * 200 + 35) * 4;
        assert_eq!(
            &canvas.pixels[i..i + 3],
            &[255, 255, 255],
            "roundoff tolerance must not erase the user's positive phase"
        );
    }

    #[test]
    fn nonzero_dashes_continue_across_segment_boundaries() {
        let edges = stroke_edges(
            &[vec![(0.0, 0.0), (3.0, 0.0), (5.0, 0.0), (8.0, 0.0)]],
            2.0,
            &[3.0, 2.0],
            0.0,
            0,
            0,
            10.0,
        );
        assert_eq!(edges.len(), 2 * 4, "two ordinary dash quads");
    }

    #[test]
    fn zero_length_round_dashes_survive_accumulated_phase_roundoff() {
        let edges = stroke_edges(
            &[vec![
                (0.0, 0.0),
                (0.1, 0.0),
                (0.2, 0.0),
                (0.30000000000000004, 0.0),
                (0.4, 0.0),
            ]],
            1.0,
            &[0.0, 0.3],
            0.0,
            1,
            0,
            10.0,
        );
        assert_eq!(edges.len(), 2 * 16, "dots at both cycle boundaries");
    }

    #[test]
    fn construction_after_closepath_starts_a_new_subpath() {
        let render = |content: &[u8]| {
            render_content(
                content,
                200,
                240,
                Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 240.0),
                &RenderFonts::new(),
                &RenderImages::new(),
            )
            .pixels
        };
        let cases: &[(&[u8], &[u8], &str)] = &[
            (
                b"5 w [10 10] 0 d 0 0 m 100 0 l 100 100 l h 50 200 l S",
                b"5 w [10 10] 0 d 0 0 m 100 0 l 100 100 l h 0 0 m 50 200 l S",
                "closepath",
            ),
            (
                b"5 w [10 10] 0 d 40 40 60 60 re 20 150 l S",
                b"5 w [10 10] 0 d 40 40 60 60 re 40 40 m 20 150 l S",
                "rectangle",
            ),
        ];
        for &(actual, equivalent, name) in cases {
            assert!(
                render(actual) == render(equivalent),
                "{name}: the next construction must restart caps and dash phase"
            );
        }
    }

    #[test]
    fn blits_an_image_over_the_unit_square() {
        // 2×2 image: red, green (top) / blue, white (bottom).
        let image = RenderImage {
            width: 2,
            height: 2,
            rgba: vec![
                255, 0, 0, 255, 0, 255, 0, 255, // top row
                0, 0, 255, 255, 255, 255, 255, 255, // bottom row
            ],
            stencil: false,
        };
        let mut images = RenderImages::new();
        images.insert(b"Im0".to_vec(), image);
        // Scale the unit square to a 100×100 box at the origin, then draw it.
        let canvas = render_content(
            b"100 0 0 100 0 0 cm /Im0 Do",
            100,
            100,
            Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 100.0),
            &RenderFonts::new(),
            &images,
        );
        let at = |x: usize, y: usize| {
            let i = (y * 100 + x) * 4;
            [canvas.pixels[i], canvas.pixels[i + 1], canvas.pixels[i + 2]]
        };
        assert_eq!(at(10, 10), [255, 0, 0], "top-left texel is red");
        assert_eq!(at(90, 90), [255, 255, 255], "bottom-right texel is white");
        assert_eq!(at(90, 10), [0, 255, 0], "top-right texel is green");
    }

    #[test]
    fn stencil_image_paints_fill_colour_through_alpha() {
        // A 2×2 stencil (`stencil: true`): top-left opaque (alpha 255), the rest
        // transparent (alpha 0). The RGB samples are placeholders — the painted
        // pixel must take the *current fill colour* (set blue via `rg`), and the
        // transparent pixels must stay white paper.
        let image = RenderImage {
            width: 2,
            height: 2,
            rgba: vec![
                0, 0, 0, 255, 0, 0, 0, 0, // top row: paint, skip
                0, 0, 0, 0, 0, 0, 0, 0, // bottom row: skip, skip
            ],
            stencil: true,
        };
        let mut images = RenderImages::new();
        images.insert(b"Im0".to_vec(), image);
        let canvas = render_content(
            b"0 0 1 rg 100 0 0 100 0 0 cm /Im0 Do",
            100,
            100,
            Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 100.0),
            &RenderFonts::new(),
            &images,
        );
        let at = |x: usize, y: usize| {
            let i = (y * 100 + x) * 4;
            [canvas.pixels[i], canvas.pixels[i + 1], canvas.pixels[i + 2]]
        };
        assert_eq!(
            at(25, 25),
            [0, 0, 255],
            "painted stencil pixel is the fill blue"
        );
        assert_eq!(
            at(75, 25),
            [255, 255, 255],
            "transparent stencil pixel stays white"
        );
        assert_eq!(
            at(75, 75),
            [255, 255, 255],
            "transparent stencil pixel stays white"
        );
    }

    #[test]
    fn cmyk_and_gray_fills() {
        // Pure cyan via k, then a mid-gray box.
        let canvas = render_content(
            b"1 0 0 0 k 10 10 40 40 re f 0.5 g 100 100 40 40 re f",
            200,
            200,
            base(),
            &RenderFonts::new(),
            &RenderImages::new(),
        );
        let cyan = ((200 - 30) * 200 + 30) * 4; // inside first box
        assert_eq!(&canvas.pixels[cyan..cyan + 3], &[0, 255, 255]);
        let g = ((200 - 120) * 200 + 120) * 4;
        assert_eq!(canvas.pixels[g], 128);
    }

    struct AlphaShadingCtx;

    impl ResourceCtx for AlphaShadingCtx {
        fn form_xobject(&self, _name: &[u8]) -> Option<FormXObject<'_>> {
            None
        }
        fn shading(&self, _name: &[u8]) -> Option<Shading> {
            Some(Shading {
                kind: ShadingKind::Axial {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 100.0,
                    y1: 0.0,
                },
                ramp: vec![[255, 0, 0]],
                func_grid: Vec::new(),
                extend: [true, true],
                to_device: Matrix::IDENTITY,
            })
        }
        fn pattern_shading(&self, _name: &[u8]) -> Option<Shading> {
            None
        }
        fn tiling_pattern(&self, _name: &[u8]) -> Option<FormXObject<'_>> {
            None
        }
        fn ext_gstate(&self, _name: &[u8]) -> Option<ExtGStateParams> {
            Some(ExtGStateParams {
                fill_alpha: Some(0.5),
                ..ExtGStateParams::default()
            })
        }
        fn resolve_color(&self, _name: &[u8], _comps: &[f64]) -> Option<[u8; 3]> {
            None
        }
    }

    struct PartialGStateCtx;

    impl ResourceCtx for PartialGStateCtx {
        fn form_xobject(&self, _name: &[u8]) -> Option<FormXObject<'_>> {
            None
        }
        fn shading(&self, _name: &[u8]) -> Option<Shading> {
            None
        }
        fn pattern_shading(&self, _name: &[u8]) -> Option<Shading> {
            None
        }
        fn tiling_pattern(&self, _name: &[u8]) -> Option<FormXObject<'_>> {
            None
        }
        fn ext_gstate(&self, name: &[u8]) -> Option<ExtGStateParams> {
            let params = match name {
                b"Blend" => ExtGStateParams {
                    blend: Some(BlendMode::Multiply),
                    ..ExtGStateParams::default()
                },
                b"Alpha" => ExtGStateParams {
                    fill_alpha: Some(0.5),
                    ..ExtGStateParams::default()
                },
                b"Mask" => ExtGStateParams {
                    soft_mask: Some(Some(ClipMask {
                        width: 100,
                        height: 100,
                        cover: vec![0.5; 10_000],
                    })),
                    ..ExtGStateParams::default()
                },
                b"Opaque" => ExtGStateParams::default(),
                b"ClearMask" => ExtGStateParams {
                    soft_mask: Some(None),
                    ..ExtGStateParams::default()
                },
                _ => return None,
            };
            Some(params)
        }
        fn resolve_color(&self, _name: &[u8], _comps: &[f64]) -> Option<[u8; 3]> {
            None
        }
    }

    fn render_partial_gstates(content: &[u8]) -> Canvas {
        let mut canvas = Canvas::new(100, 100);
        render_content_into_ctx(
            &mut canvas,
            content,
            Matrix::IDENTITY,
            &RenderFonts::new(),
            &RenderImages::new(),
            1.0,
            &PartialGStateCtx,
            0,
            None,
            false,
            &[],
        );
        canvas
    }

    #[test]
    fn ext_gstate_preserves_blend_when_bm_is_absent() {
        let canvas = render_partial_gstates(
            b"1 0 0 rg 0 0 100 100 re f /Blend gs /Alpha gs 0 0 1 rg 0 0 100 100 re f",
        );
        assert_eq!(px(&canvas, 50, 50), [128, 0, 0]);
    }

    #[test]
    fn ext_gstate_preserves_soft_mask_when_smask_is_absent() {
        let canvas = render_partial_gstates(b"/Mask gs /Opaque gs 1 0 0 rg 0 0 100 100 re f");
        assert_eq!(px(&canvas, 50, 50), [255, 128, 128]);
    }

    #[test]
    fn ext_gstate_explicit_none_clears_soft_mask() {
        let canvas = render_partial_gstates(b"/Mask gs /ClearMask gs 1 0 0 rg 0 0 100 100 re f");
        assert_eq!(px(&canvas, 50, 50), [255, 0, 0]);
    }

    #[test]
    fn shading_operator_honours_non_stroking_alpha() {
        let mut canvas = Canvas::new(100, 100);
        render_content_into_ctx(
            &mut canvas,
            b"/GS0 gs /Sh0 sh",
            Matrix::IDENTITY,
            &RenderFonts::new(),
            &RenderImages::new(),
            1.0,
            &AlphaShadingCtx,
            0,
            None,
            false,
            &[],
        );
        let i = (50 * 100 + 50) * 4;
        assert_eq!(canvas.pixels[i], 255);
        assert!(
            (127..=128).contains(&canvas.pixels[i + 1]),
            "50% red over white must blend to 127/128, got {}",
            canvas.pixels[i + 1]
        );
        assert_eq!(canvas.pixels[i + 1], canvas.pixels[i + 2]);
    }

    fn bundled_outline_fonts() -> RenderFonts {
        let face =
            crate::font::bundled::bundled_program_for_base14(crate::font::bundled::Base14::Sans)
                .unwrap()
                .clone();
        let mut fonts = RenderFonts::new();
        fonts.insert(
            b"F1".to_vec(),
            RenderFont {
                program: Some(GlyphSource::TrueType(face)),
                decoder: TextDecoder::default(),
                two_byte: false,
                code_to_cid: None,
                code_to_gid: None,
                cid_to_gid: None,
                type3: None,
            },
        );
        fonts
    }

    #[test]
    fn text_rise_survives_a_new_text_object() {
        let fonts = bundled_outline_fonts();
        let render = |content: &[u8]| {
            render_content(
                content,
                160,
                160,
                Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 160.0),
                &fonts,
                &RenderImages::new(),
            )
            .pixels
        };
        let persistent = render(b"BT /F1 40 Tf 20 Ts ET BT 1 0 0 1 20 60 Tm (A) Tj ET");
        let explicit = render(b"BT /F1 40 Tf 20 Ts ET BT 1 0 0 1 20 60 Tm 20 Ts (A) Tj ET");
        let without_rise = render(b"BT /F1 40 Tf 20 Ts ET BT 1 0 0 1 20 60 Tm 0 Ts (A) Tj ET");
        let restored = render(b"q 20 Ts Q BT /F1 40 Tf 1 0 0 1 20 60 Tm (A) Tj ET");
        assert!(
            persistent == explicit,
            "BT must preserve Ts, exactly like reapplying the same rise"
        );
        assert!(
            persistent != without_rise,
            "the test must distinguish raised text"
        );
        assert!(
            restored == without_rise,
            "Q must restore the text rise saved by q"
        );
    }

    #[test]
    fn text_state_is_restored_by_q() {
        let fonts = bundled_outline_fonts();
        let render = |content: &[u8]| {
            render_content(
                content,
                160,
                160,
                Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 160.0),
                &fonts,
                &RenderImages::new(),
            )
            .pixels
        };
        let base_aa = render(b"BT /F1 40 Tf 1 0 0 1 20 60 Tm (AA) Tj ET");
        let spacing_cases: &[(&[u8], &str)] = &[
            (b"q 5 Tc Q BT /F1 40 Tf 1 0 0 1 20 60 Tm (AA) Tj ET", "Tc"),
            (b"q 50 Tz Q BT /F1 40 Tf 1 0 0 1 20 60 Tm (AA) Tj ET", "Tz"),
        ];
        for &(content, name) in spacing_cases {
            assert!(render(content) == base_aa, "Q must restore {name}");
        }
        let base_space = render(b"BT /F1 40 Tf 1 0 0 1 20 60 Tm (A A) Tj ET");
        assert!(
            render(b"q 10 Tw Q BT /F1 40 Tf 1 0 0 1 20 60 Tm (A A) Tj ET") == base_space,
            "Q must restore Tw"
        );
        let base_a = render(b"BT /F1 40 Tf 1 0 0 1 20 60 Tm (A) Tj ET");
        assert!(
            render(b"BT /F1 40 Tf ET q /F1 10 Tf Q BT 1 0 0 1 20 60 Tm (A) Tj ET") == base_a,
            "Q must restore font size"
        );
        let base_star = render(b"BT /F1 20 Tf 1 0 0 1 20 100 Tm (A) Tj T* (B) Tj ET");
        assert!(
            render(b"q 30 TL Q BT /F1 20 Tf 1 0 0 1 20 100 Tm (A) Tj T* (B) Tj ET") == base_star,
            "Q must restore TL"
        );
        assert!(
            render(b"q 5 Tc BT /F1 40 Tf 1 0 0 1 20 60 Tm (AA) Tj ET Q") != base_aa,
            "the test must distinguish spacing applied inside q/Q"
        );
    }

    #[test]
    fn font_reference_is_restored_by_q() {
        let mut fonts = bundled_outline_fonts();
        let mut char_procs = BTreeMap::new();
        char_procs.insert(65, b"1 0 0 rg 0 0 1000 1000 re f".to_vec());
        fonts.insert(
            b"F2".to_vec(),
            RenderFont {
                program: None,
                decoder: TextDecoder::default(),
                two_byte: false,
                code_to_cid: None,
                code_to_gid: None,
                cid_to_gid: None,
                type3: Some(Type3Glyphs {
                    font_matrix: [0.001, 0.0, 0.0, 0.001, 0.0, 0.0],
                    char_procs,
                    fonts: RenderFonts::new(),
                    images: RenderImages::new(),
                }),
            },
        );
        let render = |content: &[u8]| {
            render_content(
                content,
                160,
                160,
                Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 160.0),
                &fonts,
                &RenderImages::new(),
            )
            .pixels
        };
        let restored = render(b"BT /F1 40 Tf ET q /F2 40 Tf Q BT 1 0 0 1 20 60 Tm (A) Tj ET");
        let expected = render(b"BT /F1 40 Tf 1 0 0 1 20 60 Tm (A) Tj ET");
        assert!(
            restored == expected,
            "Q must restore the font reference, not leave the Type3 substitute active"
        );
    }

    #[test]
    fn type3_text_honours_text_rise() {
        let mut char_procs = BTreeMap::new();
        char_procs.insert(65, b"1 0 0 rg 0 0 1000 1000 re f".to_vec());
        let mut fonts = RenderFonts::new();
        fonts.insert(
            b"F1".to_vec(),
            RenderFont {
                program: None,
                decoder: TextDecoder::default(),
                two_byte: false,
                code_to_cid: None,
                code_to_gid: None,
                cid_to_gid: None,
                type3: Some(Type3Glyphs {
                    font_matrix: [0.001, 0.0, 0.0, 0.001, 0.0, 0.0],
                    char_procs,
                    fonts: RenderFonts::new(),
                    images: RenderImages::new(),
                }),
            },
        );
        let render = |content: &[u8]| {
            render_content(
                content,
                160,
                160,
                Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 160.0),
                &fonts,
                &RenderImages::new(),
            )
            .pixels
        };
        let raised = render(b"BT /F1 40 Tf 1 0 0 1 20 60 Tm 20 Ts (A) Tj ET");
        let translated = render(b"BT /F1 40 Tf 1 0 0 1 20 80 Tm 0 Ts (A) Tj ET");
        let baseline = render(b"BT /F1 40 Tf 1 0 0 1 20 60 Tm 0 Ts (A) Tj ET");
        assert!(
            raised == translated,
            "Type3 Ts must equal the same translation in the text matrix"
        );
        assert!(
            raised != baseline,
            "the test must distinguish raised Type3 text"
        );
    }

    // ── text rendering mode (Tr, ISO 32000-1 §9.3.6) ──

    /// Render `content` with `fonts` on a 160×160 page at scale 1 (y-flip), the
    /// same device the neighbouring text-state tests use.
    fn render_tr(content: &[u8], fonts: &RenderFonts) -> Canvas {
        render_content(
            content,
            160,
            160,
            Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 160.0),
            fonts,
            &RenderImages::new(),
        )
    }

    /// True when every pixel is still the white paper background (no ink at all).
    fn is_blank(canvas: &Canvas) -> bool {
        canvas
            .pixels
            .chunks(4)
            .all(|p| p[0] == 255 && p[1] == 255 && p[2] == 255)
    }

    /// `(min_x, min_y, max_x, max_y)` of the non-white pixels, or `None` if blank.
    fn ink_bbox(canvas: &Canvas) -> Option<(i32, i32, i32, i32)> {
        let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
        let mut any = false;
        for y in 0..canvas.height as i32 {
            for x in 0..canvas.width as i32 {
                let i = ((y as usize) * canvas.width as usize + x as usize) * 4;
                if canvas.pixels[i] != 255
                    || canvas.pixels[i + 1] != 255
                    || canvas.pixels[i + 2] != 255
                {
                    any = true;
                    x0 = x0.min(x);
                    y0 = y0.min(y);
                    x1 = x1.max(x);
                    y1 = y1.max(y);
                }
            }
        }
        any.then_some((x0, y0, x1, y1))
    }

    fn red_ink_bbox(canvas: &Canvas) -> Option<(i32, i32, i32, i32)> {
        let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
        let mut any = false;
        for y in 0..canvas.height as i32 {
            for x in 0..canvas.width as i32 {
                let i = ((y as usize) * canvas.width as usize + x as usize) * 4;
                if canvas.pixels[i] > canvas.pixels[i + 1]
                    && canvas.pixels[i] > canvas.pixels[i + 2]
                    && canvas.pixels[i + 1] == canvas.pixels[i + 2]
                {
                    any = true;
                    x0 = x0.min(x);
                    y0 = y0.min(y);
                    x1 = x1.max(x);
                    y1 = y1.max(y);
                }
            }
        }
        any.then_some((x0, y0, x1, y1))
    }

    #[test]
    fn tr7_clips_at_et_and_q_restores_the_previous_clip() {
        let fonts = bundled_outline_fonts();
        let visible = render_tr(b"BT /F1 40 Tf 1 0 0 1 20 60 Tm 0 Tr (A) Tj ET", &fonts);
        let clipped = render_tr(
            b"BT /F1 40 Tf 1 0 0 1 20 60 Tm 7 Tr (A) Tj ET 1 0 0 rg 0 0 160 160 re f",
            &fonts,
        );
        assert!(!is_blank(&clipped), "the glyph clip must admit ink");
        assert_eq!(
            ink_bbox(&clipped),
            ink_bbox(&visible),
            "the whole-page rectangle must be clipped to the glyph silhouette"
        );
        let restored = render_tr(
            b"q BT /F1 40 Tf 1 0 0 1 20 60 Tm 7 Tr (A) Tj ET Q 1 0 0 rg 0 0 160 160 re f",
            &fonts,
        );
        assert_eq!(
            ink_bbox(&restored),
            Some((0, 0, 159, 159)),
            "Q must restore the unclipped graphics state"
        );
    }

    #[test]
    fn tr4_to_7_accumulate_all_glyph_outlines_until_et() {
        let fonts = bundled_outline_fonts();
        let expected = render_tr(
            b"BT /F1 40 Tf 1 0 0 1 20 60 Tm 7 Tr (A) Tj (B) Tj ET 1 0 0 rg 0 0 160 160 re f",
            &fonts,
        );
        let expected = red_ink_bbox(&expected);
        for mode in [4, 5, 6, 7] {
            let content = format!(
                "BT /F1 40 Tf 1 0 0 1 20 60 Tm {mode} Tr (A) Tj (B) Tj ET 1 0 0 rg 0 0 160 160 re f"
            );
            let clipped = render_tr(content.as_bytes(), &fonts);
            assert_eq!(
                red_ink_bbox(&clipped),
                expected,
                "mode {mode} must clip to the union of both show operators"
            );
        }
    }

    #[test]
    fn skip_text_preserves_text_clipping_for_non_text_paints() {
        let fonts = bundled_outline_fonts();
        let content = b"BT /F1 40 Tf 1 0 0 1 20 60 Tm 7 Tr (A) Tj ET 1 0 0 rg 0 0 160 160 re f";
        let expected = red_ink_bbox(&render_tr(content, &fonts));
        let mut canvas = Canvas::new(160, 160);
        render_content_into_ctx(
            &mut canvas,
            content,
            Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 160.0),
            &fonts,
            &RenderImages::new(),
            1.0,
            &NoResources,
            0,
            None,
            true,
            &[],
        );
        assert_eq!(red_ink_bbox(&canvas), expected);
    }

    #[test]
    fn tr3_invisible_paints_nothing() {
        let fonts = bundled_outline_fonts();
        let invisible = render_tr(b"BT /F1 40 Tf 1 0 0 1 20 60 Tm 3 Tr (ABC) Tj ET", &fonts);
        assert!(
            is_blank(&invisible),
            "Tr 3 must paint no ink (OCR text layer)"
        );
        let visible = render_tr(b"BT /F1 40 Tf 1 0 0 1 20 60 Tm 0 Tr (ABC) Tj ET", &fonts);
        assert!(
            !is_blank(&visible),
            "the test must distinguish visible text"
        );
    }

    #[test]
    fn tr3_invisible_preserves_advance() {
        let fonts = bundled_outline_fonts();
        let inv = render_tr(
            b"BT /F1 40 Tf 1 0 0 1 20 60 Tm 3 Tr (A) Tj 0 Tr (B) Tj ET",
            &fonts,
        );
        let vis = render_tr(b"BT /F1 40 Tf 1 0 0 1 20 60 Tm (AB) Tj ET", &fonts);
        let b_at_start = render_tr(b"BT /F1 40 Tf 1 0 0 1 20 60 Tm (B) Tj ET", &fonts);
        let inv_bb = ink_bbox(&inv).expect("B must still paint after an invisible A");
        let vis_bb = ink_bbox(&vis).unwrap();
        let start_bb = ink_bbox(&b_at_start).unwrap();
        assert_eq!(
            inv_bb.2, vis_bb.2,
            "an invisible A must advance the pen exactly like a visible A"
        );
        assert!(
            inv_bb.0 > start_bb.0,
            "B must be shifted right by A's advance"
        );
        assert!(
            inv_bb.0 > vis_bb.0,
            "the invisible A must leave no ink on the left"
        );
    }

    #[test]
    fn tr1_stroke_only_no_fill() {
        let fonts = bundled_outline_fonts();
        // Fill red, stroke blue, thick line: Tr 1 strokes the outline, never fills.
        let canvas = render_tr(
            b"1 0 0 rg 0 0 1 RG 3 w BT /F1 60 Tf 1 0 0 1 20 40 Tm 1 Tr (O) Tj ET",
            &fonts,
        );
        let has_blue = canvas
            .pixels
            .chunks(4)
            .any(|p| p[0] == 0 && p[1] == 0 && p[2] == 255);
        let has_red = canvas
            .pixels
            .chunks(4)
            .any(|p| p[0] == 255 && p[1] == 0 && p[2] == 0);
        assert!(has_blue, "Tr 1 must stroke the glyph outline");
        assert!(!has_red, "Tr 1 must not fill the glyph");
        assert!(!is_blank(&canvas));
    }

    #[test]
    fn tr2_fill_then_stroke() {
        let fonts = bundled_outline_fonts();
        let canvas = render_tr(
            b"1 0 0 rg 0 0 1 RG 3 w BT /F1 60 Tf 1 0 0 1 20 40 Tm 2 Tr (O) Tj ET",
            &fonts,
        );
        let has_red = canvas
            .pixels
            .chunks(4)
            .any(|p| p[0] == 255 && p[1] == 0 && p[2] == 0);
        let has_blue = canvas
            .pixels
            .chunks(4)
            .any(|p| p[0] == 0 && p[1] == 0 && p[2] == 255);
        assert!(has_red, "Tr 2 must fill the glyph");
        assert!(has_blue, "Tr 2 must also stroke the glyph (faux bold)");
        let fill_only = render_tr(
            b"1 0 0 rg 0 0 1 RG 3 w BT /F1 60 Tf 1 0 0 1 20 40 Tm 0 Tr (O) Tj ET",
            &fonts,
        );
        let stroke_only = render_tr(
            b"1 0 0 rg 0 0 1 RG 3 w BT /F1 60 Tf 1 0 0 1 20 40 Tm 1 Tr (O) Tj ET",
            &fonts,
        );
        assert!(
            canvas.pixels != fill_only.pixels,
            "Tr 2 differs from fill-only"
        );
        assert!(
            canvas.pixels != stroke_only.pixels,
            "Tr 2 differs from stroke-only"
        );
    }

    #[test]
    fn tr_is_saved_and_restored_by_q() {
        let fonts = bundled_outline_fonts();
        let base_a = render_tr(b"BT /F1 40 Tf 1 0 0 1 20 60 Tm (A) Tj ET", &fonts);
        assert!(
            render_tr(b"q 3 Tr Q BT /F1 40 Tf 1 0 0 1 20 60 Tm (A) Tj ET", &fonts).pixels
                == base_a.pixels,
            "Q must restore Tr"
        );
        let inner = render_tr(b"q 3 Tr BT /F1 40 Tf 1 0 0 1 20 60 Tm (A) Tj ET Q", &fonts);
        assert!(is_blank(&inner), "Tr 3 inside q/Q must stay invisible");
        let after = render_tr(
            b"q 3 Tr BT /F1 40 Tf 1 0 0 1 20 60 Tm (A) Tj ET Q BT /F1 40 Tf 1 0 0 1 20 60 Tm (A) Tj ET",
            &fonts,
        );
        assert!(
            after.pixels == base_a.pixels,
            "after Q the restored Tr 0 must paint again"
        );
        let persist = render_tr(b"3 Tr q Q BT /F1 40 Tf 1 0 0 1 20 60 Tm (A) Tj ET", &fonts);
        assert!(is_blank(&persist), "q/Q must preserve the current Tr 3");
    }

    #[test]
    fn tr_persists_across_bt_et() {
        let fonts = bundled_outline_fonts();
        let invisible = render_tr(
            b"BT /F1 40 Tf 3 Tr ET BT 1 0 0 1 20 60 Tm (A) Tj ET",
            &fonts,
        );
        assert!(is_blank(&invisible), "Tr must persist across ET/BT");
        let visible = render_tr(
            b"BT /F1 40 Tf 3 Tr ET BT 1 0 0 1 20 60 Tm 0 Tr (A) Tj ET",
            &fonts,
        );
        assert!(
            !is_blank(&visible),
            "resetting Tr to 0 in the new BT must paint"
        );
    }

    #[test]
    fn tr3_applies_to_tj_and_preserves_advance() {
        let fonts = bundled_outline_fonts();
        let blank = render_tr(
            b"BT /F1 40 Tf 1 0 0 1 20 60 Tm 3 Tr [(A) (B) (C)] TJ ET",
            &fonts,
        );
        assert!(is_blank(&blank), "Tr 3 must make TJ invisible");
        let inv = render_tr(
            b"BT /F1 40 Tf 1 0 0 1 20 60 Tm 3 Tr [(A)] TJ 0 Tr [(B)] TJ ET",
            &fonts,
        );
        let vis = render_tr(b"BT /F1 40 Tf 1 0 0 1 20 60 Tm [(A) (B)] TJ ET", &fonts);
        assert_eq!(
            ink_bbox(&inv).unwrap().2,
            ink_bbox(&vis).unwrap().2,
            "an invisible TJ glyph must advance the pen like a visible one"
        );
    }

    fn type3_fonts(char_proc: &[u8], images: RenderImages) -> RenderFonts {
        let mut char_procs = BTreeMap::new();
        char_procs.insert(65, char_proc.to_vec());
        let mut fonts = RenderFonts::new();
        fonts.insert(
            b"F3".to_vec(),
            RenderFont {
                program: None,
                decoder: TextDecoder::default(),
                two_byte: false,
                code_to_cid: None,
                code_to_gid: None,
                cid_to_gid: None,
                type3: Some(Type3Glyphs {
                    font_matrix: [0.001, 0.0, 0.0, 0.001, 0.0, 0.0],
                    char_procs,
                    fonts: RenderFonts::new(),
                    images,
                }),
            },
        );
        fonts
    }

    fn render_red_type3(char_proc: &[u8], images: RenderImages) -> Canvas {
        render_tr(
            b"1 0 0 rg BT /F3 40 Tf 1 0 0 1 20 60 Tm (A) Tj ET",
            &type3_fonts(char_proc, images),
        )
    }

    #[test]
    fn type3_d0_inherits_text_fill_colour() {
        let canvas = render_red_type3(b"1000 0 d0 0 0 1000 1000 re f", RenderImages::new());
        assert_eq!(px(&canvas, 40, 80), [255, 0, 0]);
    }

    #[test]
    fn type3_d1_ignores_charproc_colour_operators() {
        let canvas = render_red_type3(
            b"1000 0 0 0 1000 1000 d1 0 0 1 rg 0 0 1000 1000 re f",
            RenderImages::new(),
        );
        assert_eq!(px(&canvas, 40, 80), [255, 0, 0]);
    }

    fn render_type3_with_alpha_ctx(char_proc: &[u8], outer_alpha: bool) -> Canvas {
        let content: &[u8] = if outer_alpha {
            b"/GS0 gs 1 0 0 rg BT /F3 40 Tf 1 0 0 1 20 60 Tm (A) Tj ET"
        } else {
            b"1 0 0 rg BT /F3 40 Tf 1 0 0 1 20 60 Tm (A) Tj ET"
        };
        let mut canvas = Canvas::new(160, 160);
        render_content_into_ctx(
            &mut canvas,
            content,
            Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 160.0),
            &type3_fonts(char_proc, RenderImages::new()),
            &RenderImages::new(),
            1.0,
            &AlphaShadingCtx,
            0,
            None,
            false,
            &[],
        );
        canvas
    }

    #[test]
    fn type3_d1_cropped_coverage_mask_matches_single_marks_under_clip() {
        let content =
            b"10 10 140 140 re W n /GS0 gs 1 0 0 rg BT /F3 40 Tf 1 0 0 1 20 60 Tm (A) Tj ET";
        let mut one = Canvas::new(160, 160);
        render_content_into_ctx(
            &mut one,
            content,
            Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 160.0),
            &type3_fonts(
                b"1000 0 0 0 1000 1000 d1 0 0 1000 1000 re f",
                RenderImages::new(),
            ),
            &RenderImages::new(),
            1.0,
            &AlphaShadingCtx,
            0,
            None,
            false,
            &[],
        );
        let mut overlapping = Canvas::new(160, 160);
        render_content_into_ctx(
            &mut overlapping,
            content,
            Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 160.0),
            &type3_fonts(
                b"1000 0 0 0 1000 1000 d1 0 0 1000 1000 re f 0 0 1000 1000 re f",
                RenderImages::new(),
            ),
            &RenderImages::new(),
            1.0,
            &AlphaShadingCtx,
            0,
            None,
            false,
            &[],
        );
        assert_eq!(overlapping.pixels, one.pixels);
    }

    struct PatternAlphaCtx;

    impl ResourceCtx for PatternAlphaCtx {
        fn form_xobject(&self, _name: &[u8]) -> Option<FormXObject<'_>> {
            Some(FormXObject {
                content: b"0 0 1 rg 20 20 120 120 re f 20 20 120 120 re f".to_vec(),
                matrix: Matrix::IDENTITY,
                bbox: [0.0, 0.0, 160.0, 160.0],
                x_step: 0.0,
                y_step: 0.0,
                uncoloured: false,
                fonts: RenderFonts::new(),
                images: RenderImages::new(),
                ctx: Box::new(PatternAlphaCtx),
            })
        }
        fn shading(&self, _name: &[u8]) -> Option<Shading> {
            None
        }
        fn pattern_shading(&self, name: &[u8]) -> Option<Shading> {
            if name != b"P0" {
                return None;
            }
            Some(Shading {
                kind: ShadingKind::Axial {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 100.0,
                    y1: 0.0,
                },
                ramp: vec![[0, 0, 255]],
                func_grid: Vec::new(),
                extend: [true, true],
                to_device: Matrix::IDENTITY,
            })
        }
        fn tiling_pattern(&self, name: &[u8]) -> Option<FormXObject<'_>> {
            let content = if name == b"PBlend" {
                b"0 0 1 rg 0 0 200 200 re f 0 0 200 200 re f".to_vec()
            } else {
                b"0 0 1 rg /GS0 gs 0 0 200 200 re f 1 0 0 rg 0 0 20 20 re f".to_vec()
            };
            Some(FormXObject {
                content,
                matrix: Matrix::IDENTITY,
                bbox: [0.0, 0.0, 200.0, 200.0],
                x_step: 200.0,
                y_step: 200.0,
                uncoloured: false,
                fonts: RenderFonts::new(),
                images: RenderImages::new(),
                ctx: Box::new(PatternAlphaCtx),
            })
        }
        fn ext_gstate(&self, _name: &[u8]) -> Option<ExtGStateParams> {
            Some(ExtGStateParams {
                fill_alpha: Some(0.5),
                blend: Some(BlendMode::Multiply),
                ..ExtGStateParams::default()
            })
        }
        fn resolve_color(&self, _name: &[u8], _comps: &[f64]) -> Option<[u8; 3]> {
            None
        }
    }

    #[test]
    fn tiling_pattern_honours_outer_blend_mode() {
        let render = |content: &[u8]| {
            let mut canvas = Canvas::new(160, 160);
            render_content_into_ctx(
                &mut canvas,
                content,
                Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 160.0),
                &RenderFonts::new(),
                &RenderImages::new(),
                1.0,
                &PatternAlphaCtx,
                0,
                None,
                false,
                &[],
            );
            canvas
        };
        let direct = render(
            b"1 0 0 rg 20 20 120 120 re f /GS0 gs 0 0 1 rg 20 20 120 120 re f 20 20 120 120 re f",
        );
        let pattern = render(
            b"1 0 0 rg 20 20 120 120 re f /GS0 gs /Pattern cs /PBlend scn 20 20 120 120 re f",
        );
        assert_eq!(px(&direct, 80, 80), [64, 0, 0]);
        assert_eq!(px(&pattern, 80, 80), px(&direct, 80, 80));
        assert!(pattern.pixels == direct.pixels);
    }

    #[test]
    fn form_xobject_honours_outer_blend_mode() {
        let render = |content: &[u8]| {
            let mut canvas = Canvas::new(160, 160);
            render_content_into_ctx(
                &mut canvas,
                content,
                Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 160.0),
                &RenderFonts::new(),
                &RenderImages::new(),
                1.0,
                &PatternAlphaCtx,
                0,
                None,
                false,
                &[],
            );
            canvas
        };
        let direct = render(
            b"1 0 0 rg 20 20 120 120 re f /GS0 gs 0 0 1 rg 20 20 120 120 re f 20 20 120 120 re f",
        );
        let form = render(b"1 0 0 rg 20 20 120 120 re f /GS0 gs /Fm0 Do");
        assert_eq!(px(&direct, 80, 80), [64, 0, 0]);
        assert_eq!(px(&form, 80, 80), px(&direct, 80, 80));
        assert!(form.pixels == direct.pixels);
    }

    fn render_type3_pattern(char_proc: &[u8]) -> Canvas {
        let mut canvas = Canvas::new(160, 160);
        render_content_into_ctx(
            &mut canvas,
            b"/GS0 gs /Pattern cs /P0 scn BT /F3 40 Tf 1 0 0 1 20 60 Tm (A) Tj ET",
            Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 160.0),
            &type3_fonts(char_proc, RenderImages::new()),
            &RenderImages::new(),
            1.0,
            &PatternAlphaCtx,
            0,
            None,
            false,
            &[],
        );
        canvas
    }

    #[test]
    fn type3_d1_pattern_applies_outer_alpha_once_to_overlapping_marks() {
        let one = render_type3_pattern(b"1000 0 0 0 1000 1000 d1 0 0 1000 1000 re f");
        let overlapping =
            render_type3_pattern(b"1000 0 0 0 1000 1000 d1 0 0 1000 1000 re f 0 0 1000 1000 re f");
        assert_eq!(overlapping.pixels, one.pixels);
        let pixel = px(&one, 40, 80);
        assert!(pixel[2] > 200 && pixel[0] < 160 && pixel[0] == pixel[1]);
    }

    fn render_type3_intrinsic_alpha_pattern(char_proc: &[u8]) -> Canvas {
        let mut canvas = Canvas::new(160, 160);
        render_content_into_ctx(
            &mut canvas,
            b"/Pattern cs /PTile scn BT /F3 40 Tf 1 0 0 1 20 60 Tm (A) Tj ET",
            Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 160.0),
            &type3_fonts(char_proc, RenderImages::new()),
            &RenderImages::new(),
            1.0,
            &PatternAlphaCtx,
            0,
            None,
            false,
            &[],
        );
        canvas
    }

    #[test]
    fn type3_d1_pattern_applies_intrinsic_alpha_once_to_overlapping_marks() {
        let one =
            render_type3_intrinsic_alpha_pattern(b"1000 0 0 0 1000 1000 d1 0 0 1000 1000 re f");
        let overlapping = render_type3_intrinsic_alpha_pattern(
            b"1000 0 0 0 1000 1000 d1 0 0 1000 1000 re f 0 0 1000 1000 re f",
        );
        assert_eq!(
            px(&overlapping, 40, 80),
            px(&one, 40, 80),
            "intrinsic alpha must composite once"
        );
        assert_eq!(overlapping.pixels, one.pixels);
        let pixel = px(&one, 40, 80);
        assert_eq!(pixel[2], 255);
        assert!(
            (127..=128).contains(&pixel[0]),
            "intrinsic alpha: {pixel:?}"
        );
        assert_eq!(pixel[0], pixel[1]);
    }

    #[test]
    fn type3_d1_pattern_preserves_the_direct_glyph_mapping() {
        let d1 =
            render_type3_intrinsic_alpha_pattern(b"1000 0 0 0 1000 1000 d1 0 0 1000 1000 re f");
        let d0 = render_type3_intrinsic_alpha_pattern(b"1000 0 d0 0 0 1000 1000 re f");
        assert_eq!(px(&d1, 20, 99), px(&d0, 20, 99));
        assert!(
            d1.pixels == d0.pixels,
            "coverage compositing must preserve the direct glyph-space pattern mapping"
        );
    }

    #[test]
    fn type3_d1_stroke_uses_non_stroking_text_colour() {
        let fonts = type3_fonts(
            b"1000 0 0 0 1000 1000 d1 0 0 1000 1000 re S",
            RenderImages::new(),
        );
        let content = b"20 w 0 0 1 RG 1 0 0 rg BT /F3 40 Tf 1 0 0 1 20 60 Tm (A) Tj ET";
        let canvas = render_tr(content, &fonts);
        let expected = render_tr(
            content,
            &type3_fonts(
                b"1000 0 d0 1 0 0 RG 0 0 1000 1000 re S",
                RenderImages::new(),
            ),
        );
        assert_eq!(canvas.pixels, expected.pixels);
    }

    #[test]
    fn type3_d1_ignores_charproc_colour_extgstates() {
        let canvas = render_type3_with_alpha_ctx(
            b"1000 0 0 0 1000 1000 d1 /GS0 gs 0 0 1000 1000 re f",
            false,
        );
        assert_eq!(px(&canvas, 40, 80), [255, 0, 0]);
    }

    #[test]
    fn type3_d1_applies_outer_alpha_once_to_overlapping_marks() {
        let canvas = render_type3_with_alpha_ctx(
            b"1000 0 0 0 1000 1000 d1 0 0 1000 1000 re f 0 0 1000 1000 re f",
            true,
        );
        let pixel = px(&canvas, 40, 80);
        assert_eq!(pixel[0], 255);
        assert!(
            (127..=128).contains(&pixel[1]),
            "overlapping d1 marks must not apply outer alpha twice: {pixel:?}"
        );
        assert_eq!(pixel[1], pixel[2]);
    }

    #[test]
    fn type3_d1_image_mask_uses_text_fill_colour() {
        let mut images = RenderImages::new();
        images.insert(
            b"Im0".to_vec(),
            RenderImage {
                width: 1,
                height: 1,
                rgba: vec![0, 0, 0, 255],
                stencil: true,
            },
        );
        let canvas = render_red_type3(
            b"1000 0 0 0 1000 1000 d1 q 1000 0 0 1000 0 0 cm /Im0 Do Q",
            images,
        );
        assert_eq!(px(&canvas, 40, 80), [255, 0, 0]);
    }

    #[test]
    fn type3_only_tr3_is_invisible_and_advance() {
        let mut char_procs = BTreeMap::new();
        char_procs.insert(65, b"1 0 0 rg 0 0 1000 1000 re f".to_vec());
        let mut fonts = bundled_outline_fonts();
        fonts.insert(
            b"F3".to_vec(),
            RenderFont {
                program: None,
                decoder: TextDecoder::default(),
                two_byte: false,
                code_to_cid: None,
                code_to_gid: None,
                cid_to_gid: None,
                type3: Some(Type3Glyphs {
                    font_matrix: [0.001, 0.0, 0.0, 0.001, 0.0, 0.0],
                    char_procs,
                    fonts: RenderFonts::new(),
                    images: RenderImages::new(),
                }),
            },
        );
        let visible = render_tr(
            b"0 0 1 RG 12 w BT /F3 40 Tf 1 0 0 1 20 60 Tm 0 Tr (A) Tj ET",
            &fonts,
        );
        assert!(
            !is_blank(&visible),
            "a Type3 charproc must still paint in Tr 0"
        );
        assert!(
            is_blank(&render_tr(
                b"BT /F3 40 Tf 1 0 0 1 20 60 Tm 3 Tr (A) Tj ET",
                &fonts
            )),
            "Type3 Tr 3 must be invisible"
        );
        for mode in [1, 2, 4, 5, 6, 7] {
            let content =
                format!("0 0 1 RG 12 w BT /F3 40 Tf 1 0 0 1 20 60 Tm {mode} Tr (A) Tj ET");
            let rendered = render_tr(content.as_bytes(), &fonts);
            assert!(
                rendered.pixels == visible.pixels,
                "Type3 Tr {mode} must preserve the charproc's own paint and ignore external stroke state"
            );
        }
        let two = render_tr(
            b"BT /F3 40 Tf 1 0 0 1 20 60 Tm 3 Tr (A) Tj 0 Tr (A) Tj ET",
            &fonts,
        );
        let one = render_tr(b"BT /F3 40 Tf 1 0 0 1 20 60 Tm 0 Tr (A) Tj ET", &fonts);
        assert!(
            ink_bbox(&two).unwrap().2 > ink_bbox(&one).unwrap().2,
            "an invisible Type3 glyph must still advance the pen"
        );
    }

    // ── optional-content (layer) visibility enforcement (issue #54) ──

    /// A `ResourceCtx` that answers only the optional-content questions, from a
    /// fixed name→visible table (everything else resolves to nothing). Names
    /// absent from the table default to **visible** — matching a stream that
    /// references no layer.
    struct OcStub {
        /// `/OC <name> BDC` property names that are visible.
        props: std::collections::BTreeMap<Vec<u8>, bool>,
        /// `Do` XObject names whose `/OC` is visible.
        xobjects: std::collections::BTreeMap<Vec<u8>, bool>,
    }

    impl ResourceCtx for OcStub {
        fn form_xobject(&self, _name: &[u8]) -> Option<FormXObject<'_>> {
            None
        }
        fn shading(&self, _name: &[u8]) -> Option<Shading> {
            None
        }
        fn pattern_shading(&self, _name: &[u8]) -> Option<Shading> {
            None
        }
        fn tiling_pattern(&self, _name: &[u8]) -> Option<FormXObject<'_>> {
            None
        }
        fn ext_gstate(&self, _name: &[u8]) -> Option<ExtGStateParams> {
            None
        }
        fn resolve_color(&self, _name: &[u8], _comps: &[f64]) -> Option<[u8; 3]> {
            None
        }
        fn oc_marked_visible(&self, prop: &Object) -> bool {
            match prop.as_name() {
                Some(name) => self.props.get(name).copied().unwrap_or(true),
                None => true,
            }
        }
        fn oc_xobject_visible(&self, name: &[u8]) -> bool {
            self.xobjects.get(name).copied().unwrap_or(true)
        }
    }

    fn px(canvas: &Canvas, x: usize, y: usize) -> [u8; 3] {
        let i = (y * canvas.width as usize + x) * 4;
        [canvas.pixels[i], canvas.pixels[i + 1], canvas.pixels[i + 2]]
    }

    #[test]
    fn off_layer_marked_content_is_not_painted() {
        // Two OCGs: `oc0` ON (red box, left), `oc1` OFF (blue box, right).
        // Only the ON layer's box must be painted; the OFF layer's box is gone.
        let mut props = std::collections::BTreeMap::new();
        props.insert(b"oc0".to_vec(), true);
        props.insert(b"oc1".to_vec(), false);
        let ctx = OcStub {
            props,
            xobjects: std::collections::BTreeMap::new(),
        };
        let content = b"/OC /oc0 BDC 1 0 0 rg 10 100 40 40 re f EMC\n\
                        /OC /oc1 BDC 0 0 1 rg 150 100 40 40 re f EMC\n";
        let mut canvas = Canvas::new(200, 200);
        render_content_into_ctx(
            &mut canvas,
            content,
            base(),
            &RenderFonts::new(),
            &RenderImages::new(),
            1.0,
            &ctx,
            0,
            None,
            false,
            &[],
        );
        // Left box (ON) is red; right box (OFF) stayed white paper.
        assert_eq!(px(&canvas, 30, 80), [255, 0, 0], "ON layer box is painted");
        assert_eq!(
            px(&canvas, 170, 80),
            [255, 255, 255],
            "OFF layer box is hidden (not rasterized)"
        );
    }

    #[test]
    fn no_optional_content_paints_everything() {
        // The same two boxes but with NO `/OC` brackets: both must paint, proving
        // the enforcement is inert for ordinary (non-layered) content.
        let ctx = OcStub {
            props: std::collections::BTreeMap::new(),
            xobjects: std::collections::BTreeMap::new(),
        };
        let content = b"1 0 0 rg 10 100 40 40 re f\n0 0 1 rg 150 100 40 40 re f\n";
        let mut canvas = Canvas::new(200, 200);
        render_content_into_ctx(
            &mut canvas,
            content,
            base(),
            &RenderFonts::new(),
            &RenderImages::new(),
            1.0,
            &ctx,
            0,
            None,
            false,
            &[],
        );
        assert_eq!(px(&canvas, 30, 80), [255, 0, 0], "first box paints");
        assert_eq!(px(&canvas, 170, 80), [0, 0, 255], "second box paints");
    }

    #[test]
    fn nested_oc_hidden_when_outer_is_off() {
        // Outer layer OFF, inner layer ON: the inner content is still hidden
        // because an enclosing layer is off (visibility stack, not just the
        // innermost frame).
        let mut props = std::collections::BTreeMap::new();
        props.insert(b"outer".to_vec(), false);
        props.insert(b"inner".to_vec(), true);
        let ctx = OcStub {
            props,
            xobjects: std::collections::BTreeMap::new(),
        };
        let content = b"/OC /outer BDC\n\
                          1 0 0 rg 10 100 40 40 re f\n\
                          /OC /inner BDC 0 0 1 rg 60 100 40 40 re f EMC\n\
                        EMC\n";
        let mut canvas = Canvas::new(200, 200);
        render_content_into_ctx(
            &mut canvas,
            content,
            base(),
            &RenderFonts::new(),
            &RenderImages::new(),
            1.0,
            &ctx,
            0,
            None,
            false,
            &[],
        );
        assert_eq!(px(&canvas, 30, 80), [255, 255, 255], "outer-OFF box hidden");
        assert_eq!(
            px(&canvas, 80, 80),
            [255, 255, 255],
            "inner-ON box still hidden under an OFF ancestor"
        );
    }

    #[test]
    fn inner_on_paints_after_off_sibling_closes() {
        // `/OC /off BDC … EMC` (hidden) followed by `/OC /on BDC … EMC` (visible):
        // the `EMC` must pop the OFF frame so the next, ON layer paints. Guards
        // the stack balance (a mismatched pop would leave the page hidden).
        let mut props = std::collections::BTreeMap::new();
        props.insert(b"off".to_vec(), false);
        props.insert(b"on".to_vec(), true);
        let ctx = OcStub {
            props,
            xobjects: std::collections::BTreeMap::new(),
        };
        let content = b"/OC /off BDC 1 0 0 rg 10 100 40 40 re f EMC\n\
                        /OC /on BDC 0 0 1 rg 150 100 40 40 re f EMC\n";
        let mut canvas = Canvas::new(200, 200);
        render_content_into_ctx(
            &mut canvas,
            content,
            base(),
            &RenderFonts::new(),
            &RenderImages::new(),
            1.0,
            &ctx,
            0,
            None,
            false,
            &[],
        );
        assert_eq!(px(&canvas, 30, 80), [255, 255, 255], "OFF layer hidden");
        assert_eq!(
            px(&canvas, 170, 80),
            [0, 0, 255],
            "ON layer paints after the OFF sibling's EMC"
        );
    }

    #[test]
    fn off_xobject_do_paints_nothing() {
        // A `Do` whose XObject's `/OC` is OFF must paint nothing, even though the
        // image is present in the page image map (image-XObject branch of `Do`).
        let image = RenderImage {
            width: 1,
            height: 1,
            rgba: vec![255, 0, 0, 255],
            stencil: false,
        };
        let mut images = RenderImages::new();
        images.insert(b"Im0".to_vec(), image);
        let mut xobjects = std::collections::BTreeMap::new();
        xobjects.insert(b"Im0".to_vec(), false); // its /OC is OFF
        let ctx = OcStub {
            props: std::collections::BTreeMap::new(),
            xobjects,
        };
        let content = b"100 0 0 100 0 0 cm /Im0 Do";
        let mut canvas = Canvas::new(100, 100);
        render_content_into_ctx(
            &mut canvas,
            content,
            Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 100.0),
            &RenderFonts::new(),
            &images,
            1.0,
            &ctx,
            0,
            None,
            false,
            &[],
        );
        assert_eq!(
            px(&canvas, 50, 50),
            [255, 255, 255],
            "OFF XObject image is not blitted"
        );

        // …and with its `/OC` ON, the same content blits the red image.
        let mut xobjects = std::collections::BTreeMap::new();
        xobjects.insert(b"Im0".to_vec(), true);
        let ctx_on = OcStub {
            props: std::collections::BTreeMap::new(),
            xobjects,
        };
        let image_on = RenderImage {
            width: 1,
            height: 1,
            rgba: vec![255, 0, 0, 255],
            stencil: false,
        };
        let mut images_on = RenderImages::new();
        images_on.insert(b"Im0".to_vec(), image_on);
        let mut canvas_on = Canvas::new(100, 100);
        render_content_into_ctx(
            &mut canvas_on,
            content,
            Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 100.0),
            &RenderFonts::new(),
            &images_on,
            1.0,
            &ctx_on,
            0,
            None,
            false,
            &[],
        );
        assert_eq!(
            px(&canvas_on, 50, 50),
            [255, 0, 0],
            "ON XObject image blits"
        );
    }
}
