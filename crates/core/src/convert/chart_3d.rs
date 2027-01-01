//! Native vector rendering of the OOXML 3D chart types (`c:bar3DChart`,
//! `c:line3DChart`, `c:area3DChart`, `c:pie3DChart`).
//!
//! # Specified vs. rendering choices
//!
//! **Specified by ECMA-376 (parsed and honoured)**: `c:view3D` — `rotX`
//! (−90..90, default 15), `rotY` (0..360, default 20), `hPercent` (5..500,
//! default 100), `depthPercent` (20..2000, default 100), `rAngAx` (default 0),
//! `perspective` (0..100, default 30); `bar3DChart`'s `barDir` (`col` and
//! `bar`), `grouping`, `shape` (`box`, `cylinder`, `cone`, `coneToMax`,
//! `pyramid`, `pyramidToMax`), `gapWidth` and `gapDepth`;
//! `line3DChart`/`area3DChart`'s `grouping`/`gapDepth`; `pie3DChart`'s
//! `firstSliceAng`. Clustered bars also honour `overlap` from -100% to 100%.
//!
//! **Rendering choices (not published by Excel, calibrated — do not read as
//! spec)**: the camera distance `d = frontDiag / tan(fov/2)` with
//! `fov = 45° × perspective/100` (`perspective = 0` ⇒ orthographic); the
//! rotation order `R = Rx(rotX)·Ry(rotY)` about the box centre; the oblique
//! projection used for `rAngAx = 1` (a fixed 45° depth vector whose vertical
//! component scales with `rotX / 15`; `rotY` and `perspective` are then
//! ignored, as Excel does); the physical depth `zd = depthPercent/100 ×
//! min(plot_w, plot_h) × 0.5`; the flat face shading (front = series colour,
//! top = `lighten(c, 0.2)`, side = `shade(c, 0.25)`) — the model has no
//! gradients, so Excel's shaded faces are approximated by one colour per face;
//! the uniform fit-to-plot scaling (95 % of the plot rectangle, centred).
//! When clustered `overlap` changes the row spacing, bar depth is rescaled to
//! retain `gapDepth` and the physical bounds, with series zero front-anchored.
//! `barDir=bar` reuses every shape geometry through an oriented adapter
//! ([`BarProj`]): the helpers keep working in virtual `x` = category, `y` =
//! value, `z` = depth coordinates, mapped into the world box by
//! `world_x = y·kx`, `world_y = hh − x·ky`, `world_z = z·ky` with `kx = w/hh`
//! and `ky = hh/w` (first category on top; a virtual x/z circle of radius `r`
//! stays a physical circle of radius `r·ky`).
//!
//! # Honest limits (never faked)
//!
//! - `c:serAx` (series-axis labels), `c:serLines`, and wall `spPr` textures
//!   are parsed-tolerated but ignored (the walls use flat light greys).
//! - The painter's sort can show artefacts with deeply interleaved prisms
//!   (high `overlap`); there is no z-buffer in the block model.

use super::chart::{
    data_label, draw_cat_axis_title, draw_legend, draw_legend_items, draw_val_axis_title_below,
    fmt_num, label_block, lighten, line_shape, marker_shape, nice_step, plot_rect, push_data_label,
    series_color, shape_block, text_path_shape, text_path_width, value_range, Chart, Grouping,
    AXIS_RGB, CHART_H, CHART_W, DATA_LABEL_SIZE, GRID_RGB,
};
use crate::content::vector::PathSeg;
use crate::model::{Align, Block, Rect};

// ─────────────────────────────── specified settings ─────────────────────────

/// The `c:view3D` camera settings, with the OOXML defaults. All angles in
/// degrees. Everything here is **specified** (ECMA-376 CT_View3D).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct View3D {
    /// `rotX`: elevation, −90..90 (default 15).
    pub(crate) rot_x: f64,
    /// `rotY`: rotation about the value axis, 0..360 (default 20).
    pub(crate) rot_y: f64,
    /// `hPercent`: plot height as % of its base size, 5..500 (default 100).
    pub(crate) h_percent: f64,
    /// `depthPercent`: plot depth as % of its base size, 20..2000 (default 100).
    pub(crate) depth_percent: f64,
    /// `rAngAx`: right-angle axes (oblique projection) when true (default 0).
    pub(crate) r_ang_ax: bool,
    /// `perspective`: foreshortening strength, 0..100 (default 30; 0 = ortho).
    pub(crate) perspective: f64,
}

impl Default for View3D {
    fn default() -> Self {
        Self {
            rot_x: 15.0,
            rot_y: 20.0,
            h_percent: 100.0,
            depth_percent: 100.0,
            r_ang_ax: false,
            perspective: 30.0,
        }
    }
}

/// The `c:shape` of a `c:bar3DChart` (specified; schema default `box`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Bar3DShape {
    /// `box` — a right rectangular prism (default).
    #[default]
    Box,
    /// `cylinder` — circular cross-section.
    Cylinder,
    /// `cone` — a full cone: base at the baseline, apex at the value.
    Cone,
    /// `coneToMax` — the cone aimed at the axis maximum, truncated at the
    /// value (a frustum; the axis-maximum bar is a full cone).
    ConeToMax,
    /// `pyramid` — a full pyramid: square base at the baseline, apex at the
    /// value.
    Pyramid,
    /// `pyramidToMax` — the pyramid aimed at the axis maximum, truncated at
    /// the value.
    PyramidToMax,
}

/// The `c:barDir` of a `c:bar3DChart` (specified; schema default `col`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Bar3DDir {
    /// `col` — bars rise along the world Y (value) axis (default).
    #[default]
    Col,
    /// `bar` — bars run along the world X axis, categories down world Y.
    Bar,
}

// ─────────────────────────────── projection ─────────────────────────────────

/// A 3D→2D projection of the plot box: local coordinates `x ∈ [0,w]`
/// (categories), `y ∈ [0,hh]` (values, already `hPercent`-scaled), `z ∈
/// [0,zd]` (series depth), origin front-left-bottom, canvas Y-up.
pub(crate) struct Projection {
    /// Plot box width (local units = canvas points before fitting).
    pub(crate) w: f64,
    /// Plot box height after `hPercent` scaling.
    pub(crate) hh: f64,
    /// Physical plot depth (`depthPercent`-scaled).
    pub(crate) zd: f64,
    sin_x: f64,
    cos_x: f64,
    sin_y: f64,
    cos_y: f64,
    /// Camera distance in local units; `f64::INFINITY` = orthographic.
    cam_d: f64,
    /// Oblique (rAngAx) mode: fixed depth vector per unit z.
    oblique: bool,
    obl_dx: f64,
    obl_dy: f64,
    /// Uniform fit into the plot rectangle: scale + offsets.
    scale: f64,
    ox: f64,
    oy: f64,
}

impl Projection {
    /// Build the projection for a view and a target plot rectangle
    /// `(x0, y0, w, h)` (canvas Y-up).
    pub(crate) fn new(view: &View3D, plot: (f64, f64, f64, f64)) -> Self {
        let (x0, y0, w, h) = plot;
        // Schema ranges clamped (specified bounds).
        let rot_x = view.rot_x.clamp(-90.0, 90.0);
        let rot_y = view.rot_y.rem_euclid(360.0);
        let hh = h * (view.h_percent.clamp(5.0, 500.0) / 100.0);
        let zd = (view.depth_percent.clamp(20.0, 2000.0) / 100.0) * w.min(h) * 0.5;
        let (sin_x, cos_x) = rot_x.to_radians().sin_cos();
        let (sin_y, cos_y) = rot_y.to_radians().sin_cos();
        let oblique = view.r_ang_ax;
        // Oblique depth vector per unit z — RENDERING CHOICE (Excel's exact
        // rAngAx geometry is not published): a fixed 45° direction; its
        // vertical component scales with rotX/15 (the default elevation),
        // clamped to [0, 2]; rotY and perspective are then ignored.
        let obl_dx = std::f64::consts::FRAC_1_SQRT_2;
        let obl_dy = std::f64::consts::FRAC_1_SQRT_2 * (rot_x / 15.0).clamp(0.0, 2.0);
        // Camera distance — RENDERING CHOICE (Excel's perspective function is
        // not published): fov = 45° × perspective/100; 0 ⇒ orthographic.
        let perspective = view.perspective.clamp(0.0, 100.0);
        let cam_d = if perspective <= 0.0 {
            f64::INFINITY
        } else {
            let fov = 45.0_f64.to_radians() * perspective / 100.0;
            (w * w + hh * hh).sqrt() / (fov / 2.0).tan()
        };
        let mut p = Self {
            w,
            hh,
            zd,
            sin_x,
            cos_x,
            sin_y,
            cos_y,
            cam_d,
            oblique,
            obl_dx,
            obl_dy,
            scale: 1.0,
            ox: 0.0,
            oy: 0.0,
        };
        // Fit the projected box (all 8 corners) into the plot rect: uniform
        // scale at 95 %, centred (RENDERING CHOICE: framing margin).
        let (mut minx, mut maxx) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut miny, mut maxy) = (f64::INFINITY, f64::NEG_INFINITY);
        for &cx8 in &[0.0, w] {
            for &cy8 in &[0.0, hh] {
                for &cz8 in &[0.0, zd] {
                    let (px, py) = p.project_raw(cx8, cy8, cz8);
                    minx = minx.min(px);
                    maxx = maxx.max(px);
                    miny = miny.min(py);
                    maxy = maxy.max(py);
                }
            }
        }
        let bw = (maxx - minx).max(1.0);
        let bh = (maxy - miny).max(1.0);
        let scale = 0.95 * (w / bw).min(h / bh);
        p.scale = scale;
        p.ox = x0 + (w - bw * scale) / 2.0 - minx * scale;
        p.oy = y0 + (h - bh * scale) / 2.0 - miny * scale;
        p
    }

    /// Project a local point, before the fit-to-plot transform (box-centred
    /// coordinates — the unit tests assert on this raw form).
    pub(crate) fn project_raw(&self, x: f64, y: f64, z: f64) -> (f64, f64) {
        let px = x - self.w / 2.0;
        let py = y - self.hh / 2.0;
        let pz = z - self.zd / 2.0;
        if self.oblique {
            return (px + z * self.obl_dx, py + z * self.obl_dy);
        }
        // R = Rx(rotX)·Ry(rotY), about the box centre (rendering choice).
        let x1 = px * self.cos_y + pz * self.sin_y;
        let z1 = -px * self.sin_y + pz * self.cos_y;
        let y2 = py * self.cos_x - z1 * self.sin_x;
        let z2 = py * self.sin_x + z1 * self.cos_x;
        let f = if self.cam_d.is_infinite() {
            1.0
        } else {
            (self.cam_d / (self.cam_d - z2)).clamp(0.1, 10.0)
        };
        (x1 * f, y2 * f)
    }

    /// The painter-sort key of a local point (larger = nearer to the camera).
    pub(crate) fn raw_depth(&self, x: f64, y: f64, z: f64) -> f64 {
        if self.oblique {
            return z;
        }
        let px = x - self.w / 2.0;
        let py = y - self.hh / 2.0;
        let pz = z - self.zd / 2.0;
        let z1 = -px * self.sin_y + pz * self.cos_y;
        py * self.sin_x + z1 * self.cos_x
    }

    /// Project a local point to canvas Y-up coordinates (raw + fit transform).
    pub(crate) fn project(&self, x: f64, y: f64, z: f64) -> (f64, f64) {
        let (sx, sy) = self.project_raw(x, y, z);
        (self.ox + self.scale * sx, self.oy + self.scale * sy)
    }

    /// Whether the x = 0 side faces face the camera (else the x = w side) —
    /// from the rotated face normals (oblique mode shifts depth rightward, so
    /// the left side shows).
    fn side_x0_visible(&self) -> bool {
        if self.oblique {
            return true;
        }
        self.sin_y * self.cos_x > 0.0
    }
}

/// An oriented view of a [`Projection`] for `bar3DChart` — RENDERING CHOICE
/// (see the module docs). The shape helpers always work in VIRTUAL
/// coordinates: `x` = category ∈ [0, w], `y` = value ∈ [0, hh], `z` = depth.
/// For `barDir=col` the virtual space IS the world space. For `barDir=bar`
/// the adapter maps it into the world box:
///
/// - `world_x = y·kx` with `kx = w/hh` (values grow rightward),
/// - `world_y = hh − x·ky` with `ky = hh/w` (first category on top),
/// - `world_z = z·ky` — so the PHYSICAL depth bounds are divided by `ky`
///   before reaching the helpers, and a virtual x/z circle of radius `r`
///   stays a physical circle (both axes scale by `ky`).
///
/// Face visibility adapts likewise: the virtual x side is a world Y face
/// (seen from above/below), the virtual y end cap a world X side face.
/// Everything (painter keys included) is computed on the TRANSFORMED world
/// point — never a rotation of already-projected 2D blocks.
struct BarProj<'a> {
    proj: &'a Projection,
    horizontal: bool,
    /// `w / hh` — virtual value units per world X unit.
    kx: f64,
    /// `hh / w` — virtual category/depth units per world Y/Z unit.
    ky: f64,
}

impl<'a> BarProj<'a> {
    fn new(proj: &'a Projection, horizontal: bool) -> Self {
        Self {
            proj,
            horizontal,
            kx: proj.w / proj.hh,
            ky: proj.hh / proj.w,
        }
    }

    /// Project a virtual point to canvas Y-up coordinates.
    fn project(&self, x: f64, y: f64, z: f64) -> (f64, f64) {
        if self.horizontal {
            self.proj
                .project(y * self.kx, self.proj.hh - x * self.ky, z * self.ky)
        } else {
            self.proj.project(x, y, z)
        }
    }

    /// The painter-sort key of a virtual point (on the transformed world
    /// point; larger = nearer to the camera).
    fn raw_depth(&self, x: f64, y: f64, z: f64) -> f64 {
        if self.horizontal {
            self.proj
                .raw_depth(y * self.kx, self.proj.hh - x * self.ky, z * self.ky)
        } else {
            self.proj.raw_depth(x, y, z)
        }
    }

    /// Whether the virtual x = 0 side faces the camera. Vertical: a world X
    /// side face. Horizontal: a world Y face — from an above-camera the world
    /// y = hh face shows, which is the virtual x = 0 side.
    fn side_x0(&self) -> bool {
        if self.horizontal {
            self.proj.oblique || self.proj.sin_x > 0.0
        } else {
            self.proj.side_x0_visible()
        }
    }

    /// Whether the virtual +y (value) end cap faces the camera. Vertical:
    /// from an above-camera. Horizontal: the world +X side face.
    fn hi_end_visible(&self) -> bool {
        if self.horizontal {
            !self.proj.side_x0_visible()
        } else {
            self.proj.oblique || self.proj.sin_x > 0.0
        }
    }

    /// The silhouette tangency angle θ0 of a cap circle: the tube's straight
    /// sides touch the cap where the projected circle outline is extremal
    /// ALONG the screen direction perpendicular to the tube axis. Vertical
    /// (circle in the world XZ plane, tube axis projecting vertically): θ0 =
    /// rotY. Horizontal (circle in the world YZ plane): extremising the
    /// projected outline against the world-X tube direction gives
    /// `tan θ0 = sin(rotX) / (cos(rotX)·cos(rotY))`. Oblique mode keeps the
    /// fixed θ0 = 0 approximation in both orientations.
    fn tangent0(&self) -> f64 {
        if self.proj.oblique {
            0.0
        } else if self.horizontal {
            self.proj.sin_x.atan2(self.proj.cos_x * self.proj.cos_y)
        } else {
            self.proj.sin_y.atan2(self.proj.cos_y)
        }
    }
}

/// Blend `color` toward black by fraction `t` (the flat-shading complement of
/// `lighten`): side faces and pie bands use `shade(c, 0.25)` — RENDERING
/// CHOICE (the model has no gradients; one flat colour per face).
fn shade(color: [f64; 3], t: f64) -> [f64; 3] {
    [
        color[0] * (1.0 - t),
        color[1] * (1.0 - t),
        color[2] * (1.0 - t),
    ]
}

/// The pie3D top-face ellipse radii for a base radius `r` and an elevation
/// `rot_x` (degrees, clamped into (0, 90]): `ry = rx · sin(rot_x)` — the exact
/// orthographic projection of a horizontal circle. A non-positive elevation
/// collapses the ellipse, so it is clamped to 1° (never a zero-height pie).
fn pie_radii(r: f64, rot_x: f64) -> (f64, f64) {
    let elev = rot_x.abs().clamp(1.0, 90.0).to_radians();
    (r, r * elev.sin())
}

/// The pie3D layout for a plot rectangle: `(cx, cy, rx, ry, thickness)` of the
/// top ellipse (canvas Y-up), with the extrusion band below it. Thickness =
/// `zd·sin(elevation)` capped at 35 % of the plot height (RENDERING CHOICE —
/// Excel's exact pie depth mapping is not published).
fn pie_layout(view: &View3D, plot: (f64, f64, f64, f64)) -> (f64, f64, f64, f64, f64) {
    let (x0, y0, w, h) = plot;
    let elev = view.rot_x.abs().clamp(1.0, 90.0).to_radians();
    let zd = (view.depth_percent.clamp(20.0, 2000.0) / 100.0) * w.min(h) * 0.5;
    let t = (zd * elev.sin()).min(h * 0.35);
    // Fit: the ellipse plus its band must stay inside 92 % of the plot height
    // and 95 % of its width.
    let rx = (w * 0.475).min(((h * 0.92 - t).max(10.0)) / (2.0 * elev.sin()));
    let (_, ry) = pie_radii(rx, view.rot_x);
    let cx = x0 + w / 2.0;
    // Anchor the band's bottom near the plot bottom; the top then sits at
    // cy + ry ≤ y0 + 0.96·h by construction.
    let cy = y0 + h * 0.04 + ry + t;
    (cx, cy, rx, ry, t)
}

// ─────────────────────────────── curve helpers ──────────────────────────────

/// Append cubic-Bézier segments approximating an axis-aligned ellipse arc:
/// centre `(cx, cy)`, radii `(rx, ry)`, from angle `a0` to `a1` (radians,
/// point(θ) = `(cx + rx·cos θ, cy + ry·sin θ)`), split into ≤ 90° spans.
/// Assumes the current point is already at the arc start.
fn ellipse_arc_to(segs: &mut Vec<PathSeg>, cx: f64, cy: f64, rx: f64, ry: f64, a0: f64, a1: f64) {
    ellipse_axes_arc(segs, (cx, cy), (rx, 0.0), (0.0, ry), a0, a1);
}

/// The generic form of [`ellipse_arc_to`]: ellipse `m + u·cos θ + v·sin θ`
/// from centre `m` and axis vectors `u`, `v`. Used for projected circles
/// (cylinder caps), where the projection of a 3D circle is approximated by
/// the ellipse through the four projected axis points — exact under
/// orthographic projection, approximate with perspective (documented).
fn ellipse_axes_arc(
    segs: &mut Vec<PathSeg>,
    m: (f64, f64),
    u: (f64, f64),
    v: (f64, f64),
    a0: f64,
    a1: f64,
) {
    let total = a1 - a0;
    let n = (total.abs() / std::f64::consts::FRAC_PI_2).ceil().max(1.0) as usize;
    let delta = total / n as f64;
    let mut a = a0;
    for _ in 0..n {
        let next = a + delta;
        let k = 4.0 / 3.0 * (delta / 4.0).tan();
        let p0 = (
            m.0 + u.0 * a.cos() + v.0 * a.sin(),
            m.1 + u.1 * a.cos() + v.1 * a.sin(),
        );
        let p1 = (
            m.0 + u.0 * next.cos() + v.0 * next.sin(),
            m.1 + u.1 * next.cos() + v.1 * next.sin(),
        );
        // dP/dθ = −u·sin θ + v·cos θ.
        let d0 = (
            -u.0 * a.sin() + v.0 * a.cos(),
            -u.1 * a.sin() + v.1 * a.cos(),
        );
        let d1 = (
            -u.0 * next.sin() + v.0 * next.cos(),
            -u.1 * next.sin() + v.1 * next.cos(),
        );
        segs.push(PathSeg::Cubic(
            p0.0 + k * d0.0,
            p0.1 + k * d0.1,
            p1.0 - k * d1.0,
            p1.1 - k * d1.1,
            p1.0,
            p1.1,
        ));
        a = next;
    }
}

// ─────────────────────────────── walls & axes ───────────────────────────────

/// Draw the 3D scaffolding: floor / back wall / side wall (flat light greys —
/// wall `spPr` textures are ignored in v1), the value grid projected on the
/// back wall, the axis edges, and the undeformed 2D tick labels (as Excel
/// draws them). Category labels sit on the floor's front edge. Shared by the
/// bar/line/area 3D renderers and the surface renderer.
pub(crate) fn draw_walls_and_axes(
    chart: &Chart,
    proj: &Projection,
    lo: f64,
    hi: f64,
    out: &mut Vec<Block>,
) {
    draw_walls_axes(chart, proj, lo, hi, out, false);
}

/// The oriented variant of [`draw_walls_and_axes`]. In `horizontal` mode
/// (`bar3DChart` with `barDir=bar`) the world box and its walls are
/// unchanged, but the axes swap: VALUES run along world X (vertical grid
/// lines on the back wall, tick labels under the floor's front edge) and
/// CATEGORIES along world Y (first category on top, labels at the left). The
/// axis titles are then left to the caller, which reuses the 2D horizontal
/// bar chart's helpers (category title vertical, value title below).
fn draw_walls_axes(
    chart: &Chart,
    proj: &Projection,
    lo: f64,
    hi: f64,
    out: &mut Vec<Block>,
    horizontal: bool,
) {
    let (w, hh, zd) = (proj.w, proj.hh, proj.zd);
    let p = |x: f64, y: f64, z: f64| proj.project(x, y, z);
    let quad = |pts: [(f64, f64, f64); 4], fill: [f64; 3], out: &mut Vec<Block>| {
        let mut segs = Vec::with_capacity(5);
        let (x, y, z) = pts[0];
        let (sx, sy) = p(x, y, z);
        segs.push(PathSeg::Move(sx, sy));
        for &(x, y, z) in &pts[1..] {
            let (sx, sy) = p(x, y, z);
            segs.push(PathSeg::Line(sx, sy));
        }
        segs.push(PathSeg::Close);
        out.push(shape_block(segs, Some(fill), None, 0.0));
    };
    // Back wall (z = 0), then the visible side wall, then the floor.
    quad(
        [(0.0, 0.0, 0.0), (w, 0.0, 0.0), (w, hh, 0.0), (0.0, hh, 0.0)],
        [0.93, 0.93, 0.93],
        out,
    );
    let xs = if proj.side_x0_visible() { 0.0 } else { w };
    quad(
        [(xs, 0.0, 0.0), (xs, 0.0, zd), (xs, hh, zd), (xs, hh, 0.0)],
        [0.96, 0.96, 0.96],
        out,
    );
    quad(
        [(0.0, 0.0, 0.0), (w, 0.0, 0.0), (w, 0.0, zd), (0.0, 0.0, zd)],
        [0.90, 0.90, 0.90],
        out,
    );

    let span = (hi - lo).max(f64::MIN_POSITIVE);
    let step = nice_step(hi - lo, 5);
    let mut t = (lo / step).floor() * step;
    if horizontal {
        // Value grid: VERTICAL lines on the back wall (values along world X),
        // tick labels under the floor's front edge.
        while t <= hi + step * 0.5 {
            if t >= lo - step * 0.5 {
                let xv = (t - lo) / span * w;
                let (gx0, gy0) = p(xv, 0.0, 0.0);
                let (gx1, gy1) = p(xv, hh, 0.0);
                out.push(line_shape(gx0, gy0, gx1, gy1, GRID_RGB, 0.5));
                let (lx, ly) = p(xv, 0.0, zd);
                out.push(label_block(
                    &fmt_num(t),
                    lx - 18.0,
                    CHART_H - ly + 2.0,
                    36.0,
                    8.0,
                    Align::Center,
                ));
            }
            t += step;
        }
    } else {
        // Value grid on the back wall + tick labels at the left edge (2D).
        while t <= hi + step * 0.5 {
            if t >= lo - step * 0.5 {
                let yv = (t - lo) / span * hh;
                let (gx0, gy0) = p(0.0, yv, 0.0);
                let (gx1, gy1) = p(w, yv, 0.0);
                out.push(line_shape(gx0, gy0, gx1, gy1, GRID_RGB, 0.5));
                out.push(label_block(
                    &fmt_num(t),
                    gx0 - 42.0,
                    CHART_H - gy0 - 5.0,
                    38.0,
                    8.0,
                    Align::Right,
                ));
            }
            t += step;
        }
    }
    // Axis edges: back-left vertical, back-bottom, floor front edge.
    let (ax0, ay0) = p(0.0, 0.0, 0.0);
    let (ax1, ay1) = p(0.0, hh, 0.0);
    out.push(line_shape(ax0, ay0, ax1, ay1, AXIS_RGB, 1.0));
    let (bx1, by1) = p(w, 0.0, 0.0);
    out.push(line_shape(ax0, ay0, bx1, by1, AXIS_RGB, 1.0));
    let (fx0, fy0) = p(0.0, 0.0, zd);
    let (fx1, fy1) = p(w, 0.0, zd);
    out.push(line_shape(fx0, fy0, fx1, fy1, AXIS_RGB, 1.0));

    let cats = chart.categories();
    let n = cats.len().max(1);
    let slot = w / n as f64;
    if horizontal {
        // Category labels along the front-left edge (x = 0, z = zd), one per
        // slot, first category on top (virtual x mapped by `ky = hh/w`).
        let ky = hh / w;
        for (i, c) in cats.iter().enumerate() {
            let (px, py) = p(0.0, hh - slot * (i as f64 + 0.5) * ky, zd);
            out.push(label_block(
                c,
                px - 42.0,
                CHART_H - py - 5.0,
                38.0,
                8.0,
                Align::Right,
            ));
        }
        return;
    }
    // Category labels along the floor's front edge, one per slot.
    let (s0x, _) = p(0.0, 0.0, zd);
    let (s1x, _) = p(slot, 0.0, zd);
    let sw = (s1x - s0x).abs().max(8.0);
    for (i, c) in cats.iter().enumerate() {
        let (px, py) = p(slot * (i as f64 + 0.5), 0.0, zd);
        out.push(label_block(
            c,
            px - sw / 2.0,
            CHART_H - py + 2.0,
            sw,
            8.0,
            Align::Center,
        ));
    }

    // Value-axis title: a text path rotated −90° along the left margin, like
    // the 2D charts (the title itself is not projected).
    if !chart.val_axis_title.is_empty() {
        let size = 8.0;
        let drawn = text_path_width(&chart.val_axis_title, size);
        let (_, edge_cy) = p(0.0, hh / 2.0, 0.0);
        if let Some(b) = text_path_shape(
            &chart.val_axis_title,
            9.0,
            edge_cy - drawn / 2.0,
            size,
            90.0,
            AXIS_RGB,
        ) {
            out.push(b);
        }
    }
}

// ─────────────────────────────── prisms (bar3D) ─────────────────────────────

/// One projected prism face, in emission order, with its shading role.
struct Face {
    points: Vec<(f64, f64)>,
    role: FaceRole,
}

/// Flat-shading roles — RENDERING CHOICE (one flat colour per face).
enum FaceRole {
    Top,
    Side,
    Front,
}

/// The visible faces of a box prism whose front rect (in virtual units) spans
/// `(x0, y0)–(x1, y1)` between `z_back` and `z_front`, in emission order:
/// side, the end facing the camera, front. The +y (value) end shows when the
/// +y side faces the camera; otherwise the −y (baseline-side) end does —
/// every bar is always closed, on whichever side the camera stands.
fn prism_faces(
    proj: &BarProj,
    rect: (f64, f64, f64, f64),
    z_back: f64,
    z_front: f64,
    side_x0: bool,
) -> Vec<Face> {
    let (x0, y0, x1, y1) = rect;
    let p = |x: f64, y: f64, z: f64| proj.project(x, y, z);
    let mut faces = Vec::with_capacity(3);
    let xs = if side_x0 { x0 } else { x1 };
    faces.push(Face {
        points: vec![
            p(xs, y0, z_front),
            p(xs, y0, z_back),
            p(xs, y1, z_back),
            p(xs, y1, z_front),
        ],
        role: FaceRole::Side,
    });
    // The end cap mirrors about the baseline: same quad at y1 or at y0.
    let ye = if proj.hi_end_visible() { y1 } else { y0 };
    faces.push(Face {
        points: vec![
            p(x0, ye, z_front),
            p(x1, ye, z_front),
            p(x1, ye, z_back),
            p(x0, ye, z_back),
        ],
        role: FaceRole::Top,
    });
    faces.push(Face {
        points: vec![
            p(x0, y0, z_front),
            p(x1, y0, z_front),
            p(x1, y1, z_front),
            p(x0, y1, z_front),
        ],
        role: FaceRole::Front,
    });
    faces
}

/// The colour for a face role, from the series colour (flat shading).
fn role_color(role: &FaceRole, color: [f64; 3]) -> [f64; 3] {
    match role {
        FaceRole::Top => lighten(color, 0.2),
        FaceRole::Side => shade(color, 0.25),
        FaceRole::Front => color,
    }
}

/// A polygon block from projected points.
fn poly_block(points: &[(f64, f64)], fill: [f64; 3]) -> Block {
    let mut segs = Vec::with_capacity(points.len() + 1);
    segs.push(PathSeg::Move(points[0].0, points[0].1));
    for &(x, y) in &points[1..] {
        segs.push(PathSeg::Line(x, y));
    }
    segs.push(PathSeg::Close);
    shape_block(segs, Some(fill), None, 0.0)
}

/// The blocks of a box prism (side, value-end, front).
fn box_prism_blocks(
    proj: &BarProj,
    rect: (f64, f64, f64, f64),
    z_back: f64,
    z_front: f64,
    side_x0: bool,
    color: [f64; 3],
) -> Vec<Block> {
    prism_faces(proj, rect, z_back, z_front, side_x0)
        .into_iter()
        .map(|f| poly_block(&f.points, role_color(&f.role, color)))
        .collect()
}

/// The cross-section multipliers at the bottom (`y0`) and top (`y1`) of a bar
/// segment, for the converging shapes (cone/pyramid families): the section
/// shrinks linearly from full size at the baseline (`y_base`) to a point at
/// `y_apex` — the height the COMPLETE cone/pyramid would reach (specified
/// semantics: plain shapes converge at the value; `…ToMax` shapes are the
/// full shape aimed at the axis maximum, truncated at the value). A
/// degenerate (zero-height) complete shape degrades to a plain prism section.
fn taper_factors(y0: f64, y1: f64, y_base: f64, y_apex: f64) -> (f64, f64) {
    let d = y_apex - y_base;
    if d.abs() < 1e-9 {
        return (1.0, 1.0);
    }
    (
        ((y_apex - y0) / d).clamp(0.0, 1.0),
        ((y_apex - y1) / d).clamp(0.0, 1.0),
    )
}

/// One tapered bar segment (cone/pyramid families): its geometry plus which
/// end caps are EXTERNAL. Internal stack junctions suppress the cap — it
/// would leak a lightened crescent past the next segment's tube — while the
/// outer base (at the baseline end) and the terminal plateau of a `…ToMax`
/// shape are kept. A pointed apex (f ≈ 0) never gets a cap either way.
struct TaperedSeg {
    /// Front rect in local units `(x0, y0, x1, y1)`.
    rect: (f64, f64, f64, f64),
    z_back: f64,
    z_front: f64,
    /// Cross-section multipliers at `y0`/`y1` (0 = the apex).
    taper: (f64, f64),
    /// Cap permissions `(bottom, top)` — see `render_bar3d`.
    caps: (bool, bool),
}

/// The blocks of a pyramid or truncated pyramid: straight-edged tapering
/// faces (side, end caps, front), in the box prisms' emission order. The
/// section tapers in BOTH x and z, like a box that shrinks to its tip.
fn pyramid_blocks(proj: &BarProj, seg: &TaperedSeg, side_x0: bool, color: [f64; 3]) -> Vec<Block> {
    let (x0, y0, x1, y1) = seg.rect;
    let (f0, f1) = seg.taper;
    let cx = (x0 + x1) / 2.0;
    let hx = (x1 - x0) / 2.0;
    let zc = (seg.z_back + seg.z_front) / 2.0;
    let hz = (seg.z_front - seg.z_back) / 2.0;
    let p = |x: f64, y: f64, z: f64| proj.project(x, y, z);
    let s = if side_x0 { -1.0 } else { 1.0 };
    let mut blocks = Vec::with_capacity(3);
    // Side face: x = cx + s·hx·f(y), spanning the tapered z extent.
    blocks.push(poly_block(
        &[
            p(cx + s * hx * f0, y0, zc - hz * f0),
            p(cx + s * hx * f0, y0, zc + hz * f0),
            p(cx + s * hx * f1, y1, zc + hz * f1),
            p(cx + s * hx * f1, y1, zc - hz * f1),
        ],
        shade(color, 0.25),
    ));
    // The virtual-y end faces, at the EXTERNAL end(s) facing the camera: the
    // value end (frustum plateau, or the base square of a bar extending away
    // from the baseline) when the +y side shows, the baseline end (the
    // standing base square) when the −y side shows. A pointed tip (f ≈ 0)
    // has none.
    let hi_end = proj.hi_end_visible();
    if seg.caps.1 && f1 > 1e-9 && hi_end {
        blocks.push(poly_block(
            &[
                p(cx - hx * f1, y1, zc + hz * f1),
                p(cx + hx * f1, y1, zc + hz * f1),
                p(cx + hx * f1, y1, zc - hz * f1),
                p(cx - hx * f1, y1, zc - hz * f1),
            ],
            lighten(color, 0.2),
        ));
    }
    if seg.caps.0 && f0 > 1e-9 && !hi_end {
        blocks.push(poly_block(
            &[
                p(cx - hx * f0, y0, zc + hz * f0),
                p(cx + hx * f0, y0, zc + hz * f0),
                p(cx + hx * f0, y0, zc - hz * f0),
                p(cx - hx * f0, y0, zc - hz * f0),
            ],
            lighten(color, 0.2),
        ));
    }
    // Front face: z = zc + hz·f(y).
    blocks.push(poly_block(
        &[
            p(cx - hx * f0, y0, zc + hz * f0),
            p(cx + hx * f0, y0, zc + hz * f0),
            p(cx + hx * f1, y1, zc + hz * f1),
            p(cx - hx * f1, y1, zc + hz * f1),
        ],
        color,
    ));
    blocks
}

/// The blocks of a cone or truncated cone: the lateral surface (one path) and
/// the elliptical cap of the EXTERNAL end whose face is visible — the frustum
/// plateau when the value end faces the camera, the standing base disk when
/// the baseline end does, or the base disk of a cone hanging below the
/// baseline. The radius follows the x width, as for the cylinder.
fn cone_blocks(proj: &BarProj, seg: &TaperedSeg, color: [f64; 3]) -> Vec<Block> {
    let (x0, y0, x1, y1) = seg.rect;
    let (f0, f1) = seg.taper;
    let cx = (x0 + x1) / 2.0;
    let r = (x1 - x0) / 2.0;
    let zc = (seg.z_back + seg.z_front) / 2.0;
    // The projected ellipse of the section circle at height `y`, via the four
    // projected axis points (same documented approximation as the cylinder
    // cap — exact under orthographic projection).
    let ellipse = |y: f64, f: f64| {
        let m = proj.project(cx, y, zc);
        let px0 = proj.project(cx - r * f, y, zc);
        let px1 = proj.project(cx + r * f, y, zc);
        let pz0 = proj.project(cx, y, zc - r * f);
        let pz1 = proj.project(cx, y, zc + r * f);
        (
            m,
            ((px1.0 - px0.0) / 2.0, (px1.1 - px0.1) / 2.0),
            ((pz1.0 - pz0.0) / 2.0, (pz1.1 - pz0.1) / 2.0),
        )
    };
    let (e0, e1) = (ellipse(y0, f0), ellipse(y1, f1));
    let on = |e: ((f64, f64), (f64, f64), (f64, f64)), a: f64| {
        let (m, u, v) = e;
        (
            m.0 + u.0 * a.cos() + v.0 * a.sin(),
            m.1 + u.1 * a.cos() + v.1 * a.sin(),
        )
    };

    // The silhouette tangency angles, as for the cylinder: θ = t0 and t0+π
    // (the visible half is θ ∈ (t0, t0+π)).
    let t0 = proj.tangent0();
    // A cap is drawn only at an EXTERNAL end facing the camera: the value
    // (+y) end when that side shows, the baseline (−y) end from the other.
    let hi_end = proj.hi_end_visible();
    let draw_top = seg.caps.1 && hi_end && f1 > 1e-9;
    let draw_bottom = seg.caps.0 && !hi_end && f0 > 1e-9;
    // At each end: the FAR half-arc when that end's cap is drawn (the tube
    // then tucks under the cap, as for the cylinder top), else the NEAR
    // half-arc (the true silhouette of the lateral surface). A pointed apex
    // (f ≈ 0) collapses to its centre point.
    let mut tube = Vec::new();
    let b0 = on(e0, t0);
    tube.push(PathSeg::Move(b0.0, b0.1));
    if f0 > 1e-9 {
        let (a0, a1) = if draw_bottom {
            (t0, t0 - std::f64::consts::PI)
        } else {
            (t0, t0 + std::f64::consts::PI)
        };
        ellipse_axes_arc(&mut tube, e0.0, e0.1, e0.2, a0, a1);
    }
    let t1 = on(e1, t0 + std::f64::consts::PI);
    tube.push(PathSeg::Line(t1.0, t1.1));
    if f1 > 1e-9 {
        let (a0, a1) = if draw_top {
            (t0 + std::f64::consts::PI, t0 + std::f64::consts::TAU)
        } else {
            (t0 + std::f64::consts::PI, t0)
        };
        ellipse_axes_arc(&mut tube, e1.0, e1.1, e1.2, a0, a1);
    }
    tube.push(PathSeg::Close);

    let mut blocks = vec![shape_block(tube, Some(color), None, 0.0)];
    // The visible cap(s), drawn over the tube (which reaches under them).
    for (draw, e) in [(draw_bottom, e0), (draw_top, e1)] {
        if draw {
            let start = on(e, 0.0);
            let mut cap = vec![PathSeg::Move(start.0, start.1)];
            ellipse_axes_arc(&mut cap, e.0, e.1, e.2, 0.0, std::f64::consts::TAU);
            cap.push(PathSeg::Close);
            blocks.push(shape_block(cap, Some(lighten(color, 0.2)), None, 0.0));
        }
    }
    blocks
}

/// The blocks of a cylinder prism: a constant-section tube with one
/// elliptical cap at the visible EXTERNAL end. That is exactly a cone with
/// taper (1, 1), so this delegates — `cone_blocks` already picks the visible
/// cap (value end or baseline end) and the adapted silhouette arc on both
/// sides of the camera.
fn cylinder_prism_blocks(
    proj: &BarProj,
    rect: (f64, f64, f64, f64),
    z_back: f64,
    z_front: f64,
    color: [f64; 3],
) -> Vec<Block> {
    let seg = TaperedSeg {
        rect,
        z_back,
        z_front,
        taper: (1.0, 1.0),
        caps: (true, true),
    };
    cone_blocks(proj, &seg, color)
}

/// Render a `bar3DChart`: clustered (series along Z, series 0 in front) or
/// stacked/percentStacked (accumulated along the value axis, one shared depth
/// row) prisms, painter-sorted far → near, over the walls and projected axes.
/// `barDir=bar` runs the SAME geometries through the oriented [`BarProj`]
/// adapter — every `c:shape` renders natively in both directions.
pub(crate) fn render_bar3d(chart: &Chart, out: &mut Vec<Block>) {
    let cats = chart.categories();
    let n_cat = chart.cat_count().max(1);
    let n_ser = chart.series.len();
    if n_ser == 0 {
        return;
    }
    let view = chart.view3d.unwrap_or_default();
    let (x0, y0, w, h) = plot_rect();
    let proj = Projection::new(&view, (x0, y0, w, h));
    let horizontal = matches!(chart.bar3d_dir.unwrap_or_default(), Bar3DDir::Bar);
    let bproj = BarProj::new(&proj, horizontal);
    let stacked = matches!(chart.grouping, Grouping::Stacked | Grouping::PercentStacked);
    let percent = matches!(chart.grouping, Grouping::PercentStacked);
    let (lo, hi) = if percent {
        (0.0, 1.0)
    } else {
        value_range(chart)
    };
    draw_walls_axes(chart, &proj, lo, hi, out, horizontal);

    let (hh, zd) = (proj.hh, proj.zd);
    let gap_w = chart.gap_width_pct.unwrap_or(150.0).max(0.0);
    let gap_d = chart.gap_depth_pct.unwrap_or(150.0).max(0.0);
    let overlap = chart
        .overlap_pct
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
        .clamp(-100.0, 100.0)
        / 100.0;
    let slot = w / n_cat as f64;
    let bw = slot / (1.0 + gap_w / 100.0);
    let span = (hi - lo).max(f64::MIN_POSITIVE);
    let mapv = |v: f64| (v - lo) / span * hh;
    let y_base = mapv(0.0_f64.clamp(lo, hi));
    let shape = chart.bar3d_shape.unwrap_or_default();
    let side_x0 = bproj.side_x0();
    let normv = |raw: f64, ci: usize| {
        if percent {
            let tot: f64 = chart
                .series
                .iter()
                .map(|s2| s2.values.get(ci).copied().unwrap_or(0.0).abs())
                .sum();
            if tot > 0.0 {
                raw / tot
            } else {
                0.0
            }
        } else {
            raw
        }
    };
    // Per-category stack totals (positive, negative) in plotted units: plain
    // cone/pyramid stacks taper toward the top of the WHOLE stack, so the
    // totals are needed before the segments are drawn.
    let mut stack_top = vec![(0.0_f64, 0.0_f64); n_cat];
    // First/last NON-ZERO segment indices per sign, per category —
    // [first_pos, last_pos, first_neg, last_neg]. A stacked segment's end is
    // EXTERNAL (baseline base or terminal plateau) only at these positions;
    // internal junction caps are suppressed.
    let mut seg_ends = vec![[usize::MAX; 4]; n_cat];
    if stacked {
        for (ci, (st, ends)) in stack_top.iter_mut().zip(seg_ends.iter_mut()).enumerate() {
            for (si, s2) in chart.series.iter().enumerate() {
                let v = normv(s2.values.get(ci).copied().unwrap_or(0.0), ci);
                if v >= 0.0 {
                    st.0 += v;
                } else {
                    st.1 += v;
                }
                if v > 0.0 {
                    if ends[0] == usize::MAX {
                        ends[0] = si;
                    }
                    ends[1] = si;
                } else if v < 0.0 {
                    if ends[2] == usize::MAX {
                        ends[2] = si;
                    }
                    ends[3] = si;
                }
            }
        }
    }

    // Painter primitives: (depth key, blocks in emission order).
    let mut prims: Vec<(f64, Vec<Block>)> = Vec::new();
    // Data labels: (text, canvas x, canvas Y-up y, at the +value end).
    let mut labels: Vec<(String, f64, f64, bool)> = Vec::new();
    // Stacked accumulation bases (positive, negative), per category.
    let mut acc = vec![(0.0_f64, 0.0_f64); n_cat];
    for (si, s) in chart.series.iter().enumerate() {
        let color = series_color(si);
        // Depth row: clustered ⇒ one row per series (series 0 in front);
        // stacked ⇒ a single row shared by every series. The PHYSICAL bounds
        // convert to virtual z via z/ky in horizontal mode (the adapter then
        // maps them back onto the same physical extent — see `BarProj`).
        let (z_back, z_front) = if stacked {
            let t = zd / (1.0 + gap_d / 100.0);
            ((zd - t) / 2.0, (zd + t) / 2.0)
        } else {
            // Keep the default path bit-identical. Otherwise compute the centre
            // spacing directly from the physical depth so gapDepth cannot
            // create a 0 × infinity product; thickness keeps rows in bounds.
            let depth_gap = 1.0 + gap_d / 100.0;
            let (row, t) = if overlap == 0.0 {
                let row = zd / n_ser as f64;
                (row, row / depth_gap)
            } else {
                let denom = n_ser as f64 - (n_ser - 1) as f64 * overlap;
                (zd * (1.0 - overlap) / denom, zd / (depth_gap * denom))
            };
            let z_front = zd - row * si as f64;
            (z_front - t, z_front)
        };
        let (z_back, z_front) = if horizontal {
            (z_back / bproj.ky, z_front / bproj.ky)
        } else {
            (z_back, z_front)
        };
        let z_mid = (z_back + z_front) / 2.0;
        for (ci, acc_ci) in acc.iter_mut().enumerate() {
            let raw = s.values.get(ci).copied().unwrap_or(0.0);
            let v = normv(raw, ci);
            let (yb, yt) = if stacked {
                if v >= 0.0 {
                    let y0 = mapv(acc_ci.0);
                    acc_ci.0 += v;
                    (y0, mapv(acc_ci.0))
                } else {
                    let y0 = mapv(acc_ci.1);
                    acc_ci.1 += v;
                    (mapv(acc_ci.1), y0)
                }
            } else {
                let yv = mapv(v);
                (y_base.min(yv), y_base.max(yv))
            };
            if (yt - yb).abs() < f64::EPSILON {
                continue;
            }
            let cx_slot = slot * (ci as f64 + 0.5);
            let key = bproj.raw_depth(cx_slot, (yb + yt) / 2.0, z_mid);
            let rect = (cx_slot - bw / 2.0, yb, cx_slot + bw / 2.0, yt);
            let blocks = match shape {
                Bar3DShape::Box => box_prism_blocks(&bproj, rect, z_back, z_front, side_x0, color),
                Bar3DShape::Cylinder => cylinder_prism_blocks(&bproj, rect, z_back, z_front, color),
                Bar3DShape::Cone
                | Bar3DShape::ConeToMax
                | Bar3DShape::Pyramid
                | Bar3DShape::PyramidToMax => {
                    // The height the COMPLETE cone/pyramid would reach —
                    // plain shapes converge at the value itself, while
                    // `…ToMax` shapes aim at the axis extreme in the value's
                    // direction and are truncated at the value (ECMA-376).
                    // For stacked plain shapes, one silhouette converging at
                    // the whole stack's top is a documented rendering choice.
                    let y_apex = match shape {
                        Bar3DShape::Cone | Bar3DShape::Pyramid if stacked => {
                            if v >= 0.0 {
                                mapv(stack_top[ci].0)
                            } else {
                                mapv(stack_top[ci].1)
                            }
                        }
                        Bar3DShape::Cone | Bar3DShape::Pyramid => {
                            if v >= 0.0 {
                                yt
                            } else {
                                yb
                            }
                        }
                        _ => {
                            if v >= 0.0 {
                                mapv(hi)
                            } else {
                                mapv(lo)
                            }
                        }
                    };
                    let (f0, f1) = taper_factors(yb, yt, y_base, y_apex);
                    // Which end caps are EXTERNAL. Clustered: both (each bar
                    // stands alone). Stacked: an end at an internal junction
                    // gets no cap; the baseline base and the terminal
                    // plateau stay — for a hanging (negative) stack the
                    // baseline base is the FIRST segment's TOP end.
                    let caps = if !stacked {
                        (true, true)
                    } else if v >= 0.0 {
                        (si == seg_ends[ci][0], si == seg_ends[ci][1])
                    } else {
                        (si == seg_ends[ci][3], si == seg_ends[ci][2])
                    };
                    let seg = TaperedSeg {
                        rect,
                        z_back,
                        z_front,
                        taper: (f0, f1),
                        caps,
                    };
                    if matches!(shape, Bar3DShape::Cone | Bar3DShape::ConeToMax) {
                        cone_blocks(&bproj, &seg, color)
                    } else {
                        pyramid_blocks(&bproj, &seg, side_x0, color)
                    }
                }
            };
            prims.push((key, blocks));
            if let Some(text) = data_label(chart, si, ci, raw, &cats) {
                // In horizontal mode the label anchors at the bar's VALUE
                // end: the +y end of a positive bar, the −y end of a
                // negative one (the right and left ends respectively).
                let y_end = if horizontal && v < 0.0 { yb } else { yt };
                let (lx, ly) = bproj.project(cx_slot, y_end, z_front);
                labels.push((text, lx, ly, v >= 0.0));
            }
        }
    }
    prims.sort_by(|a, b| a.0.total_cmp(&b.0));
    for (_, blocks) in prims {
        out.extend(blocks);
    }
    // Data labels on top of everything.
    let mut placed: Vec<Rect> = Vec::new();
    for (text, lx, ly, positive) in labels {
        if horizontal {
            // Just past the value end (right of a positive bar, left of a
            // negative one), vertically centred on the bar end — the same
            // policy as the 2D horizontal bars, canvas-clamped.
            let y_top = CHART_H - ly - DATA_LABEL_SIZE * 0.7;
            if positive {
                push_data_label(
                    out,
                    &mut placed,
                    &text,
                    (lx + 3.0).min(CHART_W - 48.0),
                    y_top,
                    46.0,
                    Align::Left,
                );
            } else {
                push_data_label(
                    out,
                    &mut placed,
                    &text,
                    (lx - 49.0).max(2.0),
                    y_top,
                    46.0,
                    Align::Right,
                );
            }
        } else {
            push_data_label(
                out,
                &mut placed,
                &text,
                lx - 30.0,
                CHART_H - ly - DATA_LABEL_SIZE * 1.4,
                60.0,
                Align::Center,
            );
        }
    }
    if horizontal {
        // Like the 2D horizontal bars: category title vertical along the left
        // margin, value title centred below the value labels.
        draw_cat_axis_title(chart, out, true);
        draw_val_axis_title_below(chart, out);
    } else {
        draw_cat_axis_title(chart, out, false);
    }
    draw_legend(chart, out, &cats);
}

// ─────────────────────────── line / area planes (3D) ────────────────────────

/// Shared renderer for `line3DChart` and `area3DChart`: one plane per series
/// at its depth-row centre, drawn back → front. (The 3D `gapDepth` spaces
/// depth rows; a line/area plane sits at its row centre, so it has no visible
/// thickness effect here — documented.)
fn render_line_or_area3d(chart: &Chart, out: &mut Vec<Block>, area: bool) {
    let cats = chart.categories();
    let n_cat = chart.cat_count().max(1);
    let n_ser = chart.series.len();
    if n_ser == 0 {
        return;
    }
    let (lo, hi) = value_range(chart);
    let view = chart.view3d.unwrap_or_default();
    let (x0, y0, w, h) = plot_rect();
    let proj = Projection::new(&view, (x0, y0, w, h));
    draw_walls_and_axes(chart, &proj, lo, hi, out);

    let (hh, zd) = (proj.hh, proj.zd);
    let slot = w / n_cat as f64;
    let span = (hi - lo).max(f64::MIN_POSITIVE);
    let mapv = |v: f64| (v - lo) / span * hh;
    let y_base = mapv(0.0_f64.clamp(lo, hi));
    let row = zd / n_ser as f64;
    // Series 0 in front (the Excel convention), one depth row per series.
    let z_of = |si: usize| zd - row * (si as f64 + 0.5);

    let mut order: Vec<usize> = (0..n_ser).collect();
    order.sort_by(|&a, &b| {
        proj.raw_depth(w / 2.0, hh / 2.0, z_of(a))
            .total_cmp(&proj.raw_depth(w / 2.0, hh / 2.0, z_of(b)))
    });

    let mut placed: Vec<Rect> = Vec::new();
    for si in order {
        let s = &chart.series[si];
        let color = series_color(si);
        let z = z_of(si);
        let pts: Vec<(f64, f64)> = s
            .values
            .iter()
            .enumerate()
            .map(|(i, &v)| proj.project(slot * (i as f64 + 0.5), mapv(v), z))
            .collect();
        if pts.is_empty() {
            continue;
        }
        if area {
            // Filled region: along the points, then back along the baseline —
            // same policy as the 2D area (lightened fill, colour outline).
            let b0 = proj.project(slot * 0.5, y_base, z);
            let b1 = proj.project(slot * (pts.len() as f64 - 0.5), y_base, z);
            let mut segs = Vec::with_capacity(pts.len() + 3);
            segs.push(PathSeg::Move(b0.0, b0.1));
            for &(x, y) in &pts {
                segs.push(PathSeg::Line(x, y));
            }
            segs.push(PathSeg::Line(b1.0, b1.1));
            segs.push(PathSeg::Close);
            out.push(shape_block(
                segs,
                Some(lighten(color, 0.45)),
                Some(color),
                1.0,
            ));
        }
        // The polyline itself (always drawn, also atop an area fill).
        if pts.len() >= 2 {
            let mut segs = Vec::with_capacity(pts.len());
            segs.push(PathSeg::Move(pts[0].0, pts[0].1));
            for &(x, y) in &pts[1..] {
                segs.push(PathSeg::Line(x, y));
            }
            out.push(shape_block(segs, None, Some(color), 1.5));
        }
        // Point markers, then data labels.
        for &(x, y) in &pts {
            out.push(marker_shape(x, y, 2.0, color));
        }
        for (i, (&(x, y), &v)) in pts.iter().zip(&s.values).enumerate() {
            if let Some(text) = data_label(chart, si, i, v, &cats) {
                push_data_label(
                    out,
                    &mut placed,
                    &text,
                    x - 20.0,
                    CHART_H - y - 4.0 - DATA_LABEL_SIZE * 1.4,
                    40.0,
                    Align::Center,
                );
            }
        }
    }
    draw_cat_axis_title(chart, out, false);
    draw_legend(chart, out, &cats);
}

/// Render a `line3DChart`: one polyline plane per series along the depth axis.
pub(crate) fn render_line3d(chart: &Chart, out: &mut Vec<Block>) {
    render_line_or_area3d(chart, out, false);
}

/// Render an `area3DChart`: one filled plane per series along the depth axis.
pub(crate) fn render_area3d(chart: &Chart, out: &mut Vec<Block>) {
    render_line_or_area3d(chart, out, true);
}

// ─────────────────────────────── pie3D ──────────────────────────────────────

/// Render a `pie3DChart`: the top face is the exact orthographic ellipse of
/// the tilted disk (`ry = rx·sin(rotX)`); each wedge's side band covers the
/// front (screen-lower) half of its arc; `firstSliceAng` rotates the first
/// slice clockwise from 3 o'clock, as specified.
pub(crate) fn render_pie3d(chart: &Chart, out: &mut Vec<Block>) {
    let series = match chart.series.first() {
        Some(s) if !s.values.is_empty() => s,
        _ => return,
    };
    let values = &series.values;
    let total: f64 = values.iter().map(|v| v.max(0.0)).sum();
    if total <= 0.0 {
        return;
    }
    let view = chart.view3d.unwrap_or_default();
    let (cx, cy, rx, ry, t) = pie_layout(&view, plot_rect());
    let cats: Vec<String> = if !series.categories.is_empty() {
        series.categories.clone()
    } else {
        (1..=values.len()).map(|i| i.to_string()).collect()
    };
    // Screen angles: the pie angle shifted by −rotY (documented convention —
    // the sign chosen so `firstSliceAng` matches Excel's clockwise-from-3h).
    let rot_y = view.rot_y.rem_euclid(360.0).to_radians();
    // 0 = 3 o'clock, clockwise positive (specified), into math-clockwise
    // screen angles (the same convention as the 2D pie).
    let mut a0 = -chart.first_slice_ang.unwrap_or(0.0).to_radians();

    struct Wedge {
        i: usize,
        p0: f64,  // screen angle of the arc start
        p1: f64,  // screen angle of the arc end (p1 < p0)
        key: f64, // painter key: sin of the mid angle (up-screen ⇒ far)
    }
    let mut wedges: Vec<Wedge> = Vec::new();
    for (i, &v) in values.iter().enumerate() {
        let frac = v.max(0.0) / total;
        if frac <= 0.0 {
            continue;
        }
        let a1 = a0 - frac * std::f64::consts::TAU;
        let (p0, p1) = (a0 - rot_y, a1 - rot_y);
        wedges.push(Wedge {
            i,
            p0,
            p1,
            key: ((p0 + p1) / 2.0).sin(),
        });
        a0 = a1;
    }
    // Painter: the far (up-screen) wedges first, tops after the bands.
    wedges.sort_by(|a, b| b.key.total_cmp(&a.key));

    let pt = |p: f64, cyv: f64| (cx + rx * p.cos(), cyv + ry * p.sin());
    let mut placed: Vec<Rect> = Vec::new();

    // Side bands: the arc portions on the screen-lower half (sin φ < 0), i.e.
    // φ ∈ (−π − 2kπ, −2kπ). Up to three windows cover any sweep.
    for wdg in &wedges {
        let color = series_color(wdg.i);
        let (lo, hi) = (wdg.p1, wdg.p0);
        for k in 0..3 {
            let (wlo, whi) = (
                -std::f64::consts::PI - std::f64::consts::TAU * k as f64,
                -std::f64::consts::TAU * k as f64,
            );
            let (a, b) = (lo.max(wlo), hi.min(whi));
            if b - a <= 1e-9 {
                continue;
            }
            let mut segs = vec![PathSeg::Move(pt(a, cy).0, pt(a, cy).1)];
            ellipse_arc_to(&mut segs, cx, cy, rx, ry, a, b);
            let (bx, by) = pt(b, cy - t);
            segs.push(PathSeg::Line(bx, by));
            ellipse_arc_to(&mut segs, cx, cy - t, rx, ry, b, a);
            segs.push(PathSeg::Close);
            out.push(shape_block(segs, Some(shade(color, 0.25)), None, 0.0));
        }
    }
    // Tops.
    for wdg in &wedges {
        let color = series_color(wdg.i);
        let (sx, sy) = pt(wdg.p0, cy);
        let mut segs = vec![PathSeg::Move(cx, cy), PathSeg::Line(sx, sy)];
        ellipse_arc_to(&mut segs, cx, cy, rx, ry, wdg.p0, wdg.p1);
        segs.push(PathSeg::Close);
        out.push(shape_block(segs, Some(color), Some([1.0, 1.0, 1.0]), 0.75));
        // Data label at the mid-arc point (~0.7 radius), like the 2D pie.
        if let Some(text) = data_label(chart, 0, wdg.i, values[wdg.i], &cats) {
            let am = (wdg.p0 + wdg.p1) / 2.0;
            let (lx, ly) = (cx + rx * 0.7 * am.cos(), cy + ry * 0.7 * am.sin());
            push_data_label(
                out,
                &mut placed,
                &text,
                lx - 30.0,
                CHART_H - ly - DATA_LABEL_SIZE * 0.7,
                60.0,
                Align::Center,
            );
        }
    }
    // The legend lists the categories (each is a slice).
    draw_legend_items(&cats, out, series_color);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::chart::parse_chart;
    use crate::model::{BlockKind, Inline, Rect, Shape, Table};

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

    fn rgb_eq(a: [f64; 3], b: [f64; 3]) -> bool {
        a.iter().zip(b.iter()).all(|(x, y)| (x - y).abs() < 1e-9)
    }

    /// A legend swatch is an 8×8 filled rect — never a data face.
    fn is_legend_swatch(s: &Shape) -> bool {
        if s.segments.len() != 5 || !matches!(s.segments.last(), Some(PathSeg::Close)) {
            return false;
        }
        let pts = poly_points(s);
        if pts.len() != 4 {
            return false;
        }
        let (minx, maxx) = (
            pts.iter().map(|p| p.0).fold(f64::INFINITY, f64::min),
            pts.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max),
        );
        let (miny, maxy) = (
            pts.iter().map(|p| p.1).fold(f64::INFINITY, f64::min),
            pts.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max),
        );
        (maxx - minx - 8.0).abs() < 1e-9 && (maxy - miny - 8.0).abs() < 1e-9
    }

    /// Count filled data shapes whose fill equals `c` (legend swatches and
    /// point markers excluded).
    fn filled_with(blocks: &[Block], c: [f64; 3]) -> Vec<&Shape> {
        shapes(blocks)
            .into_iter()
            .filter(|s| s.fill.is_some_and(|f| rgb_eq(f, c)) && !is_legend_swatch(s))
            .collect()
    }

    /// The `(x, y)` points of a closed polygon shape.
    fn poly_points(s: &Shape) -> Vec<(f64, f64)> {
        s.segments
            .iter()
            .filter_map(|seg| match seg {
                PathSeg::Move(x, y) | PathSeg::Line(x, y) => Some((*x, *y)),
                _ => None,
            })
            .collect()
    }

    fn front_centre_distance(blocks: &[Block]) -> f64 {
        let centre = |si: usize| {
            let pts = poly_points(filled_with(blocks, series_color(si))[0]);
            let n = pts.len() as f64;
            (
                pts.iter().map(|p| p.0).sum::<f64>() / n,
                pts.iter().map(|p| p.1).sum::<f64>() / n,
            )
        };
        let (a, b) = (centre(0), centre(1));
        (a.0 - b.0).hypot(a.1 - b.1)
    }

    /// Every segment END point of a shape (curve end points included, control
    /// points excluded) — the outline samples of a curved silhouette.
    fn all_endpoints(s: &Shape) -> Vec<(f64, f64)> {
        s.segments
            .iter()
            .filter_map(|seg| match seg {
                PathSeg::Move(x, y) | PathSeg::Line(x, y) => Some((*x, *y)),
                PathSeg::Cubic(.., x, y) => Some((*x, *y)),
                _ => None,
            })
            .collect()
    }

    /// The x-span of the outline endpoints in a band along the extreme y of
    /// the shape (`top` = the highest band, else the lowest). The band is
    /// generous (25 % of the height + 2 pt) so a shallow cap/base arc is
    /// measured whole, while a converging apex stays isolated.
    fn band_width(pts: &[(f64, f64)], top: bool) -> f64 {
        let ymin = pts.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
        let ymax = pts.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
        let band = (ymax - ymin) * 0.25 + 2.0;
        let edge = if top { ymax } else { ymin };
        let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
        for &(x, y) in pts {
            if (y - edge).abs() <= band {
                lo = lo.min(x);
                hi = hi.max(x);
            }
        }
        if lo > hi {
            return 0.0;
        }
        hi - lo
    }

    /// The x-span of all outline endpoints.
    fn x_span(pts: &[(f64, f64)]) -> f64 {
        let lo = pts.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
        let hi = pts.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
        hi - lo
    }

    fn polygon_area(pts: &[(f64, f64)]) -> f64 {
        let mut a = 0.0;
        for i in 0..pts.len() {
            let (x0, y0) = pts[i];
            let (x1, y1) = pts[(i + 1) % pts.len()];
            a += x0 * y1 - x1 * y0;
        }
        a.abs() / 2.0
    }

    // ── XML builders ────────────────────────────────────────────────────────

    fn ser(name: &str, v0: f64, v1: f64) -> String {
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

    fn bar3d_xml(shape: Option<&str>, grouping: Option<&str>, extras: &str) -> String {
        bar3d_xml_vals(shape, grouping, (10.0, 30.0), (20.0, 15.0), "", extras)
    }

    fn bar3d_xml_vals(
        shape: Option<&str>,
        grouping: Option<&str>,
        v1: (f64, f64),
        v2: (f64, f64),
        view3d: &str,
        extras: &str,
    ) -> String {
        let shape_xml = shape
            .map(|s| format!(r#"<c:shape val="{s}"/>"#))
            .unwrap_or_default();
        let grouping_xml = grouping
            .map(|g| format!(r#"<c:grouping val="{g}"/>"#))
            .unwrap_or_default();
        format!(
            r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea>
    <c:bar3DChart>
      <c:barDir val="col"/>
      {grouping_xml}
      {s1}
      {s2}
      {shape_xml}
      {extras}
    </c:bar3DChart>
  </c:plotArea>{view3d}</c:chart>
</c:chartSpace>"#,
            s1 = ser("S1", v1.0, v1.1),
            s2 = ser("S2", v2.0, v2.1),
        )
    }

    fn chart3d_xml(tag: &str, body: &str, view3d: &str) -> String {
        format!(
            r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea>
    <c:{tag}>
      {body}
    </c:{tag}>
  </c:plotArea>{view3d}</c:chart>
</c:chartSpace>"#
        )
    }

    // ── pure projection tests ───────────────────────────────────────────────

    const PLOT: (f64, f64, f64, f64) = (46.0, 54.0, 422.0, 218.0);

    #[test]
    fn identity_on_zero_rotations() {
        let view = View3D {
            rot_x: 0.0,
            rot_y: 0.0,
            perspective: 0.0,
            r_ang_ax: false,
            ..Default::default()
        };
        let p = Projection::new(&view, PLOT);
        // Box-centred: the box centre maps to (0, 0); offsets are preserved on
        // the z = 0 plane, and z has no effect at zero rotations (ortho).
        let (sx, sy) = p.project_raw(p.w / 2.0 + 10.0, p.hh / 2.0, 0.0);
        assert!((sx - 10.0).abs() < 1e-9 && sy.abs() < 1e-9, "({sx}, {sy})");
        let (sx, sy) = p.project_raw(p.w / 2.0, p.hh / 2.0 + 5.0, 0.0);
        assert!(sx.abs() < 1e-9 && (sy - 5.0).abs() < 1e-9, "({sx}, {sy})");
        let (sx, sy) = p.project_raw(p.w / 2.0 + 10.0, p.hh / 2.0, p.zd);
        assert!((sx - 10.0).abs() < 1e-9 && sy.abs() < 1e-9, "({sx}, {sy})");
    }

    #[test]
    fn top_view_flattens_front_face() {
        // rotX = 90° looks straight down: the front face (z = const) has no
        // projected area — discriminates broken elevation handling.
        let view = View3D {
            rot_x: 90.0,
            rot_y: 0.0,
            perspective: 0.0,
            r_ang_ax: false,
            ..Default::default()
        };
        let p = Projection::new(&view, PLOT);
        let pts: Vec<(f64, f64)> = [(0.0, 0.0), (p.w, 0.0), (p.w, p.hh), (0.0, p.hh)]
            .iter()
            .map(|&(x, y)| p.project_raw(x, y, p.zd))
            .collect();
        assert!(
            polygon_area(&pts) < 1e-9,
            "front face area at rotX=90: {}",
            polygon_area(&pts)
        );
    }

    #[test]
    fn rot_y_180_inverts_painter_order() {
        let mut view = View3D {
            rot_x: 15.0,
            rot_y: 0.0,
            perspective: 0.0,
            r_ang_ax: false,
            ..Default::default()
        };
        let p = Projection::new(&view, PLOT);
        let (near, far) = (
            p.raw_depth(p.w / 2.0, p.hh / 2.0, p.zd),
            p.raw_depth(p.w / 2.0, p.hh / 2.0, 0.0),
        );
        assert!(near > far, "rotY=0: high z is nearer ({near} vs {far})");
        view.rot_y = 180.0;
        let p = Projection::new(&view, PLOT);
        let (near, far) = (
            p.raw_depth(p.w / 2.0, p.hh / 2.0, p.zd),
            p.raw_depth(p.w / 2.0, p.hh / 2.0, 0.0),
        );
        assert!(near < far, "rotY=180: order inverts ({near} vs {far})");
    }

    #[test]
    fn oblique_rangax_uses_fixed_depth_vector() {
        let view = View3D {
            rot_x: 15.0,
            rot_y: 90.0,        // ignored in rAngAx mode
            perspective: 100.0, // ignored too
            r_ang_ax: true,
            ..Default::default()
        };
        let p = Projection::new(&view, PLOT);
        let (x0, y0) = p.project_raw(0.0, 0.0, 0.0);
        let (x1, y1) = p.project_raw(0.0, 0.0, p.zd);
        let f = std::f64::consts::FRAC_1_SQRT_2;
        // The calibrated fixed depth vector: (zd·cos45°, zd·sin45°) at the
        // default rotX=15 (vertical part scales with rotX/15).
        assert!(
            (x1 - x0 - p.zd * f).abs() < 1e-9 && (y1 - y0 - p.zd * f).abs() < 1e-9,
            "oblique depth vector: ({}, {}) vs ({}, {})",
            x1 - x0,
            y1 - y0,
            p.zd * f,
            p.zd * f
        );
        // rotY truly ignored: the same vector with rotY=0.
        let view0 = View3D { rot_y: 0.0, ..view };
        let p0 = Projection::new(&view0, PLOT);
        let (a0, b0) = p0.project_raw(0.0, 0.0, 0.0);
        let (a1, b1) = p0.project_raw(0.0, 0.0, p0.zd);
        assert!(
            (a1 - a0 - (x1 - x0)).abs() < 1e-9 && (b1 - b0 - (y1 - y0)).abs() < 1e-9,
            "rAngAx ignores rotY"
        );
    }

    #[test]
    fn perspective_magnifies_near_points() {
        let view = View3D {
            rot_x: 0.0,
            rot_y: 0.0,
            perspective: 30.0,
            r_ang_ax: false,
            ..Default::default()
        };
        let p = Projection::new(&view, PLOT);
        let (sx, _) = p.project_raw(p.w / 2.0 + 10.0, p.hh / 2.0, p.zd);
        assert!(
            sx > 10.0 + 1e-9,
            "a point at the front (z = zd) is magnified: {sx}"
        );
        // perspective=0 ⇒ exactly the orthographic offset.
        let ortho = View3D {
            perspective: 0.0,
            ..view
        };
        let p = Projection::new(&ortho, PLOT);
        let (sx, _) = p.project_raw(p.w / 2.0 + 10.0, p.hh / 2.0, p.zd);
        assert!((sx - 10.0).abs() < 1e-9, "orthographic: {sx}");
    }

    #[test]
    fn pie_ellipse_flattens_with_elevation() {
        let (rx, ry) = pie_radii(100.0, 15.0);
        assert!((rx - 100.0).abs() < 1e-9, "rx unchanged: {rx}");
        assert!(ry < rx, "ry < rx at elevation 15°: {ry}");
        assert!(
            (ry - 100.0 * 15.0_f64.to_radians().sin()).abs() < 1e-9,
            "ry = r·sin: {ry}"
        );
        let (rx, ry) = pie_radii(100.0, 90.0);
        assert!((ry - rx).abs() < 1e-9, "top view: full circle");
        let (_, ry) = pie_radii(100.0, 0.0);
        assert!(ry > 0.0, "never a zero-height ellipse: {ry}");
    }

    #[test]
    fn shade_darkens_toward_black() {
        assert!(rgb_eq(shade([0.8, 0.4, 0.2], 0.25), [0.6, 0.3, 0.15]));
        assert!(rgb_eq(shade([0.5, 0.5, 0.5], 1.0), [0.0, 0.0, 0.0]));
    }

    // ── integration: XML → blocks ───────────────────────────────────────────

    #[test]
    fn bar3d_clustered_prisms_exact() {
        let blocks = parse_chart(&bar3d_xml(None, None, ""));
        let texts = label_texts(&blocks);
        assert!(
            !texts.iter().any(|t| t.contains("not rendered")),
            "rendered natively: {texts:?}"
        );
        let (c0, c1) = (series_color(0), series_color(1));
        // 4 prisms (2 series × 2 categories) × 3 faces = 12 filled shapes:
        // fronts in the series colour, tops lightened, sides shaded.
        assert_eq!(filled_with(&blocks, c0).len(), 2, "series 0 fronts");
        assert_eq!(filled_with(&blocks, c1).len(), 2, "series 1 fronts");
        assert_eq!(
            filled_with(&blocks, lighten(c0, 0.2)).len(),
            2,
            "series 0 tops"
        );
        assert_eq!(
            filled_with(&blocks, lighten(c1, 0.2)).len(),
            2,
            "series 1 tops"
        );
        assert_eq!(
            filled_with(&blocks, shade(c0, 0.25)).len(),
            2,
            "series 0 sides"
        );
        assert_eq!(
            filled_with(&blocks, shade(c1, 0.25)).len(),
            2,
            "series 1 sides"
        );
        // Box shapes: straight edges only (no curves anywhere).
        assert!(
            filled_with(&blocks, c0).iter().all(|s| !s
                .segments
                .iter()
                .any(|seg| matches!(seg, PathSeg::Cubic(..)))),
            "box prisms have no curves"
        );
        // Front faces are projected quads (Move + 3 Line + Close).
        assert!(
            filled_with(&blocks, c0)
                .iter()
                .all(|s| s.segments.len() == 5
                    && matches!(s.segments[0], PathSeg::Move(..))
                    && matches!(s.segments[4], PathSeg::Close)),
            "front faces are quads"
        );
        // Legend + accessible table carry the data.
        assert!(texts.iter().any(|t| t == "S1"), "legend S1: {texts:?}");
        assert!(texts.iter().any(|t| t == "S2"), "legend S2: {texts:?}");
        let cells = table_cell_texts(&blocks);
        assert!(cells.iter().any(|c| c == "30"), "data preserved: {cells:?}");
    }

    #[test]
    fn bar3d_cylinder_front_is_curved() {
        let blocks = parse_chart(&bar3d_xml(Some("cylinder"), None, ""));
        let (c0, c1) = (series_color(0), series_color(1));
        // The cylinder's front tube contains the cap arc (cubic Béziers).
        for c in [c0, c1] {
            let fronts: Vec<_> = filled_with(&blocks, c);
            assert_eq!(fronts.len(), 2, "one tube front per category");
            assert!(
                fronts.iter().all(|s| s
                    .segments
                    .iter()
                    .any(|seg| matches!(seg, PathSeg::Cubic(..)))),
                "curved cylinder front"
            );
        }
        // The elliptical cap is drawn too (lightened, curved).
        assert!(
            filled_with(&blocks, lighten(c0, 0.2)).iter().any(|s| s
                .segments
                .iter()
                .any(|seg| matches!(seg, PathSeg::Cubic(..)))),
            "elliptical cap"
        );
    }

    #[test]
    fn bar3d_stacked_shares_one_depth_row() {
        let blocks = parse_chart(&bar3d_xml(None, Some("stacked"), ""));
        let (c0, c1) = (series_color(0), series_color(1));
        let fronts0 = filled_with(&blocks, c0);
        let fronts1 = filled_with(&blocks, c1);
        assert_eq!(fronts0.len(), 2);
        assert_eq!(fronts1.len(), 2);
        // Each series-1 prism sits exactly on its series-0 counterpart: the
        // bottom edge of the upper prism's front face IS the top edge of the
        // lower one's (identical projected points — the shared depth row).
        // (X ranges alone would NOT discriminate: under perspective the upper
        // prism's x shifts with its height — the shared edge is the proof.)
        // points: A=(x0,y0) B=(x1,y0) C=(x1,y1) D=(x0,y1) of the front quad.
        for f0 in &fronts0 {
            let p0 = poly_points(f0);
            let f1 = fronts1
                .iter()
                .map(|f| poly_points(f))
                .find(|p1| {
                    (p1[0].0 - p0[3].0).abs() < 1e-6
                        && (p1[0].1 - p0[3].1).abs() < 1e-6
                        && (p1[1].0 - p0[2].0).abs() < 1e-6
                        && (p1[1].1 - p0[2].1).abs() < 1e-6
                })
                .unwrap_or_else(|| panic!("a stacked prism shares the depth row: {p0:?}"));
            assert_eq!(f1.len(), 4, "quad front face");
        }
    }

    #[test]
    fn bar3d_cone_converges_to_a_tip() {
        let blocks = parse_chart(&bar3d_xml(Some("cone"), None, ""));
        let texts = label_texts(&blocks);
        assert!(
            !texts.iter().any(|t| t.contains("not rendered")),
            "rendered natively, no fallback: {texts:?}"
        );
        let (c0, c1) = (series_color(0), series_color(1));
        for c in [c0, c1] {
            let fronts = filled_with(&blocks, c);
            assert_eq!(fronts.len(), 2, "one cone side per category");
            for f in fronts {
                let pts = all_endpoints(f);
                assert!(
                    pts.iter().all(|p| p.0.is_finite() && p.1.is_finite()),
                    "no NaN/degenerate points: {pts:?}"
                );
                // A true cone: the silhouette collapses to a single apex
                // point at the top — a cylinder's top edge would span the
                // full width.
                let top = band_width(&pts, true);
                let base = band_width(&pts, false);
                assert!(
                    top < 0.5,
                    "converging tip (not a cylinder): top width {top}"
                );
                assert!(base > 1.0, "wide circular base: {base}");
                // The circular base projects to a curve — a pyramid would be
                // all straight edges.
                assert!(
                    f.segments
                        .iter()
                        .any(|seg| matches!(seg, PathSeg::Cubic(..))),
                    "curved base arc: {:?}",
                    f.segments
                );
            }
        }
        let cells = table_cell_texts(&blocks);
        assert!(cells.iter().any(|c| c == "30"), "data preserved: {cells:?}");
    }

    #[test]
    fn bar3d_cone_to_max_is_a_frustum() {
        // Axis max = 25 (S2's second value): every S1 bar is strictly below
        // it, hence a truncated frustum; the axis-max bar is a full cone.
        let blocks = parse_chart(&bar3d_xml_vals(
            Some("coneToMax"),
            None,
            (10.0, 20.0),
            (15.0, 25.0),
            "",
            "",
        ));
        let texts = label_texts(&blocks);
        assert!(
            !texts.iter().any(|t| t.contains("not rendered")),
            "rendered natively: {texts:?}"
        );
        let c0 = series_color(0);
        let fronts = filled_with(&blocks, c0);
        assert_eq!(fronts.len(), 2, "frustum sides");
        let mut by_height: Vec<(f64, f64)> = fronts
            .iter()
            .map(|f| {
                let pts = all_endpoints(f);
                let ymin = pts.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
                let ymax = pts.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
                (ymax - ymin, band_width(&pts, true))
            })
            .collect();
        by_height.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (i, f) in fronts.iter().enumerate() {
            let pts = all_endpoints(f);
            let top = band_width(&pts, true);
            let base = band_width(&pts, false);
            assert!(
                top > 0.5,
                "truncated tip (a cone would be pointed), front {i}: {top}"
            );
            assert!(
                top < base * 0.95,
                "tapered (not a cylinder), front {i}: {top} vs {base}"
            );
        }
        // The truncation tracks the value (the full cone would reach the axis
        // max): the taller bar has the narrower flat tip.
        let (_, short_tip) = by_height[0];
        let (_, tall_tip) = by_height[1];
        assert!(
            tall_tip < short_tip - 1.0,
            "tip width tracks the value: tall {tall_tip} vs short {short_tip}"
        );
        // The flat tip shows its elliptical cap from above (curved, lightened).
        let caps = filled_with(&blocks, lighten(c0, 0.2));
        assert_eq!(caps.len(), 2, "one tip cap per frustum");
        assert!(
            caps.iter().all(|s| s
                .segments
                .iter()
                .any(|seg| matches!(seg, PathSeg::Cubic(..)))),
            "curved tip caps"
        );
        // S2 spans 15 and 25 (= the axis max): one frustum, one full cone.
        let tips1: Vec<f64> = filled_with(&blocks, series_color(1))
            .iter()
            .map(|f| band_width(&all_endpoints(f), true))
            .collect();
        assert_eq!(tips1.len(), 2);
        assert!(
            tips1.iter().any(|&t| t < 0.5),
            "the axis-max bar is a full cone: {tips1:?}"
        );
        assert!(
            tips1.iter().any(|&t| t > 0.5),
            "the shorter bar is truncated: {tips1:?}"
        );
    }

    #[test]
    fn bar3d_pyramid_straight_edges_converge() {
        let blocks = parse_chart(&bar3d_xml(Some("pyramid"), None, ""));
        let texts = label_texts(&blocks);
        assert!(
            !texts.iter().any(|t| t.contains("not rendered")),
            "rendered natively: {texts:?}"
        );
        let (c0, c1) = (series_color(0), series_color(1));
        for c in [c0, c1] {
            let fronts = filled_with(&blocks, c);
            assert_eq!(fronts.len(), 2, "pyramid front faces");
            for f in &fronts {
                // Straight edges only — a cone would carry Béziers.
                assert!(
                    !f.segments
                        .iter()
                        .any(|seg| matches!(seg, PathSeg::Cubic(..))),
                    "pyramids have straight edges only: {:?}",
                    f.segments
                );
                let pts = all_endpoints(f);
                assert!(
                    pts.iter().all(|p| p.0.is_finite() && p.1.is_finite()),
                    "no NaN/degenerate points: {pts:?}"
                );
                assert!(band_width(&pts, true) < 0.5, "converging apex");
                assert!(band_width(&pts, false) > 1.0, "wide square base");
            }
            // The shaded side face is a straight-edged triangle/trapezoid too.
            let sides = filled_with(&blocks, shade(c, 0.25));
            assert_eq!(sides.len(), 2, "pyramid side faces");
            assert!(
                sides.iter().all(|s| !s
                    .segments
                    .iter()
                    .any(|seg| matches!(seg, PathSeg::Cubic(..)))),
                "straight side faces"
            );
        }
        let cells = table_cell_texts(&blocks);
        assert!(cells.iter().any(|c| c == "30"), "data preserved: {cells:?}");
    }

    #[test]
    fn bar3d_pyramid_to_max_keeps_a_flat_top() {
        let blocks = parse_chart(&bar3d_xml_vals(
            Some("pyramidToMax"),
            None,
            (10.0, 20.0),
            (15.0, 25.0),
            "",
            "",
        ));
        let texts = label_texts(&blocks);
        assert!(
            !texts.iter().any(|t| t.contains("not rendered")),
            "rendered natively: {texts:?}"
        );
        let c0 = series_color(0);
        let fronts = filled_with(&blocks, c0);
        assert_eq!(fronts.len(), 2, "frustum front faces");
        for (i, f) in fronts.iter().enumerate() {
            assert!(
                !f.segments
                    .iter()
                    .any(|seg| matches!(seg, PathSeg::Cubic(..))),
                "straight edges, front {i}"
            );
            let pts = all_endpoints(f);
            let top = band_width(&pts, true);
            let base = band_width(&pts, false);
            assert!(
                top > 0.5,
                "flat top (a full pyramid would be pointed), front {i}: {top}"
            );
            assert!(
                top < base * 0.95,
                "tapered (not a box), front {i}: {top} vs {base}"
            );
        }
        // A small flat top face (lightened quad), strictly narrower than the
        // front base — a box's top face would span the full front width.
        let tops = filled_with(&blocks, lighten(c0, 0.2));
        assert_eq!(tops.len(), 2, "flat top faces");
        for t in &tops {
            assert!(
                !t.segments
                    .iter()
                    .any(|seg| matches!(seg, PathSeg::Cubic(..))),
                "straight top face"
            );
            assert!(x_span(&all_endpoints(t)) > 0.5, "non-degenerate top face");
        }
        let max_top = tops
            .iter()
            .map(|t| x_span(&all_endpoints(t)))
            .fold(0.0_f64, f64::max);
        let max_base = fronts
            .iter()
            .map(|f| band_width(&all_endpoints(f), false))
            .fold(0.0_f64, f64::max);
        assert!(
            max_top < max_base * 0.7,
            "tapered flat tops (not a box): {max_top} vs {max_base}"
        );
    }

    #[test]
    fn bar3d_cone_negative_points_down() {
        let blocks = parse_chart(&bar3d_xml_vals(
            Some("cone"),
            None,
            (-20.0, 10.0),
            (15.0, 5.0),
            "",
            "",
        ));
        let texts = label_texts(&blocks);
        assert!(
            !texts.iter().any(|t| t.contains("not rendered")),
            "rendered natively: {texts:?}"
        );
        let c0 = series_color(0);
        let fronts = filled_with(&blocks, c0);
        assert_eq!(fronts.len(), 2, "both bars rendered");
        // The negative bar hangs below the baseline, apex pointing DOWN; the
        // positive one points up.
        let (mut up, mut down) = (0, 0);
        for f in &fronts {
            let pts = all_endpoints(f);
            assert!(
                pts.iter().all(|p| p.0.is_finite() && p.1.is_finite()),
                "no NaN/degenerate points: {pts:?}"
            );
            if band_width(&pts, true) < 0.5 {
                up += 1;
            }
            if band_width(&pts, false) < 0.5 {
                down += 1;
            }
        }
        assert_eq!((up, down), (1, 1), "one cone up, one cone down");
        // The hanging cone's base disk sits at the baseline facing up: visible
        // from the default above-camera as one curved lightened cap. The
        // upward cone has no cap (pointed tip).
        let caps = filled_with(&blocks, lighten(c0, 0.2));
        assert_eq!(caps.len(), 1, "base disk of the hanging cone");
        assert!(
            caps[0]
                .segments
                .iter()
                .any(|seg| matches!(seg, PathSeg::Cubic(..))),
            "curved base disk"
        );
    }

    #[test]
    fn bar3d_cone_stacked_shares_one_silhouette() {
        let blocks = parse_chart(&bar3d_xml(Some("cone"), Some("stacked"), ""));
        let texts = label_texts(&blocks);
        assert!(
            !texts.iter().any(|t| t.contains("not rendered")),
            "rendered natively: {texts:?}"
        );
        let lower = filled_with(&blocks, series_color(0));
        let upper = filled_with(&blocks, series_color(1));
        assert_eq!(lower.len(), 2, "lower stack segments");
        assert_eq!(upper.len(), 2, "upper stack segments");
        // One cone silhouette per category: the lower segment is a frustum
        // band (it must NOT be its own little cone)…
        for f in &lower {
            let pts = all_endpoints(f);
            assert!(
                band_width(&pts, true) > 0.5,
                "lower segment is a frustum band, not its own cone"
            );
        }
        // …and the upper segment ends in the shared cone's tip.
        for f in &upper {
            let pts = all_endpoints(f);
            assert!(
                band_width(&pts, true) < 0.5,
                "the stack ends in one cone tip"
            );
            assert!(
                band_width(&pts, false) > 0.5,
                "the upper segment sits on the lower one"
            );
        }
        // Silhouette continuity: the lower segment's top width equals the
        // upper segment's bottom width (the shared edge circle).
        for f0 in &lower {
            let w0 = band_width(&all_endpoints(f0), true);
            assert!(
                upper
                    .iter()
                    .any(|f1| (band_width(&all_endpoints(f1), false) - w0).abs() < 1.0),
                "a shared edge of width {w0}"
            );
        }
    }

    #[test]
    fn bar3d_cone_to_max_zero_and_axis_max_no_degeneracy() {
        // v=0: the bar is skipped; v = the axis max with coneToMax: a full
        // cone (zero-radius tip). Neither must produce NaN or stray shapes.
        let blocks = parse_chart(&bar3d_xml_vals(
            Some("coneToMax"),
            None,
            (0.0, 25.0),
            (15.0, 25.0),
            "",
            "",
        ));
        assert_eq!(
            filled_with(&blocks, series_color(0)).len(),
            1,
            "the zero bar is skipped, the axis-max bar is a full cone"
        );
        for s in shapes(&blocks) {
            for p in all_endpoints(s) {
                assert!(
                    p.0.is_finite() && p.1.is_finite(),
                    "no NaN/degenerate points: {:?}",
                    s.segments
                );
            }
        }
    }

    #[test]
    fn bar3d_cone_stacked_suppresses_internal_caps() {
        // Review repro: big lower segment, tiny junction — the lower
        // segment's lightened tip cap must NOT leak a crescent past the upper
        // tube. Internal stack junctions draw no cap at all; both stacks end
        // in a pointed tip here, so NO lightened cap may remain.
        let blocks = parse_chart(&bar3d_xml_vals(
            Some("cone"),
            Some("stacked"),
            (100.0, 1.0),
            (50.0, 1.0),
            "",
            "",
        ));
        for c in [series_color(0), series_color(1)] {
            assert!(
                filled_with(&blocks, lighten(c, 0.2)).is_empty(),
                "no cap at internal stack junctions"
            );
        }
        // The bars themselves are still rendered (tubes in the series colour).
        assert_eq!(filled_with(&blocks, series_color(0)).len(), 2);
        assert_eq!(filled_with(&blocks, series_color(1)).len(), 2);
    }

    #[test]
    fn bar3d_pyramid_stacked_suppresses_internal_caps() {
        let blocks = parse_chart(&bar3d_xml_vals(
            Some("pyramid"),
            Some("stacked"),
            (100.0, 1.0),
            (50.0, 1.0),
            "",
            "",
        ));
        for c in [series_color(0), series_color(1)] {
            assert!(
                filled_with(&blocks, lighten(c, 0.2)).is_empty(),
                "no flat top face at internal stack junctions"
            );
        }
        assert_eq!(filled_with(&blocks, series_color(0)).len(), 2);
        assert_eq!(filled_with(&blocks, series_color(1)).len(), 2);
    }

    #[test]
    fn bar3d_cone_to_max_stacked_keeps_terminal_plateau() {
        // coneToMax stacked: the axis max (150) exceeds category B's stack
        // (2), so B's LAST segment keeps its legitimate terminal plateau —
        // while series 0's junction caps stay suppressed.
        let blocks = parse_chart(&bar3d_xml_vals(
            Some("coneToMax"),
            Some("stacked"),
            (100.0, 1.0),
            (50.0, 1.0),
            "",
            "",
        ));
        assert_eq!(
            filled_with(&blocks, lighten(series_color(0), 0.2)).len(),
            0,
            "junction caps suppressed"
        );
        let caps1 = filled_with(&blocks, lighten(series_color(1), 0.2));
        assert_eq!(caps1.len(), 1, "one terminal plateau (category B)");
        assert!(
            caps1[0]
                .segments
                .iter()
                .any(|seg| matches!(seg, PathSeg::Cubic(..))),
            "curved plateau cap"
        );
    }

    #[test]
    fn bar3d_cone_stacked_negative_keeps_baseline_disk() {
        // A hanging stack: the FIRST (baseline-adjacent) segment's top end is
        // an OUTER base facing up — its disk stays visible from the default
        // above-camera. The later segment's junction cap is internal and
        // goes away; the pointed bottom tip invents no cap either.
        let blocks = parse_chart(&bar3d_xml_vals(
            Some("cone"),
            Some("stacked"),
            (-100.0, -1.0),
            (-50.0, -1.0),
            "",
            "",
        ));
        let caps0 = filled_with(&blocks, lighten(series_color(0), 0.2));
        assert_eq!(
            caps0.len(),
            2,
            "baseline disks of the first hanging segment"
        );
        assert!(
            caps0.iter().all(|s| s
                .segments
                .iter()
                .any(|seg| matches!(seg, PathSeg::Cubic(..)))),
            "curved baseline disks"
        );
        assert_eq!(
            filled_with(&blocks, lighten(series_color(1), 0.2)).len(),
            0,
            "junction cap suppressed, no cap invented at the apex"
        );
    }

    #[test]
    fn bar3d_cone_percent_stacked_suppresses_internal_caps() {
        let blocks = parse_chart(&bar3d_xml_vals(
            Some("cone"),
            Some("percentStacked"),
            (100.0, 1.0),
            (50.0, 1.0),
            "",
            "",
        ));
        for c in [series_color(0), series_color(1)] {
            assert!(
                filled_with(&blocks, lighten(c, 0.2)).is_empty(),
                "no cap at internal stack junctions (percentStacked)"
            );
        }
        assert_eq!(filled_with(&blocks, series_color(0)).len(), 2);
    }

    #[test]
    fn bar3d_pyramid_from_below_shows_its_base() {
        // rotX = −60° (camera below): the square BASE (y0) of every full
        // pyramid faces the camera and must be drawn, like the cone's disk.
        let view =
            r#"<c:view3D><c:rotX val="-60"/><c:rotY val="20"/><c:perspective val="0"/></c:view3D>"#;
        let blocks = parse_chart(&bar3d_xml_vals(
            Some("pyramid"),
            None,
            (10.0, 30.0),
            (20.0, 15.0),
            view,
            "",
        ));
        let c0 = series_color(0);
        let bases = filled_with(&blocks, lighten(c0, 0.2));
        assert_eq!(bases.len(), 2, "base squares visible from below");
        for b in &bases {
            assert!(
                !b.segments
                    .iter()
                    .any(|seg| matches!(seg, PathSeg::Cubic(..))),
                "straight-edged base"
            );
            let pts = poly_points(b);
            assert!(polygon_area(&pts) > 1.0, "non-degenerate base: {pts:?}");
        }
        assert_eq!(
            filled_with(&blocks, c0).len(),
            2,
            "front faces still rendered"
        );
        for s in shapes(&blocks) {
            for p in all_endpoints(s) {
                assert!(
                    p.0.is_finite() && p.1.is_finite(),
                    "no NaN: {:?}",
                    s.segments
                );
            }
        }
    }

    #[test]
    fn bar3d_pyramid_to_max_from_below_shows_base_not_plateau() {
        // From below: exactly one horizontal face per bar — the wide BASE.
        // The plateau faces up and stays hidden.
        let view =
            r#"<c:view3D><c:rotX val="-60"/><c:rotY val="20"/><c:perspective val="0"/></c:view3D>"#;
        let blocks = parse_chart(&bar3d_xml_vals(
            Some("pyramidToMax"),
            None,
            (10.0, 20.0),
            (15.0, 25.0),
            view,
            "",
        ));
        let c0 = series_color(0);
        let flats = filled_with(&blocks, lighten(c0, 0.2));
        assert_eq!(flats.len(), 2, "base squares only — no plateau from below");
        for fl in &flats {
            let pts = poly_points(fl);
            assert!(polygon_area(&pts) > 1.0, "non-degenerate base: {pts:?}");
            assert!(pts.iter().all(|p| p.0.is_finite() && p.1.is_finite()));
        }
        // Each base spans at least its front face's bottom edge (full width).
        for f in filled_with(&blocks, c0) {
            let w_bottom = band_width(&all_endpoints(f), false);
            assert!(
                flats
                    .iter()
                    .any(|fl| x_span(&all_endpoints(fl)) >= w_bottom - 1e-6),
                "base spans the full section (width {w_bottom})"
            );
        }
    }

    #[test]
    fn bar3d_cone_to_max_from_below_shows_base_disk() {
        // The cone's existing below-camera behaviour (kept in parity): the
        // base disk shows, the plateau stays hidden.
        let view =
            r#"<c:view3D><c:rotX val="-60"/><c:rotY val="20"/><c:perspective val="0"/></c:view3D>"#;
        let blocks = parse_chart(&bar3d_xml_vals(
            Some("coneToMax"),
            None,
            (10.0, 20.0),
            (15.0, 25.0),
            view,
            "",
        ));
        let caps = filled_with(&blocks, lighten(series_color(0), 0.2));
        assert_eq!(caps.len(), 2, "base disks from below — plateau hidden");
        assert!(
            caps.iter().all(|s| s
                .segments
                .iter()
                .any(|seg| matches!(seg, PathSeg::Cubic(..)))),
            "curved base disks"
        );
    }

    // ── horizontal bar3D (barDir=bar) ───────────────────────────────────────

    /// A `bar3DChart` with `barDir=bar` (horizontal 3D bars).
    fn bar3d_h_xml(
        shape: Option<&str>,
        grouping: Option<&str>,
        v1: (f64, f64),
        v2: (f64, f64),
        view3d: &str,
        extras: &str,
    ) -> String {
        bar3d_xml_vals(shape, grouping, v1, v2, view3d, extras)
            .replace(r#"<c:barDir val="col"/>"#, r#"<c:barDir val="bar"/>"#)
    }

    /// The orthographic zero view: no rotation, no perspective — the geometry
    /// reads directly off the projected points.
    const ORTHO: &str =
        r#"<c:view3D><c:rotX val="0"/><c:rotY val="0"/><c:perspective val="0"/></c:view3D>"#;

    /// The y-span of all outline endpoints.
    fn y_span(pts: &[(f64, f64)]) -> f64 {
        let lo = pts.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
        let hi = pts.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
        hi - lo
    }

    /// The y-span of the outline endpoints in a band along the extreme x of
    /// the shape (`right` = the highest band, else the lowest) — the
    /// horizontal counterpart of `band_width`.
    fn band_height(pts: &[(f64, f64)], right: bool) -> f64 {
        let xmin = pts.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
        let xmax = pts.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
        let band = (xmax - xmin) * 0.25 + 2.0;
        let edge = if right { xmax } else { xmin };
        let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
        for &(x, y) in pts {
            if (x - edge).abs() <= band {
                lo = lo.min(y);
                hi = hi.max(y);
            }
        }
        if lo > hi {
            return 0.0;
        }
        hi - lo
    }

    /// The frame of the paragraph label whose text is exactly `text`.
    fn label_frame(blocks: &[Block], text: &str) -> Option<Rect> {
        blocks.iter().find_map(|b| {
            if let BlockKind::Paragraph(p) = &b.kind {
                let mut s = String::new();
                for run in &p.runs {
                    if let Inline::Run(r) = run {
                        s.push_str(&r.text);
                    }
                }
                if s == text {
                    return b.frame;
                }
            }
            None
        })
    }

    /// The x positions of the VERTICAL grid lines (value ticks along X).
    fn vertical_grid_xs(blocks: &[Block]) -> Vec<f64> {
        shapes(blocks)
            .into_iter()
            .filter(|s| s.stroke.is_some_and(|st| rgb_eq(st, GRID_RGB)))
            .filter_map(|s| {
                let pts = poly_points(s);
                (pts.len() == 2 && (pts[0].0 - pts[1].0).abs() < 1e-9).then_some(pts[0].0)
            })
            .collect()
    }

    #[test]
    fn bar3d_horizontal_is_horizontal_under_ortho() {
        let blocks = parse_chart(&bar3d_h_xml(
            None,
            None,
            (10.0, 30.0),
            (20.0, 15.0),
            ORTHO,
            "",
        ));
        let texts = label_texts(&blocks);
        assert!(
            !texts.iter().any(|t| t.contains("not rendered")),
            "rendered natively, no fallback: {texts:?}"
        );
        let fronts = filled_with(&blocks, series_color(0));
        assert_eq!(fronts.len(), 2, "one front face per category");
        let mut spans: Vec<(f64, f64)> = fronts
            .iter()
            .map(|f| {
                let pts = poly_points(f);
                (x_span(&pts), y_span(&pts))
            })
            .collect();
        // Horizontal: the front face is much WIDER than tall (a vertical
        // render would be the exact opposite).
        for &(w, h) in &spans {
            assert!(w > h * 3.0, "front wider than tall: {w} vs {h}");
        }
        // The bar length tracks the value: 30 vs 10 ⇒ a 3:1 width ratio.
        spans.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (short, long) = (spans[0].0, spans[1].0);
        assert!(
            (long / short - 3.0).abs() < 0.05,
            "30/10 length ratio: {long} vs {short}"
        );
    }

    #[test]
    fn bar3d_horizontal_first_category_on_top() {
        let blocks = parse_chart(&bar3d_h_xml(
            None,
            None,
            (10.0, 30.0),
            (20.0, 15.0),
            ORTHO,
            "",
        ));
        let fronts = filled_with(&blocks, series_color(0));
        assert_eq!(fronts.len(), 2);
        // Category A (value 10, the shorter bar) sits ABOVE category B.
        let mut by_width: Vec<(f64, f64)> = fronts
            .iter()
            .map(|f| {
                let pts = poly_points(f);
                (
                    x_span(&pts),
                    pts.iter().map(|p| p.1).sum::<f64>() / pts.len() as f64,
                )
            })
            .collect();
        by_width.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (_, ya) = by_width[0];
        let (_, yb) = by_width[1];
        assert!(ya > yb + 1.0, "category 0 above category 1: {ya} vs {yb}");
    }

    #[test]
    fn bar3d_horizontal_negative_left_positive_right() {
        let blocks = parse_chart(&bar3d_h_xml(
            None,
            None,
            (-20.0, 10.0),
            (5.0, 5.0),
            ORTHO,
            "",
        ));
        let fronts = filled_with(&blocks, series_color(0));
        assert_eq!(fronts.len(), 2);
        let ranges: Vec<(f64, f64)> = fronts
            .iter()
            .map(|f| {
                let pts = poly_points(f);
                (
                    pts.iter().map(|p| p.0).fold(f64::INFINITY, f64::min),
                    pts.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max),
                )
            })
            .collect();
        let neg = ranges.iter().min_by(|a, b| a.0.total_cmp(&b.0)).unwrap();
        let pos = ranges.iter().max_by(|a, b| a.0.total_cmp(&b.0)).unwrap();
        // Both bars start at the SAME baseline x (value 0): the negative
        // extends left of it, the positive right.
        assert!(neg.0 < neg.1 - 1.0, "the negative bar has width: {neg:?}");
        assert!(
            (neg.1 - pos.0).abs() < 1e-6,
            "shared baseline: negative right edge {} vs positive left edge {}",
            neg.1,
            pos.0
        );
    }

    #[test]
    fn bar3d_horizontal_stacked_shares_a_vertical_edge() {
        let blocks = parse_chart(&bar3d_h_xml(
            None,
            Some("stacked"),
            (10.0, 30.0),
            (20.0, 15.0),
            ORTHO,
            "",
        ));
        let fronts0 = filled_with(&blocks, series_color(0));
        let fronts1 = filled_with(&blocks, series_color(1));
        assert_eq!(fronts0.len(), 2);
        assert_eq!(fronts1.len(), 2);
        // The next series' front face starts exactly where the previous one's
        // ends: identical projected points (the shared depth row). Front quad:
        // A=(x0,y0) B=(x1,y0) C=(x1,y1) D=(x0,y1); the value end is B–C.
        for f0 in &fronts0 {
            let p0 = poly_points(f0);
            let f1 = fronts1
                .iter()
                .map(|f| poly_points(f))
                .find(|p1| {
                    (p1[0].0 - p0[3].0).abs() < 1e-6
                        && (p1[0].1 - p0[3].1).abs() < 1e-6
                        && (p1[1].0 - p0[2].0).abs() < 1e-6
                        && (p1[1].1 - p0[2].1).abs() < 1e-6
                })
                .unwrap_or_else(|| panic!("a stacked prism shares the vertical edge: {p0:?}"));
            assert_eq!(f1.len(), 4, "quad front face");
        }
    }

    #[test]
    fn bar3d_horizontal_percent_stacked_reaches_one_plane() {
        let blocks = parse_chart(&bar3d_h_xml(
            None,
            Some("percentStacked"),
            (10.0, 30.0),
            (20.0, 15.0),
            ORTHO,
            "",
        ));
        let fronts1 = filled_with(&blocks, series_color(1));
        assert_eq!(fronts1.len(), 2);
        let max_x = |f: &Shape| {
            poly_points(f)
                .iter()
                .map(|p| p.0)
                .fold(f64::NEG_INFINITY, f64::max)
        };
        let (x_a, x_b) = (max_x(fronts1[0]), max_x(fronts1[1]));
        assert!(
            (x_a - x_b).abs() < 1e-6,
            "both stacks reach the same 100% plane: {x_a} vs {x_b}"
        );
        // …and that plane is the rightmost vertical gridline (value 1.0).
        let grid_max = vertical_grid_xs(&blocks)
            .into_iter()
            .fold(f64::NEG_INFINITY, f64::max);
        assert!(
            (x_a - grid_max).abs() < 1e-6,
            "the 100% plane is the value-1.0 gridline: {x_a} vs {grid_max}"
        );
    }

    #[test]
    fn bar3d_horizontal_all_shapes_render_natively() {
        for shape in [
            "box",
            "cylinder",
            "cone",
            "coneToMax",
            "pyramid",
            "pyramidToMax",
        ] {
            let blocks = parse_chart(&bar3d_h_xml(
                Some(shape),
                None,
                (10.0, 30.0),
                (20.0, 15.0),
                "",
                "",
            ));
            let texts = label_texts(&blocks);
            assert!(
                !texts.iter().any(|t| t.contains("not rendered")),
                "{shape}: rendered natively, no fallback: {texts:?}"
            );
            for c in [series_color(0), series_color(1)] {
                assert!(
                    !filled_with(&blocks, c).is_empty(),
                    "{shape}: series shapes present"
                );
            }
            for s in shapes(&blocks) {
                for p in all_endpoints(s) {
                    assert!(
                        p.0.is_finite() && p.1.is_finite(),
                        "{shape}: no NaN/degenerate points: {:?}",
                        s.segments
                    );
                }
            }
        }
    }

    #[test]
    fn bar3d_horizontal_cylinder_front_is_curved() {
        let blocks = parse_chart(&bar3d_h_xml(
            Some("cylinder"),
            None,
            (10.0, 30.0),
            (20.0, 15.0),
            "",
            "",
        ));
        for c in [series_color(0), series_color(1)] {
            let fronts = filled_with(&blocks, c);
            assert_eq!(fronts.len(), 2, "one tube front per category");
            assert!(
                fronts.iter().all(|s| s
                    .segments
                    .iter()
                    .any(|seg| matches!(seg, PathSeg::Cubic(..)))),
                "curved cylinder front"
            );
        }
        // The elliptical value-end cap is drawn too (lightened, curved).
        assert!(
            filled_with(&blocks, lighten(series_color(0), 0.2))
                .iter()
                .any(|s| s
                    .segments
                    .iter()
                    .any(|seg| matches!(seg, PathSeg::Cubic(..)))),
            "elliptical end cap"
        );
    }

    #[test]
    fn bar3d_horizontal_box_end_faces_when_hi_end_hidden() {
        // rotY=20 (default): the world +X side faces AWAY — the −y end of
        // every bar (baseline end of the positives, FREE end of the
        // negatives) faces the camera and must be closed. Series 0 is all
        // negative: without the y0 mirror its free ends are open holes.
        let blocks = parse_chart(&bar3d_h_xml(None, None, (-20.0, -10.0), (5.0, 5.0), "", ""));
        for c in [series_color(0), series_color(1)] {
            let ends = filled_with(&blocks, lighten(c, 0.2));
            assert_eq!(ends.len(), 2, "one end face per bar: {}", ends.len());
            for e in &ends {
                assert!(
                    !e.segments
                        .iter()
                        .any(|seg| matches!(seg, PathSeg::Cubic(..))),
                    "straight-edged end face: {:?}",
                    e.segments
                );
                let pts = poly_points(e);
                assert!(polygon_area(&pts) > 1.0, "non-degenerate end face: {pts:?}");
            }
        }
        // The negative bars' end face sits at the FREE end: its front edge IS
        // the front quad's value-end edge (identical projected points — the
        // front quad is A=(x0,y0) B=(x1,y0) C=(x1,y1) D=(x0,y1), so the y0
        // end face shares A–B).
        let fronts = filled_with(&blocks, series_color(0));
        for e in filled_with(&blocks, lighten(series_color(0), 0.2)) {
            let pts = poly_points(e);
            assert!(
                fronts.iter().map(|f| poly_points(f)).any(|fp| {
                    (pts[0].0 - fp[0].0).abs() < 1e-6
                        && (pts[0].1 - fp[0].1).abs() < 1e-6
                        && (pts[1].0 - fp[1].0).abs() < 1e-6
                        && (pts[1].1 - fp[1].1).abs() < 1e-6
                }),
                "end face sharing the front's free-end edge: {pts:?}"
            );
        }
    }

    #[test]
    fn bar3d_box_from_below_shows_bottom_faces() {
        // The vertical mirror of the same defect: rotX=−60 (camera below) ⇒
        // the BOTTOM (y0) faces of the box prisms show — previously nothing
        // closed them.
        let view =
            r#"<c:view3D><c:rotX val="-60"/><c:rotY val="20"/><c:perspective val="0"/></c:view3D>"#;
        let blocks = parse_chart(&bar3d_xml_vals(
            None,
            None,
            (10.0, 30.0),
            (20.0, 15.0),
            view,
            "",
        ));
        let c0 = series_color(0);
        let ends = filled_with(&blocks, lighten(c0, 0.2));
        assert_eq!(ends.len(), 2, "bottom end faces from below");
        for e in &ends {
            let pts = poly_points(e);
            assert!(
                polygon_area(&pts) > 1.0,
                "non-degenerate bottom face: {pts:?}"
            );
        }
        assert_eq!(filled_with(&blocks, c0).len(), 2, "fronts still rendered");
        assert_eq!(
            filled_with(&blocks, shade(c0, 0.25)).len(),
            2,
            "side faces still rendered"
        );
    }

    #[test]
    fn bar3d_horizontal_cylinder_cap_at_visible_end() {
        // rotY=20 (default): the −X world side faces the camera — the cap
        // belongs to the y0 end (FREE end of the negative bars, baseline end
        // of the positives), not to the turned-away y1 end.
        let blocks = parse_chart(&bar3d_h_xml(
            Some("cylinder"),
            None,
            (-20.0, -10.0),
            (5.0, 5.0),
            "",
            "",
        ));
        for c in [series_color(0), series_color(1)] {
            let tubes = filled_with(&blocks, c);
            let caps = filled_with(&blocks, lighten(c, 0.2));
            assert_eq!(tubes.len(), 2, "one tube per category");
            assert_eq!(caps.len(), 2, "one cap per bar");
            for cap in &caps {
                assert!(
                    cap.segments
                        .iter()
                        .any(|seg| matches!(seg, PathSeg::Cubic(..))),
                    "curved cap"
                );
                let pts = all_endpoints(cap);
                let cx = pts.iter().map(|p| p.0).sum::<f64>() / pts.len() as f64;
                assert!(
                    tubes.iter().any(|t| {
                        let tp = all_endpoints(t);
                        let minx = tp.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
                        let maxx = tp.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
                        (cx - minx).abs() < (cx - maxx).abs()
                    }),
                    "cap at the visible (min-x) end, not the turned-away end: centre {cx}"
                );
            }
        }
    }

    #[test]
    fn bar3d_horizontal_cylinder_keeps_hi_end_cap_from_opposite_side() {
        // rotY=200: the +X world side faces the camera — the cap stays at the
        // y1 (value) end of every bar. World X projects RIGHT-TO-LEFT at this
        // rotation, so the value end is the tube's MIN screen-x extremity.
        let view =
            r#"<c:view3D><c:rotX val="15"/><c:rotY val="200"/><c:perspective val="0"/></c:view3D>"#;
        let blocks = parse_chart(&bar3d_h_xml(
            Some("cylinder"),
            None,
            (10.0, 30.0),
            (20.0, 15.0),
            view,
            "",
        ));
        for c in [series_color(0), series_color(1)] {
            let tubes = filled_with(&blocks, c);
            let caps = filled_with(&blocks, lighten(c, 0.2));
            assert_eq!(caps.len(), 2, "one cap per bar at the +y end");
            for cap in &caps {
                let pts = all_endpoints(cap);
                let cx = pts.iter().map(|p| p.0).sum::<f64>() / pts.len() as f64;
                assert!(
                    tubes.iter().any(|t| {
                        let tp = all_endpoints(t);
                        let minx = tp.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
                        let maxx = tp.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
                        (cx - minx).abs() < (cx - maxx).abs()
                    }),
                    "cap at the value end (min screen-x at rotY=200): centre {cx}"
                );
            }
        }
    }

    #[test]
    fn bar3d_horizontal_cone_converges_rightward() {
        let blocks = parse_chart(&bar3d_h_xml(
            Some("cone"),
            None,
            (10.0, 30.0),
            (20.0, 15.0),
            ORTHO,
            "",
        ));
        for c in [series_color(0), series_color(1)] {
            let fronts = filled_with(&blocks, c);
            assert_eq!(fronts.len(), 2, "one cone side per category");
            for f in fronts {
                let pts = all_endpoints(f);
                assert!(
                    pts.iter().all(|p| p.0.is_finite() && p.1.is_finite()),
                    "no NaN/degenerate points: {pts:?}"
                );
                let tip = band_height(&pts, true);
                let base = band_height(&pts, false);
                assert!(tip < 0.5, "apex at the value (right) end: {tip}");
                assert!(
                    base > 1.0,
                    "wide circular base at the baseline (left): {base}"
                );
                assert!(
                    f.segments
                        .iter()
                        .any(|seg| matches!(seg, PathSeg::Cubic(..))),
                    "curved base arc: {:?}",
                    f.segments
                );
            }
        }
    }

    #[test]
    fn bar3d_horizontal_cone_to_max_is_a_frustum() {
        // Axis max = 25 (S2's second value): every S1 bar is strictly below
        // it, hence a truncated frustum aimed rightward.
        let blocks = parse_chart(&bar3d_h_xml(
            Some("coneToMax"),
            None,
            (10.0, 20.0),
            (15.0, 25.0),
            ORTHO,
            "",
        ));
        let fronts = filled_with(&blocks, series_color(0));
        assert_eq!(fronts.len(), 2, "frustum sides");
        let mut by_len: Vec<(f64, f64)> = fronts
            .iter()
            .map(|f| {
                let pts = all_endpoints(f);
                (x_span(&pts), band_height(&pts, true))
            })
            .collect();
        for (i, f) in fronts.iter().enumerate() {
            let pts = all_endpoints(f);
            let tip = band_height(&pts, true);
            let base = band_height(&pts, false);
            assert!(
                tip > 0.5,
                "truncated (a cone would be pointed), front {i}: {tip}"
            );
            assert!(
                tip < base * 0.95,
                "tapered (not a cylinder), front {i}: {tip} vs {base}"
            );
        }
        // The truncation tracks the value: the longer bar has the narrower
        // flat end.
        by_len.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (_, short_tip) = by_len[0];
        let (_, tall_tip) = by_len[1];
        assert!(
            tall_tip < short_tip - 1.0,
            "tip height tracks the value: long bar {tall_tip} vs short bar {short_tip}"
        );
    }

    #[test]
    fn bar3d_horizontal_pyramid_straight_edges_converge() {
        let blocks = parse_chart(&bar3d_h_xml(
            Some("pyramid"),
            None,
            (10.0, 30.0),
            (20.0, 15.0),
            ORTHO,
            "",
        ));
        for c in [series_color(0), series_color(1)] {
            let fronts = filled_with(&blocks, c);
            assert_eq!(fronts.len(), 2, "pyramid front faces");
            for f in &fronts {
                assert!(
                    !f.segments
                        .iter()
                        .any(|seg| matches!(seg, PathSeg::Cubic(..))),
                    "pyramids have straight edges only: {:?}",
                    f.segments
                );
                let pts = all_endpoints(f);
                assert!(
                    pts.iter().all(|p| p.0.is_finite() && p.1.is_finite()),
                    "no NaN/degenerate points: {pts:?}"
                );
                assert!(
                    band_height(&pts, true) < 0.5,
                    "converging apex at the right"
                );
                assert!(
                    band_height(&pts, false) > 1.0,
                    "wide square base at the left"
                );
            }
        }
    }

    #[test]
    fn bar3d_horizontal_pyramid_to_max_flat_end() {
        let blocks = parse_chart(&bar3d_h_xml(
            Some("pyramidToMax"),
            None,
            (10.0, 20.0),
            (15.0, 25.0),
            ORTHO,
            "",
        ));
        let c0 = series_color(0);
        let fronts = filled_with(&blocks, c0);
        assert_eq!(fronts.len(), 2, "frustum front faces");
        for (i, f) in fronts.iter().enumerate() {
            assert!(
                !f.segments
                    .iter()
                    .any(|seg| matches!(seg, PathSeg::Cubic(..))),
                "straight edges, front {i}"
            );
            let pts = all_endpoints(f);
            let tip = band_height(&pts, true);
            let base = band_height(&pts, false);
            assert!(
                tip > 0.5,
                "flat value end (a full pyramid would be pointed), front {i}: {tip}"
            );
            assert!(
                tip < base * 0.95,
                "tapered (not a box), front {i}: {tip} vs {base}"
            );
        }
    }

    #[test]
    fn bar3d_horizontal_pyramid_to_max_default_view_shows_base_not_plateau() {
        // Default view (rotY=20): the world −X side faces the camera — every
        // bar's baseline base square shows; the plateau faces away. Exactly
        // one horizontal face per bar.
        let blocks = parse_chart(&bar3d_h_xml(
            Some("pyramidToMax"),
            None,
            (10.0, 20.0),
            (15.0, 25.0),
            "",
            "",
        ));
        let c0 = series_color(0);
        let flats = filled_with(&blocks, lighten(c0, 0.2));
        assert_eq!(
            flats.len(),
            2,
            "base squares only — plateau hidden at rotY=20"
        );
        for fl in &flats {
            assert!(
                !fl.segments
                    .iter()
                    .any(|seg| matches!(seg, PathSeg::Cubic(..))),
                "straight-edged base"
            );
            let pts = poly_points(fl);
            assert!(polygon_area(&pts) > 1.0, "non-degenerate base: {pts:?}");
        }
    }

    #[test]
    fn bar3d_horizontal_pyramid_to_max_opposite_side_shows_plateau() {
        // rotY = 200° turns the world +X side (the value end) toward the
        // camera: the truncated plateau shows; the baseline base hides.
        let view =
            r#"<c:view3D><c:rotX val="15"/><c:rotY val="200"/><c:perspective val="0"/></c:view3D>"#;
        let blocks = parse_chart(&bar3d_h_xml(
            Some("pyramidToMax"),
            None,
            (10.0, 20.0),
            (15.0, 25.0),
            view,
            "",
        ));
        let c0 = series_color(0);
        let flats = filled_with(&blocks, lighten(c0, 0.2));
        assert_eq!(
            flats.len(),
            2,
            "one plateau per frustum (value end visible)"
        );
        for fl in &flats {
            assert!(
                !fl.segments
                    .iter()
                    .any(|seg| matches!(seg, PathSeg::Cubic(..))),
                "straight plateau"
            );
            let pts = poly_points(fl);
            assert!(polygon_area(&pts) > 1.0, "non-degenerate plateau: {pts:?}");
            assert!(pts.iter().all(|p| p.0.is_finite() && p.1.is_finite()));
        }
    }

    #[test]
    fn bar3d_horizontal_cone_stacked_keeps_baseline_disks_only() {
        // Default view (rotY=20): the baseline end (−X world) faces the
        // camera — the FIRST segment's base disks are external and stay; the
        // junction caps are internal and suppressed; the stack's pointed tip
        // invents no cap.
        let blocks = parse_chart(&bar3d_h_xml(
            Some("cone"),
            Some("stacked"),
            (100.0, 1.0),
            (50.0, 1.0),
            "",
            "",
        ));
        let caps0 = filled_with(&blocks, lighten(series_color(0), 0.2));
        assert_eq!(caps0.len(), 2, "baseline disks of the first segment");
        assert!(
            caps0.iter().all(|s| s
                .segments
                .iter()
                .any(|seg| matches!(seg, PathSeg::Cubic(..)))),
            "curved baseline disks"
        );
        assert_eq!(
            filled_with(&blocks, lighten(series_color(1), 0.2)).len(),
            0,
            "junction caps suppressed, no cap invented at the apex"
        );
    }

    #[test]
    fn bar3d_horizontal_cone_to_max_stacked_keeps_terminal_plateau() {
        // rotY=200 ⇒ the value end (+X world) faces the camera: category B's
        // frustum keeps its terminal plateau; the junction caps and category
        // A's full-cone tip stay suppressed.
        let view =
            r#"<c:view3D><c:rotX val="15"/><c:rotY val="200"/><c:perspective val="0"/></c:view3D>"#;
        let blocks = parse_chart(&bar3d_h_xml(
            Some("coneToMax"),
            Some("stacked"),
            (100.0, 1.0),
            (50.0, 1.0),
            view,
            "",
        ));
        assert_eq!(
            filled_with(&blocks, lighten(series_color(0), 0.2)).len(),
            0,
            "junction caps suppressed"
        );
        let caps1 = filled_with(&blocks, lighten(series_color(1), 0.2));
        assert_eq!(caps1.len(), 1, "one terminal plateau (category B)");
        assert!(
            caps1[0]
                .segments
                .iter()
                .any(|seg| matches!(seg, PathSeg::Cubic(..))),
            "curved plateau cap"
        );
    }

    #[test]
    fn bar3d_horizontal_cone_stacked_negative_keeps_baseline_disks() {
        // A hanging stack seen from the +X side (rotY=200): the FIRST
        // (baseline-adjacent) segment's far end faces the camera — its disks
        // stay. The junction cap and the pointed tip invent nothing.
        let view =
            r#"<c:view3D><c:rotX val="15"/><c:rotY val="200"/><c:perspective val="0"/></c:view3D>"#;
        let blocks = parse_chart(&bar3d_h_xml(
            Some("cone"),
            Some("stacked"),
            (-100.0, -1.0),
            (-50.0, -1.0),
            view,
            "",
        ));
        let caps0 = filled_with(&blocks, lighten(series_color(0), 0.2));
        assert_eq!(
            caps0.len(),
            2,
            "baseline disks of the first hanging segment"
        );
        assert!(
            caps0.iter().all(|s| s
                .segments
                .iter()
                .any(|seg| matches!(seg, PathSeg::Cubic(..)))),
            "curved baseline disks"
        );
        assert_eq!(
            filled_with(&blocks, lighten(series_color(1), 0.2)).len(),
            0,
            "junction cap suppressed, no cap invented at the apex"
        );
    }

    #[test]
    fn bar3d_horizontal_from_below_and_opposite_side_renders() {
        // rotX=−60 (camera below) + rotY=200 (opposite side) + perspective:
        // every shape still renders natively, with side faces and no NaN, and
        // the painter sort stays deterministic (a second render is identical).
        let view = r#"<c:view3D><c:rotX val="-60"/><c:rotY val="200"/><c:perspective val="30"/></c:view3D>"#;
        for shape in [
            "box",
            "cylinder",
            "cone",
            "coneToMax",
            "pyramid",
            "pyramidToMax",
        ] {
            let blocks = parse_chart(&bar3d_h_xml(
                Some(shape),
                None,
                (10.0, 30.0),
                (20.0, 15.0),
                view,
                "",
            ));
            let texts = label_texts(&blocks);
            assert!(
                !texts.iter().any(|t| t.contains("not rendered")),
                "{shape}: {texts:?}"
            );
            assert_eq!(
                filled_with(&blocks, series_color(0)).len(),
                2,
                "{shape}: both bars rendered"
            );
            for s in shapes(&blocks) {
                for p in all_endpoints(s) {
                    assert!(
                        p.0.is_finite() && p.1.is_finite(),
                        "{shape}: no NaN/degenerate points: {:?}",
                        s.segments
                    );
                }
            }
            let again = parse_chart(&bar3d_h_xml(
                Some(shape),
                None,
                (10.0, 30.0),
                (20.0, 15.0),
                view,
                "",
            ));
            assert_eq!(blocks, again, "{shape}: deterministic painter sort");
        }
    }

    #[test]
    fn bar3d_horizontal_rot_y_180_inverts_painter_order() {
        // Clustered: series 0 is in front at rotY=0 ⇒ its prisms are drawn
        // AFTER series 1's (painter far → near); rotY=180 inverts that.
        let at = |rot_y: i32| {
            parse_chart(&bar3d_h_xml(
                None,
                None,
                (10.0, 30.0),
                (20.0, 15.0),
                &format!(
                    r#"<c:view3D><c:rotX val="0"/><c:rotY val="{rot_y}"/><c:perspective val="0"/></c:view3D>"#
                ),
                "",
            ))
        };
        let first_index = |blocks: &[Block], c: [f64; 3]| {
            blocks
                .iter()
                .position(|b| matches!(&b.kind, BlockKind::Shape(s) if s.fill.is_some_and(|f| rgb_eq(f, c))))
                .expect("series shapes present")
        };
        let (c0, c1) = (series_color(0), series_color(1));
        let b0 = at(0);
        assert!(
            first_index(&b0, c1) < first_index(&b0, c0),
            "rotY=0: series 0 (front) drawn after series 1"
        );
        let b180 = at(180);
        assert!(
            first_index(&b180, c0) < first_index(&b180, c1),
            "rotY=180: painter order inverts"
        );
    }

    #[test]
    fn bar3d_horizontal_gap_width_thickens_bars() {
        // gapWidth acts on the CATEGORY extent (the bar's vertical thickness
        // in horizontal).
        let at = |gap: i32| {
            parse_chart(&bar3d_h_xml(
                None,
                None,
                (10.0, 30.0),
                (20.0, 15.0),
                ORTHO,
                &format!(r#"<c:gapWidth val="{gap}"/>"#),
            ))
        };
        let thickness = |blocks: &[Block]| {
            filled_with(blocks, series_color(0))
                .iter()
                .map(|f| y_span(&poly_points(f)))
                .fold(0.0_f64, f64::max)
        };
        let (thick, thin) = (thickness(&at(20)), thickness(&at(300)));
        assert!(
            thick > thin * 1.5,
            "a smaller gapWidth thickens the bars: {thick} vs {thin}"
        );
    }

    #[test]
    fn bar3d_horizontal_gap_depth_moves_depth_rows() {
        // gapDepth spaces the series along the depth axis: the depth-SPANNING
        // side face (z_back ↔ z_front) stretches with it. (The front face
        // stays put — every series' z_front is gap-independent.)
        let at = |gap: i32| {
            parse_chart(&bar3d_h_xml(
                None,
                None,
                (10.0, 30.0),
                (20.0, 15.0),
                "",
                &format!(r#"<c:gapDepth val="{gap}"/>"#),
            ))
        };
        let side_a = poly_points(filled_with(&at(50), shade(series_color(0), 0.25))[0]);
        let side_b = poly_points(filled_with(&at(400), shade(series_color(0), 0.25))[0]);
        assert!(
            side_a
                .iter()
                .zip(&side_b)
                .any(|(pa, pb)| (pa.0 - pb.0).abs() > 1.0 || (pa.1 - pb.1).abs() > 1.0),
            "gapDepth changes the depth row extent: {side_a:?} vs {side_b:?}"
        );
    }

    #[test]
    fn bar3d_overlap_moves_clustered_series_depth_rows() {
        let at = |overlap: i32| {
            parse_chart(&bar3d_xml_vals(
                None,
                None,
                (10.0, 30.0),
                (10.0, 30.0),
                "",
                &format!(r#"<c:overlap val="{overlap}"/>"#),
            ))
        };
        let normal = front_centre_distance(&at(0));
        assert!(normal > 1.0, "clustered series start in distinct rows");
        assert!(
            front_centre_distance(&at(100)) < 1e-6,
            "100% overlap places both series in the same depth row"
        );
        assert!(
            front_centre_distance(&at(-100)) > normal * 1.2,
            "negative overlap separates the depth rows further"
        );
    }

    #[test]
    fn bar3d_non_finite_gap_depth_keeps_geometry_finite() {
        for overlap in [0, 50, 100, -100] {
            let blocks = parse_chart(&bar3d_xml(
                None,
                None,
                &format!(r#"<c:gapDepth val="1e999"/><c:overlap val="{overlap}"/>"#),
            ));
            for s in shapes(&blocks) {
                for p in all_endpoints(s) {
                    assert!(
                        p.0.is_finite() && p.1.is_finite(),
                        "overlap={overlap}: non-finite point in {:?}",
                        s.segments
                    );
                }
            }
        }
    }

    #[test]
    fn bar3d_non_finite_view_fields_fall_back_to_defaults() {
        let expected = parse_chart(&bar3d_xml(None, None, ""));
        for tag in ["rotX", "rotY", "hPercent", "depthPercent", "perspective"] {
            for invalid in ["NaN", "1e999"] {
                let view = format!(r#"<c:view3D><c:{tag} val="{invalid}"/></c:view3D>"#);
                let blocks = parse_chart(&bar3d_xml_vals(
                    None,
                    None,
                    (10.0, 30.0),
                    (20.0, 15.0),
                    &view,
                    "",
                ));
                assert_eq!(
                    blocks, expected,
                    "{tag}={invalid} must retain the schema default"
                );
            }
        }
    }

    #[test]
    fn bar3d_horizontal_overlap_moves_clustered_series_depth_rows() {
        let at = |overlap: i32| {
            parse_chart(&bar3d_h_xml(
                None,
                None,
                (10.0, 30.0),
                (10.0, 30.0),
                "",
                &format!(r#"<c:overlap val="{overlap}"/>"#),
            ))
        };
        let normal = front_centre_distance(&at(0));
        assert!(normal > 1.0, "clustered series start in distinct rows");
        assert!(
            front_centre_distance(&at(100)) < 1e-6,
            "100% overlap places both series in the same depth row"
        );
        assert!(
            front_centre_distance(&at(-100)) > normal * 1.2,
            "negative overlap separates the depth rows further"
        );
    }

    #[test]
    fn bar3d_horizontal_axes_grid_and_labels() {
        let xml = format!(
            r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea>
    <c:bar3DChart>
      <c:barDir val="bar"/>
      {s1}
      {s2}
    </c:bar3DChart>
    <c:catAx><c:axId val="1"/><c:title><c:tx><c:rich><a:p><a:r><a:t>QUARTER</a:t></a:r></a:p></c:rich></c:tx></c:title></c:catAx>
    <c:valAx><c:axId val="2"/><c:title><c:tx><c:rich><a:p><a:r><a:t>UNITS</a:t></a:r></a:p></c:rich></c:tx></c:title></c:valAx>
  </c:plotArea>{view}</c:chart>
</c:chartSpace>"#,
            s1 = ser("S1", 10.0, 30.0),
            s2 = ser("S2", 20.0, 15.0),
            view = ORTHO
        );
        let blocks = parse_chart(&xml);
        let texts = label_texts(&blocks);
        assert!(
            !texts.iter().any(|t| t.contains("not rendered")),
            "rendered natively: {texts:?}"
        );
        // Value ticks along X: vertical grid lines on the back wall, with the
        // tick labels BELOW the wall (inside the plot's x extent — a vertical
        // chart would park them in the left margin).
        assert!(
            vertical_grid_xs(&blocks).len() >= 3,
            "vertical value gridlines: {:?}",
            vertical_grid_xs(&blocks)
        );
        for t in ["0", "10", "20", "30"] {
            let f = label_frame(&blocks, t).unwrap_or_else(|| panic!("value label {t}: {texts:?}"));
            assert!(
                f.x + f.w / 2.0 >= 46.0 && f.y > 200.0,
                "value label {t} under the wall, centred on its tick: ({}, {})",
                f.x,
                f.y
            );
        }
        // Category labels at the left, first category ABOVE the second.
        let (fa, fb) = (
            label_frame(&blocks, "A").expect("category label A"),
            label_frame(&blocks, "B").expect("category label B"),
        );
        assert!(fa.x < 46.0, "category labels at the left: x {}", fa.x);
        assert!(
            fa.y + 1.0 < fb.y,
            "category A above B (Y-down frames): {} vs {}",
            fa.y,
            fb.y
        );
        // Value-axis title below the axis (a paragraph); category-axis title
        // vertical (a stroked text path, like the 2D horizontal bars).
        assert!(
            texts.iter().any(|t| t == "UNITS"),
            "value title below: {texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t == "QUARTER"),
            "category title is a vector path, not a paragraph: {texts:?}"
        );
        assert!(
            shapes(&blocks)
                .iter()
                .any(|s| s.stroke.is_some_and(|st| rgb_eq(st, AXIS_RGB))
                    && s.fill.is_none()
                    && s.segments.len() > 4),
            "vertical category title text path"
        );
    }

    #[test]
    fn bar3d_horizontal_data_labels_at_value_end() {
        let blocks = parse_chart(&bar3d_h_xml(
            None,
            None,
            (-20.0, 10.0),
            (5.0, 5.0),
            ORTHO,
            r#"<c:dLbls><c:showVal val="1"/></c:dLbls>"#,
        ));
        let texts = label_texts(&blocks);
        assert!(
            texts.iter().any(|t| t == "-20"),
            "negative label: {texts:?}"
        );
        assert!(texts.iter().any(|t| t == "10"), "positive label: {texts:?}");
        // The baseline x (value 0) is the negative bar's right edge.
        let fronts = filled_with(&blocks, series_color(0));
        let neg = fronts
            .iter()
            .map(|f| poly_points(f))
            .min_by(|a, b| {
                a.iter()
                    .map(|p| p.0)
                    .fold(f64::INFINITY, f64::min)
                    .total_cmp(&b.iter().map(|p| p.0).fold(f64::INFINITY, f64::min))
            })
            .expect("a negative bar");
        let baseline_x = neg.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
        let fneg = label_frame(&blocks, "-20").expect("negative label frame");
        let fpos = label_frame(&blocks, "10").expect("positive label frame");
        assert!(
            fneg.x + fneg.w / 2.0 < baseline_x,
            "negative label at the left (value) end: centre {} vs baseline {baseline_x}",
            fneg.x + fneg.w / 2.0
        );
        assert!(
            fpos.x + fpos.w / 2.0 > baseline_x,
            "positive label at the right (value) end: centre {} vs baseline {baseline_x}",
            fpos.x + fpos.w / 2.0
        );
    }

    #[test]
    fn bar3d_unknown_bardir_defaults_to_col() {
        // An unrecognized barDir value keeps the schema default `col` — only
        // genuinely unknown SHAPES keep the named fallback.
        let xml = bar3d_xml(None, None, "")
            .replace(r#"<c:barDir val="col"/>"#, r#"<c:barDir val="diagonal"/>"#);
        let blocks = parse_chart(&xml);
        let texts = label_texts(&blocks);
        assert!(
            !texts.iter().any(|t| t.contains("not rendered")),
            "schema default col: {texts:?}"
        );
        assert_eq!(
            filled_with(&blocks, series_color(0)).len(),
            2,
            "vertical columns rendered"
        );
    }

    #[test]
    fn bar3d_unknown_shape_keeps_named_fallback() {
        let xml = bar3d_xml(None, None, "").replace(
            r#"<c:barDir val="col"/>"#,
            r#"<c:barDir val="bar"/><c:shape val="hyperboloid"/>"#,
        );
        let blocks = parse_chart(&xml);
        let texts = label_texts(&blocks);
        assert!(
            texts.iter().any(|t| t.contains("hyperboloid")),
            "unknown shapes keep the explicit signal: {texts:?}"
        );
        assert!(filled_with(&blocks, series_color(0)).is_empty());
    }

    #[test]
    fn line3d_series_planes() {
        let xml = chart3d_xml(
            "line3DChart",
            &format!("{}{}", ser("S1", 10.0, 30.0), ser("S2", 20.0, 15.0)),
            "",
        );
        let blocks = parse_chart(&xml);
        let texts = label_texts(&blocks);
        assert!(
            !texts.iter().any(|t| t.contains("not rendered")),
            "{texts:?}"
        );
        // One open polyline per series, in the series colour.
        for (i, c) in [series_color(0), series_color(1)].into_iter().enumerate() {
            let polylines: Vec<_> = shapes(&blocks)
                .into_iter()
                .filter(|s| {
                    s.fill.is_none()
                        && s.stroke.is_some_and(|st| rgb_eq(st, c))
                        && s.segments.len() >= 2
                })
                .collect();
            assert!(!polylines.is_empty(), "polyline for series {i}");
        }
        assert!(texts.iter().any(|t| t == "S1"), "legend: {texts:?}");
        let cells = table_cell_texts(&blocks);
        assert!(cells.iter().any(|c| c == "30"), "data preserved: {cells:?}");
    }

    #[test]
    fn area3d_filled_planes() {
        let xml = chart3d_xml(
            "area3DChart",
            &format!("{}{}", ser("S1", 10.0, 30.0), ser("S2", 20.0, 15.0)),
            "",
        );
        let blocks = parse_chart(&xml);
        let texts = label_texts(&blocks);
        assert!(
            !texts.iter().any(|t| t.contains("not rendered")),
            "{texts:?}"
        );
        // One filled plane per series (lightened fill like the 2D area).
        for (i, c) in [series_color(0), series_color(1)].into_iter().enumerate() {
            assert_eq!(
                filled_with(&blocks, lighten(c, 0.45)).len(),
                1,
                "filled area plane for series {i}"
            );
        }
    }

    #[test]
    fn pie3d_extrusion_and_first_slice_ang() {
        let view3d =
            r#"<c:view3D><c:rotX val="30"/><c:rotY val="0"/><c:perspective val="0"/></c:view3D>"#;
        let body = format!(
            r#"{s}<c:firstSliceAng val="90"/>"#,
            s = ser("S1", 40.0, 30.0)
        );
        let blocks = parse_chart(&chart3d_xml("pie3DChart", &body, view3d));
        let texts = label_texts(&blocks);
        assert!(
            !texts.iter().any(|t| t.contains("not rendered")),
            "{texts:?}"
        );

        // The layout the renderer must have used (same helpers — in-module).
        let view = View3D {
            rot_x: 30.0,
            rot_y: 0.0,
            perspective: 0.0,
            r_ang_ax: false,
            ..Default::default()
        };
        let (cx, cy, _rx, ry, _t) = pie_layout(&view, PLOT);

        // Two top wedges (2 points), each curved, centred on (cx, cy).
        let tops0 = filled_with(&blocks, series_color(0));
        let tops1 = filled_with(&blocks, series_color(1));
        assert_eq!(tops0.len(), 1, "first slice top");
        assert_eq!(tops1.len(), 1, "second slice top");
        let w0 = &tops0[0].segments;
        assert!(
            matches!(w0[0], PathSeg::Move(x, y) if (x - cx).abs() < 1e-6 && (y - cy).abs() < 1e-6),
            "wedge from the ellipse centre: {:?}",
            w0[0]
        );
        // firstSliceAng=90 (clockwise from 3 o'clock) ⇒ the first slice starts
        // at the BOTTOM of the ellipse (6 o'clock), rotY=0.
        assert!(
            matches!(w0[1], PathSeg::Line(x, y)
                if (x - cx).abs() < 1e-6 && (y - (cy - ry)).abs() < 1e-6),
            "first slice at 6 o'clock: {:?} vs ({cx}, {})",
            w0[1],
            cy - ry
        );
        // The extrusion band of at least one slice (shaded side).
        assert!(
            filled_with(&blocks, shade(series_color(0), 0.25)).len()
                + filled_with(&blocks, shade(series_color(1), 0.25)).len()
                >= 1,
            "a side band exists"
        );
        // Legend lists the categories; the table keeps the values.
        assert!(texts.iter().any(|t| t == "A"), "legend A: {texts:?}");
        let cells = table_cell_texts(&blocks);
        assert!(cells.iter().any(|c| c == "40"), "data preserved: {cells:?}");
    }

    #[test]
    fn bar3d_non_finite_gaps_match_omitted_options() {
        let reference = parse_chart(&bar3d_xml(None, None, ""));
        for value in ["NaN", "inf", "-inf"] {
            let extras = format!(r#"<c:gapWidth val="{value}"/><c:gapDepth val="{value}"/>"#);
            assert_eq!(
                reference,
                parse_chart(&bar3d_xml(None, None, &extras)),
                "non-finite gap {value} must retain the schema defaults"
            );
        }
    }

    #[test]
    fn view3d_absent_uses_schema_defaults() {
        // No c:view3D at all: the OOXML defaults (rotX=15/rotY=20/perspective
        // =30) still give a genuine 3D look — side faces exist.
        let blocks = parse_chart(&bar3d_xml(None, None, ""));
        assert_eq!(filled_with(&blocks, shade(series_color(0), 0.25)).len(), 2);
    }
}
