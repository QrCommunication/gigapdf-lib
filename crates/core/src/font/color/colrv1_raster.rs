//! Isolated raster evaluation of a COLRv1 paint graph.
//!
//! [`Colrv1::layers`] flattens the paint tree to native vector layers, but a
//! `PaintComposite` with a Porter-Duff mode (or nested composites) needs an
//! *isolated group* — the source sub-tree must be rendered into its own
//! transparent buffer before being combined with the backdrop. That cannot be
//! expressed as a flat sequence of PDF `/BM` blends, so [`Colrv1::needs_raster`]
//! flags those glyphs and [`Colrv1::raster_glyph`] evaluates the whole tree here
//! into a straight-alpha RGBA raster, encoded as a PNG for `Document::add_image`.
//! All non-empty gradient ColorLines use this path for OpenType-compliant
//! linear-light, premultiplied-alpha colour/alpha sampling.
//!
//! Device space is top-left origin, y down (the [`ClipMask`]/`Canvas`
//! convention); the returned placement box is in PDF user space (bottom-left
//! origin, points) ready for `add_image`. Resolution is 8 device pixels per PDF
//! point, clamped so neither axis exceeds 2048 px.
//!
//! Two shared budgets bound a hostile paint graph: a **global node-visit budget**
//! (depth alone cannot stop an exponential DAG of shared sub-paints) and a
//! **cumulative allocation-byte budget** covering every frame buffer, coverage
//! mask, the shared composite output, clones and the final PNG. Exhaustion is a
//! controlled `None`; allocation exhaustion first retries at a bounded, halved
//! resolution so reasonable glyphs keep 8 px/pt while pathological ones degrade
//! or fail without OOM.
//!
//! Porter-Duff modes 0..=12 delegate to `svg::filter::composite_colrv1`;
//! separable/non-separable blends 13..=27 use [`BlendMode::apply_rgb`] with the
//! PDF straight-alpha compositing formula. Both paths perform their colour
//! calculations in linear light and convert the result back to sRGB.

use super::{
    around, be16, be24, be32, bei16, f2dot14, read_affine, rotate_around, scale_around, Affine,
    BlendName, Colrv1, Colrv1Layer, Colrv1Stop, GradientExtend, PaintFill,
};
use crate::font::truetype::TrueTypeFont;
use crate::raster::canvas::{BlendMode, ClipMask, Edge};
use crate::raster::colorspace::{linear_to_srgb, srgb_to_linear};
use crate::svg::FilterRaster;

/// A rasterized COLRv1 colour glyph: the PNG bytes plus the placement box in
/// PDF user space (points, bottom-left origin) — pass straight to `add_image`.
pub(crate) struct Colrv1Raster {
    pub png: Vec<u8>,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Device pixels per PDF point before the per-axis dimension clamp.
const PX_PER_PT: f64 = 8.0;
/// Maximum raster extent on either axis (controls allocation).
const MAX_DIM: usize = 2048;
/// Recursion guard for the paint tree (matches `walk_paint`).
const MAX_DEPTH: u8 = 64;
/// Global paint-node visit budget shared by the whole recursion. Depth alone
/// cannot stop an exponential DAG (a shared sub-paint revisited along many
/// paths); this caps total `eval` invocations. Aligned with the parent's
/// `walk_paint` / `detect_raster_composite` visit budget.
const VISIT_BUDGET: usize = 4096;
/// Cumulative byte budget for every raster buffer of one glyph: frame buffers,
/// coverage masks, the shared composite output, clones and the final PNG. A
/// single 2048² straight-alpha f32 frame is 64 MiB; 256 MiB admits a full-res
/// single-layer glyph plus headroom for typical emoji while capping pathological
/// accumulation far below OOM. Exhaustion retries at lower resolution, then fails.
const BYTE_BUDGET: usize = 256 * 1024 * 1024;
/// Bounded resolution retries (base, then halved up to 3 times).
const MAX_ATTEMPTS: usize = 4;

/// Shared recursion budgets: a global node-visit counter and a cumulative
/// allocation-byte counter. Every `eval` invocation charges `visits`; every
/// buffer allocation charges `bytes`. Either hitting zero yields a controlled
/// `None` rather than unbounded work or memory.
struct Budget {
    visits: usize,
    bytes: usize,
}

impl Budget {
    /// Charge one paint-node visit; `None` once the global budget is spent.
    fn visit(&mut self) -> Option<()> {
        if self.visits == 0 {
            return None;
        }
        self.visits -= 1;
        Some(())
    }

    /// Charge `n` bytes of allocation; `None` if it would exceed the budget.
    fn charge(&mut self, n: usize) -> Option<()> {
        if n > self.bytes {
            return None;
        }
        self.bytes -= n;
        Some(())
    }
}

/// Bytes of a `w×h` straight-alpha f32 frame (4 channels × 4 bytes), checked.
fn frame_bytes(w: usize, h: usize) -> Option<usize> {
    w.checked_mul(h)?.checked_mul(16)
}

/// The fixed device frame every sub-tree buffer shares: the glyph's bounding
/// box mapped to a top-left pixel grid, plus the font→point scale and foreground.
struct Ctx<'a> {
    face: &'a TrueTypeFont,
    fg: [f64; 3],
    /// Font units → PDF points (`size / units_per_em`).
    s: f64,
    x: f64,
    baseline: f64,
    /// PDF-space coordinate of device column 0 (left) and row 0 (top).
    ox: f64,
    oy: f64,
    /// Device pixels per PDF point (after clamping).
    scale: f64,
    w: usize,
    h: usize,
}

impl Ctx<'_> {
    /// The affine mapping a layer's local font-unit frame to device pixels:
    /// layer transform → points (`s`, baseline origin) → top-left device grid.
    fn device_affine(&self, t: &Affine) -> Affine {
        let k = self.s * self.scale;
        let ax = (self.x - self.ox) * self.scale;
        let ay = (self.oy - self.baseline) * self.scale;
        Affine {
            a: k * t.a,
            b: -k * t.b,
            c: k * t.c,
            d: -k * t.d,
            e: ax + k * t.e,
            f: ay - k * t.f,
        }
    }
}

/// Apply a 2×3 affine to a point.
fn map(m: &Affine, x: f64, y: f64) -> (f64, f64) {
    (m.a * x + m.c * y + m.e, m.b * x + m.d * y + m.f)
}

/// Invert a 2×3 affine; `None` when (near-)singular.
fn invert(m: &Affine) -> Option<Affine> {
    let det = m.a * m.d - m.b * m.c;
    if !det.is_finite() || det.abs() < 1e-12 {
        return None;
    }
    let id = 1.0 / det;
    Some(Affine {
        a: m.d * id,
        b: -m.b * id,
        c: -m.c * id,
        d: m.a * id,
        e: (m.c * m.f - m.d * m.e) * id,
        f: (m.b * m.e - m.a * m.f) * id,
    })
}

/// A fully transparent straight-alpha buffer, charged against the byte budget.
/// `None` (no allocation) when the budget cannot cover it.
fn blank(w: usize, h: usize, b: &mut Budget) -> Option<FilterRaster> {
    b.charge(frame_bytes(w, h)?)?;
    Some(FilterRaster {
        w,
        h,
        px: vec![0.0; w * h * 4],
    })
}

/// Composite `src` over `dst` in place with a PDF blend mode, on straight-alpha
/// colours (ISO 32000-1 §11.3.6): `ao = As + Ab(1-As)`,
/// `co = As·Ab·B + As(1-Ab)·Cs + Ab(1-As)·Cb`, `Co = co/ao`. Inputs and outputs
/// are sRGB, while all colour calculations use OpenType-required linear light.
fn blend_over(dst: &mut FilterRaster, src: &FilterRaster, mode: BlendMode) {
    for i in 0..dst.w * dst.h {
        let j = i * 4;
        let mut s = [
            src.px[j] as f64,
            src.px[j + 1] as f64,
            src.px[j + 2] as f64,
            src.px[j + 3] as f64,
        ];
        let mut d = [
            dst.px[j] as f64,
            dst.px[j + 1] as f64,
            dst.px[j + 2] as f64,
            dst.px[j + 3] as f64,
        ];
        for c in 0..3 {
            s[c] = srgb_to_linear(s[c]);
            d[c] = srgb_to_linear(d[c]);
        }
        let (as_, ab) = (s[3], d[3]);
        let ao = as_ + ab * (1.0 - as_);
        if ao <= 0.0 {
            dst.px[j..j + 4].copy_from_slice(&[0.0; 4]);
            continue;
        }
        let b = mode.apply_rgb([d[0], d[1], d[2]], [s[0], s[1], s[2]]);
        for c in 0..3 {
            let co = as_ * ab * b[c] + as_ * (1.0 - ab) * s[c] + ab * (1.0 - as_) * d[c];
            dst.px[j + c] = linear_to_srgb(co / ao) as f32;
        }
        dst.px[j + 3] = ao.clamp(0.0, 1.0) as f32;
    }
}

/// Combine an isolated `src` group with its `backdrop` under a `PaintComposite`
/// mode: Porter-Duff for 0..=12 via the shared `svg::filter::composite_colrv1`,
/// a PDF blend for 13..=27 (source-over fallback). The output frame allocated by
/// the shared API, and the `clone` on the blend path, are charged up front so no
/// hidden allocation escapes the byte budget.
fn composite(
    src: &FilterRaster,
    backdrop: &FilterRaster,
    mode: u8,
    b: &mut Budget,
) -> Option<FilterRaster> {
    if mode <= 12 {
        b.charge(frame_bytes(src.w.max(backdrop.w), src.h.max(backdrop.h))?)?;
        return crate::svg::filter::composite_colrv1(src, backdrop, mode);
    }
    let bm = BlendMode::from_name(BlendName::from_composite_mode(mode).pdf_name());
    b.charge(frame_bytes(backdrop.w, backdrop.h)?)?; // the clone below
    let mut out = backdrop.clone();
    blend_over(&mut out, src, bm);
    Some(out)
}

impl Colrv1 {
    /// Rasterize the COLRv1 paint graph of `base_gid` drawn at baseline origin
    /// `(x, baseline)` for text `size` (points) with foreground `fg`. Returns the
    /// PNG plus its PDF-space placement box, or `None` if the glyph isn't a v1
    /// base glyph, has no drawable outline, or exceeds the visit/allocation
    /// budgets even after bounded resolution retries.
    pub(crate) fn raster_glyph(
        &self,
        base_gid: u16,
        face: &TrueTypeFont,
        x: f64,
        baseline: f64,
        size: f64,
        fg: [f64; 3],
    ) -> Option<Colrv1Raster> {
        self.raster_glyph_budgeted(
            base_gid,
            face,
            x,
            baseline,
            size,
            fg,
            VISIT_BUDGET,
            BYTE_BUDGET,
            MAX_ATTEMPTS,
        )
    }

    /// [`raster_glyph`](Self::raster_glyph) with explicit budgets and retry count
    /// (the public entry point uses the defaults). Each attempt halves the device
    /// resolution; a visit-budget exhaustion fails outright (resolution cannot
    /// add visits), while allocation exhaustion retries lower before giving up.
    #[allow(clippy::too_many_arguments)]
    fn raster_glyph_budgeted(
        &self,
        base_gid: u16,
        face: &TrueTypeFont,
        x: f64,
        baseline: f64,
        size: f64,
        fg: [f64; 3],
        visit_budget: usize,
        byte_budget: usize,
        attempts: usize,
    ) -> Option<Colrv1Raster> {
        let idx = self
            .base_paints
            .binary_search_by_key(&base_gid, |p| p.0)
            .ok()?;
        let root = self.base_paints[idx].1 as usize;
        if !size.is_finite() || size <= 0.0 {
            return None;
        }
        let s = size / face.units_per_em().max(1.0);
        if !self.has_bounded_definition(base_gid) {
            return None;
        }

        // A root ClipBox directly defines the drawing surface. Otherwise derive
        // bounds from the transformed outlines, using the same budgeted walk as
        // native output.
        let root_clip = self.clip_box(base_gid);
        if root_clip.is_some() {
            let layers = self.layers(base_gid)?;
            if layers
                .iter()
                .all(|layer| face.glyph_polygons(layer.gid).is_empty())
                && !self.has_unbounded_leaf(base_gid)
            {
                return None;
            }
        }
        let (bx0, by0, bx1, by1) = if let Some(c) = root_clip {
            (
                x + c[0] * s,
                baseline + c[1] * s,
                x + c[2] * s,
                baseline + c[3] * s,
            )
        } else {
            let layers = self.layers(base_gid)?;
            let mut b = [
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
            ];
            for layer in &layers {
                let t = layer.transform;
                for contour in face.glyph_polygons(layer.gid) {
                    for (fx, fy) in contour {
                        let (tx, ty) = map(&t, fx, fy);
                        let (px, py) = (x + tx * s, baseline + ty * s);
                        b[0] = b[0].min(px);
                        b[1] = b[1].min(py);
                        b[2] = b[2].max(px);
                        b[3] = b[3].max(py);
                    }
                }
            }
            (b[0], b[1], b[2], b[3])
        };
        if ![bx0, by0, bx1, by1].iter().all(|v| v.is_finite()) {
            return None;
        }
        if !(bx1 > bx0 && by1 > by0) {
            return None; // no drawable geometry
        }
        let (w_pts, h_pts) = (bx1 - bx0, by1 - by0);

        // 8 px/pt, reduced uniformly so neither axis exceeds MAX_DIM.
        let mut base_scale = PX_PER_PT;
        if w_pts * base_scale > MAX_DIM as f64 {
            base_scale = MAX_DIM as f64 / w_pts;
        }
        if h_pts * base_scale > MAX_DIM as f64 {
            base_scale = (MAX_DIM as f64 / h_pts).min(base_scale);
        }

        for attempt in 0..attempts.max(1) {
            let scale = base_scale / 2f64.powi(attempt as i32);
            let w = ((w_pts * scale).ceil() as usize).clamp(1, MAX_DIM);
            let h = ((h_pts * scale).ceil() as usize).clamp(1, MAX_DIM);
            let Some(px_count) = w.checked_mul(h) else {
                continue;
            };
            let mut budget = Budget {
                visits: visit_budget,
                bytes: byte_budget,
            };
            // Reserve the final RGBA8 scanlines plus PNG encoder working memory.
            if budget.charge(px_count.checked_mul(8)?).is_none() {
                continue; // even the output does not fit at this resolution
            }
            let ctx = Ctx {
                face,
                fg,
                s,
                x,
                baseline,
                ox: bx0,
                oy: by1,
                scale,
                w,
                h,
            };
            let Some(buf) = self.eval(root, Affine::identity(), None, 0, &ctx, &mut budget) else {
                if budget.visits == 0 {
                    return None; // structural exhaustion: lower resolution won't help
                }
                continue; // allocation exhaustion: retry at half resolution
            };

            let mut rgba = vec![0u8; px_count * 4];
            for i in 0..px_count {
                let j = i * 4;
                for c in 0..4 {
                    rgba[j + c] = (buf.px[j + c].clamp(0.0, 1.0) * 255.0).round() as u8;
                }
            }
            let png = crate::raster::png::encode_png(w as u32, h as u32, &rgba);
            return Some(Colrv1Raster {
                png,
                x: bx0,
                y: by0,
                width: w_pts,
                height: h_pts,
            });
        }
        None
    }

    fn has_unbounded_leaf(&self, base_gid: u16) -> bool {
        let Ok(idx) = self.base_paints.binary_search_by_key(&base_gid, |p| p.0) else {
            return false;
        };
        let mut budget = VISIT_BUDGET;
        self.paint_has_unbounded_leaf(self.base_paints[idx].1 as usize, None, 0, &mut budget)
    }

    fn paint_has_unbounded_leaf(
        &self,
        off: usize,
        glyph: Option<u16>,
        depth: u8,
        budget: &mut usize,
    ) -> bool {
        let d = &self.colr;
        if depth > MAX_DEPTH || off == 0 || off >= d.len() || *budget == 0 {
            return false;
        }
        *budget -= 1;
        match d[off] {
            1 => {
                let num = d.get(off + 1).copied().unwrap_or(0) as usize;
                let first = be32(d, off + 2) as usize;
                let ll = self.layer_list_off as usize;
                if ll == 0 || ll + 4 > d.len() {
                    return false;
                }
                let total = be32(d, ll) as usize;
                for i in 0..num {
                    let li = first + i;
                    if li >= total {
                        break;
                    }
                    let po = ll + 4 + li * 4;
                    if po + 4 > d.len() {
                        break;
                    }
                    let child = ll + be32(d, po) as usize;
                    if self.paint_has_unbounded_leaf(child, glyph, depth + 1, budget) {
                        return true;
                    }
                }
                false
            }
            2..=9 => glyph.is_none(),
            10 => self.paint_has_unbounded_leaf(
                off + be24(d, off + 1) as usize,
                Some(be16(d, off + 4)),
                depth + 1,
                budget,
            ),
            11 => {
                let gid = be16(d, off + 1);
                let Ok(idx) = self.base_paints.binary_search_by_key(&gid, |p| p.0) else {
                    return false;
                };
                self.paint_has_unbounded_leaf(
                    self.base_paints[idx].1 as usize,
                    glyph,
                    depth + 1,
                    budget,
                )
            }
            12..=31 => self.paint_has_unbounded_leaf(
                off + be24(d, off + 1) as usize,
                glyph,
                depth + 1,
                budget,
            ),
            32 => {
                let src = off + be24(d, off + 1) as usize;
                let backdrop = off + be24(d, off + 5) as usize;
                self.paint_has_unbounded_leaf(src, glyph, depth + 1, budget)
                    || self.paint_has_unbounded_leaf(backdrop, glyph, depth + 1, budget)
            }
            _ => false,
        }
    }

    /// Evaluate a paint sub-tree into an isolated transparent buffer the size of
    /// the device frame. `PaintComposite` renders its source and backdrop into
    /// separate buffers before combining, preserving group isolation. Every
    /// invocation charges the shared visit budget and every allocation charges
    /// the byte budget; either exhausting returns `None` (controlled failure).
    fn eval(
        &self,
        off: usize,
        ctm: Affine,
        glyph: Option<u16>,
        depth: u8,
        ctx: &Ctx,
        b: &mut Budget,
    ) -> Option<FilterRaster> {
        b.visit()?; // global node-visit budget (stops exponential DAGs)
        let d = &self.colr;
        if depth > MAX_DEPTH || off == 0 || off >= d.len() {
            return blank(ctx.w, ctx.h, b);
        }
        match d[off] {
            // PaintColrLayers: source-over the run of LayerList children.
            1 => {
                let mut acc = blank(ctx.w, ctx.h, b)?;
                let num = d.get(off + 1).copied().unwrap_or(0) as usize;
                let first = be32(d, off + 2) as usize;
                let ll = self.layer_list_off as usize;
                if ll == 0 || ll + 4 > d.len() {
                    return Some(acc);
                }
                let total = be32(d, ll) as usize;
                for i in 0..num {
                    let li = first + i;
                    if li >= total {
                        break;
                    }
                    let po = ll + 4 + li * 4;
                    if po + 4 > d.len() {
                        break;
                    }
                    let child = ll + be32(d, po) as usize;
                    let c = self.eval(child, ctm, glyph, depth + 1, ctx, b)?;
                    blend_over(&mut acc, &c, BlendMode::Normal);
                }
                Some(acc)
            }
            // Solid / gradient leaf: fill the enclosing glyph outline, or the
            // whole bounded device frame when no PaintGlyph encloses the paint.
            2..=9 => {
                let mut buf = blank(ctx.w, ctx.h, b)?;
                if glyph.is_some() {
                    if let Some(layer) = self.leaf_layer(off, ctm, glyph, BlendName::Normal) {
                        paint_leaf(&mut buf, &layer, ctx, b)?;
                    }
                } else if let Some(layer) = self.leaf_layer(off, ctm, Some(0), BlendName::Normal) {
                    paint_unbounded_leaf(&mut buf, &layer, ctx);
                }
                Some(buf)
            }
            // PaintGlyph: set the clip glyph, recurse into the sub-paint.
            10 => {
                let sub = off + be24(d, off + 1) as usize;
                let gid = be16(d, off + 4);
                self.eval(sub, ctm, Some(gid), depth + 1, ctx, b)
            }
            // PaintColrGlyph: paint another base glyph's graph in place.
            11 => {
                let gid = be16(d, off + 1);
                match self.base_paints.binary_search_by_key(&gid, |p| p.0) {
                    Ok(i) => self.eval(
                        self.base_paints[i].1 as usize,
                        ctm,
                        glyph,
                        depth + 1,
                        ctx,
                        b,
                    ),
                    Err(_) => blank(ctx.w, ctx.h, b),
                }
            }
            // Transform / Translate / Scale / Rotate / Skew (+ Var variants).
            12..=31 => match self.transform_child(off, d[off]) {
                Some((sub, t)) => self.eval(sub, ctm.then(t), glyph, depth + 1, ctx, b),
                None => blank(ctx.w, ctx.h, b),
            },
            // PaintComposite: isolated backdrop + source, then the mode.
            32 => {
                let src = off + be24(d, off + 1) as usize;
                let mode = d.get(off + 4).copied().unwrap_or(3);
                let backdrop = off + be24(d, off + 5) as usize;
                let bd = self.eval(backdrop, ctm, glyph, depth + 1, ctx, b)?;
                let sr = self.eval(src, ctm, glyph, depth + 1, ctx, b)?;
                composite(&sr, &bd, mode, b)
            }
            _ => blank(ctx.w, ctx.h, b),
        }
    }

    /// Decode a transform paint (formats 12..=31) to its sub-paint offset and
    /// local affine. Mirrors the transform arms of `walk_paint`.
    fn transform_child(&self, off: usize, format: u8) -> Option<(usize, Affine)> {
        let d = &self.colr;
        let sub = off + be24(d, off + 1) as usize;
        let t = match format {
            12 | 13 => {
                let aff_off = off + be24(d, off + 4) as usize;
                let mut t = read_affine(d, aff_off);
                if format == 13 {
                    let vib = be32(d, aff_off + 24);
                    t.a += self.delta(vib, 0);
                    t.b += self.delta(vib, 1);
                    t.c += self.delta(vib, 2);
                    t.d += self.delta(vib, 3);
                    t.e += self.delta(vib, 4);
                    t.f += self.delta(vib, 5);
                }
                t
            }
            14 | 15 => {
                let mut dx = bei16(d, off + 4) as f64;
                let mut dy = bei16(d, off + 6) as f64;
                if format == 15 {
                    let vib = be32(d, off + 8);
                    dx += self.delta(vib, 0);
                    dy += self.delta(vib, 1);
                }
                Affine {
                    e: dx,
                    f: dy,
                    ..Affine::identity()
                }
            }
            16..=19 => {
                let mut sx = f2dot14(d, off + 4);
                let mut sy = f2dot14(d, off + 6);
                let around_center = format == 18 || format == 19;
                let (mut cx, mut cy) = if around_center {
                    (bei16(d, off + 8) as f64, bei16(d, off + 10) as f64)
                } else {
                    (0.0, 0.0)
                };
                if format == 17 || format == 19 {
                    let vib = be32(d, off + if around_center { 12 } else { 8 });
                    sx += self.delta(vib, 0) / 16384.0;
                    sy += self.delta(vib, 1) / 16384.0;
                    if around_center {
                        cx += self.delta(vib, 2);
                        cy += self.delta(vib, 3);
                    }
                }
                scale_around(sx, sy, cx, cy)
            }
            20..=23 => {
                let mut s = f2dot14(d, off + 4);
                let around_center = format == 22 || format == 23;
                let (mut cx, mut cy) = if around_center {
                    (bei16(d, off + 6) as f64, bei16(d, off + 8) as f64)
                } else {
                    (0.0, 0.0)
                };
                if format == 21 || format == 23 {
                    let vib = be32(d, off + if around_center { 10 } else { 6 });
                    s += self.delta(vib, 0) / 16384.0;
                    if around_center {
                        cx += self.delta(vib, 1);
                        cy += self.delta(vib, 2);
                    }
                }
                scale_around(s, s, cx, cy)
            }
            24..=27 => {
                let mut ang = f2dot14(d, off + 4);
                let around_center = format == 26 || format == 27;
                let (mut cx, mut cy) = if around_center {
                    (bei16(d, off + 6) as f64, bei16(d, off + 8) as f64)
                } else {
                    (0.0, 0.0)
                };
                if format == 25 || format == 27 {
                    let vib = be32(d, off + if around_center { 10 } else { 6 });
                    ang += self.delta(vib, 0) / 16384.0;
                    if around_center {
                        cx += self.delta(vib, 1);
                        cy += self.delta(vib, 2);
                    }
                }
                rotate_around(ang * std::f64::consts::PI, cx, cy)
            }
            28..=31 => {
                let mut sx_ang = f2dot14(d, off + 4);
                let mut sy_ang = f2dot14(d, off + 6);
                let around_center = format == 30 || format == 31;
                let (mut cx, mut cy) = if around_center {
                    (bei16(d, off + 8) as f64, bei16(d, off + 10) as f64)
                } else {
                    (0.0, 0.0)
                };
                if format == 29 || format == 31 {
                    let vib = be32(d, off + if around_center { 12 } else { 8 });
                    sx_ang += self.delta(vib, 0) / 16384.0;
                    sy_ang += self.delta(vib, 1) / 16384.0;
                    if around_center {
                        cx += self.delta(vib, 2);
                        cy += self.delta(vib, 3);
                    }
                }
                let kx = (sx_ang * std::f64::consts::PI).tan();
                let ky = (sy_ang * std::f64::consts::PI).tan();
                let skew = Affine {
                    a: 1.0,
                    b: ky,
                    c: -kx,
                    d: 1.0,
                    e: 0.0,
                    f: 0.0,
                };
                around(skew, cx, cy)
            }
            _ => return None,
        };
        Some((sub, t))
    }
}

/// Paint a solid or gradient without an enclosing PaintGlyph over the already
/// bounded device frame. The caller has verified the graph's boundedness.
fn paint_unbounded_leaf(buf: &mut FilterRaster, layer: &Colrv1Layer, ctx: &Ctx) {
    let m = ctx.device_affine(&layer.transform);
    let Some(inv) = invert(&m) else {
        return;
    };
    for py in 0..ctx.h {
        for px in 0..ctx.w {
            let (fx, fy) = map(&inv, px as f64 + 0.5, py as f64 + 0.5);
            let rgba = sample_fill(&layer.fill, fx, fy, ctx.fg);
            let j = (py * ctx.w + px) * 4;
            buf.px[j] = rgba[0].clamp(0.0, 1.0) as f32;
            buf.px[j + 1] = rgba[1].clamp(0.0, 1.0) as f32;
            buf.px[j + 2] = rgba[2].clamp(0.0, 1.0) as f32;
            buf.px[j + 3] = rgba[3].clamp(0.0, 1.0) as f32;
        }
    }
}

/// Paint one flattened layer into a transparent buffer: rasterize the glyph
/// outline to a coverage mask, then sample the fill per covered pixel. The edge
/// list and coverage mask are charged against the byte budget.
fn paint_leaf(
    buf: &mut FilterRaster,
    layer: &Colrv1Layer,
    ctx: &Ctx,
    b: &mut Budget,
) -> Option<()> {
    let contours = ctx.face.glyph_polygons(layer.gid);
    if contours.is_empty() {
        return Some(());
    }
    let m = ctx.device_affine(&layer.transform);
    let Some(inv) = invert(&m) else {
        return Some(());
    };
    let mut edges = Vec::new();
    for contour in &contours {
        if contour.len() < 2 {
            continue;
        }
        let pts: Vec<(f64, f64)> = contour.iter().map(|&(fx, fy)| map(&m, fx, fy)).collect();
        for i in 0..pts.len() {
            let (x0, y0) = pts[i];
            let (x1, y1) = pts[(i + 1) % pts.len()];
            edges.push(Edge { x0, y0, x1, y1 });
        }
    }
    if edges.is_empty() {
        return Some(());
    }
    // Edge list, the mask's `w*h` f32 coverage grid, and the scanline accumulator
    // row (`w` f64) plus a small per-row crossing overhead.
    b.charge(edges.len().checked_mul(std::mem::size_of::<Edge>())?)?;
    b.charge(ctx.w.checked_mul(ctx.h)?.checked_mul(4)?)?;
    b.charge(ctx.w.checked_mul(8)?.checked_add(64)?)?;
    let mask = ClipMask::from_edges(ctx.w as u32, ctx.h as u32, &edges, false);
    for py in 0..ctx.h {
        for px in 0..ctx.w {
            let cov = mask.cover[py * ctx.w + px] as f64;
            if cov <= 0.0 {
                continue;
            }
            let (fx, fy) = map(&inv, px as f64 + 0.5, py as f64 + 0.5);
            let rgba = sample_fill(&layer.fill, fx, fy, ctx.fg);
            let j = (py * ctx.w + px) * 4;
            buf.px[j] = rgba[0].clamp(0.0, 1.0) as f32;
            buf.px[j + 1] = rgba[1].clamp(0.0, 1.0) as f32;
            buf.px[j + 2] = rgba[2].clamp(0.0, 1.0) as f32;
            buf.px[j + 3] = (rgba[3] * cov).clamp(0.0, 1.0) as f32;
        }
    }
    Some(())
}

/// Sample a fill at a local font-unit point, returning straight RGBA. Gradient
/// stops interpolate colour **and alpha** per stop (never averaged).
fn sample_fill(fill: &PaintFill, fx: f64, fy: f64, fg: [f64; 3]) -> [f64; 4] {
    match fill {
        PaintFill::Solid {
            rgb,
            alpha,
            use_foreground,
        } => {
            let c = if *use_foreground { fg } else { *rgb };
            [c[0], c[1], c[2], *alpha]
        }
        PaintFill::Linear {
            p0,
            p1,
            p2,
            extend,
            stops,
        } => {
            let (ex, ey) = effective_p1(*p0, *p1, *p2);
            let (dx, dy) = (ex - p0.0, ey - p0.1);
            let len2 = dx * dx + dy * dy;
            let t = if len2 < 1e-12 {
                0.0
            } else {
                ((fx - p0.0) * dx + (fy - p0.1) * dy) / len2
            };
            sample_stops(stops, t, fg, *extend)
        }
        PaintFill::Radial {
            c0,
            r0,
            c1,
            r1,
            extend,
            stops,
        } => match radial_t(*c0, *r0, *c1, *r1, fx, fy) {
            Some(t) => sample_stops(stops, t, fg, *extend),
            None => [0.0; 4],
        },
        PaintFill::Sweep {
            center,
            start_angle,
            end_angle,
            extend,
            stops,
        } => {
            if *extend != GradientExtend::Pad && (start_angle - end_angle).abs() < 1e-9 {
                [0.0; 4]
            } else {
                sample_stops(
                    stops,
                    sweep_t(*center, *start_angle, *end_angle, fx, fy),
                    fg,
                    *extend,
                )
            }
        }
    }
}

/// The effective axial endpoint for a linear gradient with rotation reference
/// `p2` (mirrors `document::colrv1_linear_effective_p1`).
fn effective_p1(p0: (f64, f64), p1: (f64, f64), p2: (f64, f64)) -> (f64, f64) {
    let (rx, ry) = (p2.0 - p0.0, p2.1 - p0.1);
    let rlen = (rx * rx + ry * ry).sqrt();
    if rlen < 1e-9 {
        return p1;
    }
    let (nx, ny) = (-ry / rlen, rx / rlen);
    let (dx, dy) = (p1.0 - p0.0, p1.1 - p0.1);
    let proj = dx * nx + dy * ny;
    (p0.0 + proj * nx, p0.1 + proj * ny)
}

/// The radial-gradient parameter `t` for a point: solve for the interpolated
/// circle `(c0,r0)→(c1,r1)` passing through it, taking the outermost root with a
/// non-negative radius. Returns `None` outside the painted cone/strip. The
/// selected ColorLine extend is applied later by `sample_stops`.
fn radial_t(c0: (f64, f64), r0: f64, c1: (f64, f64), r1: f64, px: f64, py: f64) -> Option<f64> {
    let (cdx, cdy) = (c1.0 - c0.0, c1.1 - c0.1);
    let dr = r1 - r0;
    let (dpx, dpy) = (px - c0.0, py - c0.1);
    let a = cdx * cdx + cdy * cdy - dr * dr;
    let b = -2.0 * (dpx * cdx + dpy * cdy + r0 * dr);
    let c = dpx * dpx + dpy * dpy - r0 * r0;
    let mut best = f64::NEG_INFINITY;
    if a.abs() < 1e-12 {
        if b.abs() > 1e-12 {
            let t = -c / b;
            if r0 + t * dr >= 0.0 {
                best = t;
            }
        }
    } else {
        let disc = b * b - 4.0 * a * c;
        if disc >= 0.0 {
            let sq = disc.sqrt();
            for t in [(-b + sq) / (2.0 * a), (-b - sq) / (2.0 * a)] {
                if r0 + t * dr >= 0.0 && t > best {
                    best = t;
                }
            }
        }
    }
    if best == f64::NEG_INFINITY {
        return None;
    }
    Some(best)
}

/// The sweep (conic) parameter `t` for a point about `center`, from `start_angle`
/// to `end_angle` in either direction (a full turn when they coincide for pad).
/// Angles are in the font-unit frame (y up). Returns the raw angular parameter, including
/// values outside a partial arc; `sample_stops` applies the ColorLine extend.
fn sweep_t(center: (f64, f64), start: f64, end: f64, px: f64, py: f64) -> f64 {
    let tau = std::f64::consts::TAU;
    let theta = (py - center.1).atan2(px - center.0).rem_euclid(tau);
    let mut sweep = end - start;
    if sweep.abs() < 1e-9 {
        sweep = tau;
    }
    if sweep >= tau - 1e-9 {
        return (theta - start).rem_euclid(tau) / tau;
    }
    (theta - start) / sweep
}

/// Sample a stop ramp at `t` using the OpenType-required linear-light,
/// premultiplied-alpha interpolation; `extend` controls positions outside the
/// stop range. Foreground stops resolve to `fg`.
fn sample_stops(stops: &[Colrv1Stop], t: f64, fg: [f64; 3], extend: GradientExtend) -> [f64; 4] {
    let rgba = |s: &Colrv1Stop| {
        let c = if s.use_foreground { fg } else { s.rgb };
        [c[0], c[1], c[2], s.alpha]
    };
    let Some(first) = stops.first() else {
        return [0.0; 4];
    };
    let last = &stops[stops.len() - 1];
    let t = extend.apply(t, first.offset, last.offset);
    let upper = stops.partition_point(|stop| stop.offset <= t);
    if upper == 0 {
        return rgba(first);
    }
    if upper == stops.len() {
        return rgba(last);
    }
    let a = &stops[upper - 1];
    if a.offset == t {
        return rgba(a);
    }
    let b = &stops[upper];
    let span = (b.offset - a.offset).max(1e-9);
    let f = ((t - a.offset) / span).clamp(0.0, 1.0);
    let (ca, cb) = (rgba(a), rgba(b));
    let alpha = ca[3] + (cb[3] - ca[3]) * f;
    if alpha <= 0.0 {
        return [0.0; 4];
    }
    let mut out = [0.0, 0.0, 0.0, alpha];
    for c in 0..3 {
        let pa = srgb_to_linear(ca[c]) * ca[3];
        let pb = srgb_to_linear(cb[c]) * cb[3];
        let premultiplied = pa + (pb - pa) * f;
        out[c] = linear_to_srgb(premultiplied / alpha);
    }
    out
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::raster::png_decode::{decode_png, DecodedImage};

    // ── fixtures ─────────────────────────────────────────────────────────────

    /// A minimal TrueType face whose gid 1 is a full-em square
    /// `(0,0)-(1000,1000)` — coverage 1 across the whole frame.
    fn full_frame_face() -> TrueTypeFont {
        let mut glyf = Vec::new();
        glyf.extend_from_slice(&1i16.to_be_bytes()); // numContours
        for v in [0i16, 0, 1000, 1000] {
            glyf.extend_from_slice(&v.to_be_bytes()); // xMin yMin xMax yMax
        }
        glyf.extend_from_slice(&3u16.to_be_bytes()); // endPts[0]
        glyf.extend_from_slice(&0u16.to_be_bytes()); // instructionLength
        glyf.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]); // on-curve, 16-bit coords
        for dx in [0i16, 1000, 0, -1000] {
            glyf.extend_from_slice(&dx.to_be_bytes());
        }
        for dy in [0i16, 0, 1000, 0] {
            glyf.extend_from_slice(&dy.to_be_bytes());
        }
        let mut loca = Vec::new();
        for v in [0u32, 0, glyf.len() as u32] {
            loca.extend_from_slice(&v.to_be_bytes()); // gid0 empty, gid1 = glyf
        }
        let mut head = vec![0u8; 54];
        head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
        head[18..20].copy_from_slice(&1000u16.to_be_bytes()); // unitsPerEm
        head[50..52].copy_from_slice(&1i16.to_be_bytes()); // indexToLocFormat = long
        let mut maxp = Vec::new();
        maxp.extend_from_slice(&0x0000_5000u32.to_be_bytes()); // version 0.5
        maxp.extend_from_slice(&2u16.to_be_bytes()); // numGlyphs
        let tables: [(&[u8; 4], Vec<u8>); 4] = [
            (b"head", head),
            (b"maxp", maxp),
            (b"loca", loca),
            (b"glyf", glyf),
        ];
        let mut out = Vec::new();
        out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        out.extend_from_slice(&(tables.len() as u16).to_be_bytes());
        out.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        let mut offset = 12 + tables.len() * 16;
        for (tag, data) in &tables {
            out.extend_from_slice(*tag);
            out.extend_from_slice(&0u32.to_be_bytes()); // checksum
            out.extend_from_slice(&(offset as u32).to_be_bytes());
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            offset += data.len();
        }
        for (_, data) in &tables {
            out.extend_from_slice(data);
        }
        TrueTypeFont::parse(&out).expect("minimal face parses")
    }

    /// CPAL palette 0 from RGBA entries (records stored BGRA).
    fn cpal(entries: &[[u8; 4]]) -> Vec<u8> {
        let n = entries.len() as u16;
        let mut c = vec![0, 0];
        c.extend_from_slice(&n.to_be_bytes());
        c.extend_from_slice(&[0, 1]); // numPalettes
        c.extend_from_slice(&n.to_be_bytes());
        c.extend_from_slice(&[0, 0, 0, 14]); // colorRecordsArrayOffset
        c.extend_from_slice(&[0, 0]); // colorRecordIndices[0]
        for e in entries {
            c.extend_from_slice(&[e[2], e[1], e[0], e[3]]);
        }
        c
    }

    fn f2(v: f64) -> [u8; 2] {
        ((v * 16384.0).round() as i16).to_be_bytes()
    }
    fn o24(v: usize) -> [u8; 3] {
        let b = (v as u32).to_be_bytes();
        [b[1], b[2], b[3]]
    }

    /// Assembles a COLR v1 table: paints are emitted into a blob (sub-offsets
    /// relative to each paint's own start), then wrapped with a BaseGlyphList
    /// and an optional LayerList.
    struct PaintBuf {
        b: Vec<u8>,
        layers: Vec<usize>,
    }
    impl PaintBuf {
        fn new() -> Self {
            PaintBuf {
                b: Vec::new(),
                layers: Vec::new(),
            }
        }
        fn solid(&mut self, pi: u16, alpha: f64) -> usize {
            let off = self.b.len();
            self.b.push(2);
            self.b.extend_from_slice(&pi.to_be_bytes());
            self.b.extend_from_slice(&f2(alpha));
            off
        }
        fn glyph(&mut self, gid: u16, sub: impl FnOnce(&mut Self) -> usize) -> usize {
            let off = self.b.len();
            self.b.push(10);
            self.b.extend_from_slice(&[0, 0, 0]);
            self.b.extend_from_slice(&gid.to_be_bytes());
            let s = sub(self);
            self.b[off + 1..off + 4].copy_from_slice(&o24(s - off));
            off
        }
        fn composite(
            &mut self,
            mode: u8,
            src: impl FnOnce(&mut Self) -> usize,
            bd: impl FnOnce(&mut Self) -> usize,
        ) -> usize {
            let off = self.b.len();
            self.b.push(32);
            self.b.extend_from_slice(&[0, 0, 0]);
            self.b.push(mode);
            self.b.extend_from_slice(&[0, 0, 0]);
            let s = src(self);
            let d = bd(self);
            self.b[off + 1..off + 4].copy_from_slice(&o24(s - off));
            self.b[off + 5..off + 8].copy_from_slice(&o24(d - off));
            off
        }
        fn colr_layers(&mut self, children: &[usize]) -> usize {
            let off = self.b.len();
            let first = self.layers.len();
            self.layers.extend_from_slice(children);
            self.b.push(1);
            self.b.push(children.len() as u8);
            self.b.extend_from_slice(&(first as u32).to_be_bytes());
            off
        }
        fn colr_glyph(&mut self, gid: u16) -> usize {
            let off = self.b.len();
            self.b.push(11);
            self.b.extend_from_slice(&gid.to_be_bytes());
            off
        }
        fn translate(&mut self, dx: i16, dy: i16, sub: impl FnOnce(&mut Self) -> usize) -> usize {
            let off = self.b.len();
            self.b.push(14);
            self.b.extend_from_slice(&[0, 0, 0]);
            self.b.extend_from_slice(&dx.to_be_bytes());
            self.b.extend_from_slice(&dy.to_be_bytes());
            let s = sub(self);
            self.b[off + 1..off + 4].copy_from_slice(&o24(s - off));
            off
        }
        fn transform(&mut self, values: [i32; 6], sub: impl FnOnce(&mut Self) -> usize) -> usize {
            let off = self.b.len();
            self.b.push(12);
            self.b.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
            let s = sub(self);
            let aff = self.b.len();
            for value in values {
                self.b.extend_from_slice(&value.to_be_bytes());
            }
            self.b[off + 1..off + 4].copy_from_slice(&o24(s - off));
            self.b[off + 4..off + 7].copy_from_slice(&o24(aff - off));
            off
        }
        fn color_line_extend(&mut self, stops: &[(f64, u16, f64)], extend: u8) -> usize {
            let cl = self.b.len();
            self.b.push(extend);
            self.b
                .extend_from_slice(&(stops.len() as u16).to_be_bytes());
            for &(so, pi, al) in stops {
                self.b.extend_from_slice(&f2(so));
                self.b.extend_from_slice(&pi.to_be_bytes());
                self.b.extend_from_slice(&f2(al));
            }
            cl
        }
        fn linear(
            &mut self,
            p0: (i16, i16),
            p1: (i16, i16),
            p2: (i16, i16),
            stops: &[(f64, u16, f64)],
        ) -> usize {
            self.linear_extend(p0, p1, p2, stops, 0)
        }
        fn linear_extend(
            &mut self,
            p0: (i16, i16),
            p1: (i16, i16),
            p2: (i16, i16),
            stops: &[(f64, u16, f64)],
            extend: u8,
        ) -> usize {
            let off = self.b.len();
            self.b.push(4);
            self.b.extend_from_slice(&[0, 0, 0]);
            for v in [p0.0, p0.1, p1.0, p1.1, p2.0, p2.1] {
                self.b.extend_from_slice(&v.to_be_bytes());
            }
            let cl = self.color_line_extend(stops, extend);
            self.b[off + 1..off + 4].copy_from_slice(&o24(cl - off));
            off
        }
        fn radial(
            &mut self,
            c0: (i16, i16),
            r0: u16,
            c1: (i16, i16),
            r1: u16,
            stops: &[(f64, u16, f64)],
        ) -> usize {
            self.radial_extend(c0, r0, c1, r1, stops, 0)
        }
        fn radial_extend(
            &mut self,
            c0: (i16, i16),
            r0: u16,
            c1: (i16, i16),
            r1: u16,
            stops: &[(f64, u16, f64)],
            extend: u8,
        ) -> usize {
            let off = self.b.len();
            self.b.push(6);
            self.b.extend_from_slice(&[0, 0, 0]);
            self.b.extend_from_slice(&c0.0.to_be_bytes());
            self.b.extend_from_slice(&c0.1.to_be_bytes());
            self.b.extend_from_slice(&r0.to_be_bytes());
            self.b.extend_from_slice(&c1.0.to_be_bytes());
            self.b.extend_from_slice(&c1.1.to_be_bytes());
            self.b.extend_from_slice(&r1.to_be_bytes());
            let cl = self.color_line_extend(stops, extend);
            self.b[off + 1..off + 4].copy_from_slice(&o24(cl - off));
            off
        }
        fn sweep(
            &mut self,
            center: (i16, i16),
            start: f64,
            end: f64,
            stops: &[(f64, u16, f64)],
        ) -> usize {
            self.sweep_extend(center, start, end, stops, 0)
        }
        fn sweep_extend(
            &mut self,
            center: (i16, i16),
            start: f64,
            end: f64,
            stops: &[(f64, u16, f64)],
            extend: u8,
        ) -> usize {
            let off = self.b.len();
            self.b.push(8);
            self.b.extend_from_slice(&[0, 0, 0]);
            self.b.extend_from_slice(&center.0.to_be_bytes());
            self.b.extend_from_slice(&center.1.to_be_bytes());
            self.b.extend_from_slice(&f2(start));
            self.b.extend_from_slice(&f2(end));
            let cl = self.color_line_extend(stops, extend);
            self.b[off + 1..off + 4].copy_from_slice(&o24(cl - off));
            off
        }
        fn finalize(&self, bases: &[(u16, usize)]) -> Vec<u8> {
            let base_list_off = 34usize;
            let base_list_len = 4 + bases.len() * 6;
            let layer_list_off = base_list_off + base_list_len;
            let has_layers = !self.layers.is_empty();
            let layer_list_len = if has_layers {
                4 + self.layers.len() * 4
            } else {
                0
            };
            let paints_start = layer_list_off + layer_list_len;
            let mut colr = vec![0u8; 34];
            colr[0..2].copy_from_slice(&1u16.to_be_bytes()); // version 1
            colr[14..18].copy_from_slice(&(base_list_off as u32).to_be_bytes());
            colr[18..22].copy_from_slice(
                &(if has_layers { layer_list_off as u32 } else { 0 }).to_be_bytes(),
            );
            colr.extend_from_slice(&(bases.len() as u32).to_be_bytes());
            for &(gid, root) in bases {
                colr.extend_from_slice(&gid.to_be_bytes());
                let abs = paints_start + root;
                colr.extend_from_slice(&((abs - base_list_off) as u32).to_be_bytes());
            }
            if has_layers {
                colr.extend_from_slice(&(self.layers.len() as u32).to_be_bytes());
                for &lo in &self.layers {
                    let abs = paints_start + lo;
                    colr.extend_from_slice(&((abs - layer_list_off) as u32).to_be_bytes());
                }
            }
            colr.extend_from_slice(&self.b);
            colr
        }
    }

    fn with_clip_list(mut colr: Vec<u8>, clips: &[(u16, u16, [i16; 4])]) -> Vec<u8> {
        let list = colr.len();
        colr[22..26].copy_from_slice(&(list as u32).to_be_bytes());
        colr.push(1);
        colr.extend_from_slice(&(clips.len() as u32).to_be_bytes());
        let mut records = Vec::new();
        for &(start, end, _) in clips {
            records.push(colr.len());
            colr.extend_from_slice(&start.to_be_bytes());
            colr.extend_from_slice(&end.to_be_bytes());
            colr.extend_from_slice(&[0, 0, 0]);
        }
        for (record, &(_, _, bounds)) in records.into_iter().zip(clips) {
            let relative = (colr.len() - list) as u32;
            colr[record + 4..record + 7].copy_from_slice(&relative.to_be_bytes()[1..]);
            colr.push(1);
            for value in bounds {
                colr.extend_from_slice(&value.to_be_bytes());
            }
        }
        colr
    }

    fn render(cg: &Colrv1, face: &TrueTypeFont, gid: u16, size: f64) -> DecodedImage {
        let r = cg
            .raster_glyph(gid, face, 0.0, 0.0, size, [0.0, 0.0, 0.0])
            .expect("raster");
        decode_png(&r.png).expect("decode")
    }
    fn px(img: &DecodedImage, x: usize, y: usize) -> [u8; 4] {
        let j = (y * img.width as usize + x) * 4;
        [
            img.rgba[j],
            img.rgba[j + 1],
            img.rgba[j + 2],
            img.rgba[j + 3],
        ]
    }

    // ── tests ────────────────────────────────────────────────────────────────

    /// All 13 Porter-Duff modes, red α=.75 over blue α=.75 — the same RGBA8
    /// references as `svg::filter::colrv1_composite_modes_rgba8`.
    #[test]
    fn composite_modes_match_porter_duff_references() {
        let face = full_frame_face();
        let cpal = cpal(&[[255, 0, 0, 255], [0, 0, 255, 255]]);
        let expected: [(u8, [u8; 4]); 13] = [
            (0, [0, 0, 0, 0]),
            (1, [255, 0, 0, 191]),
            (2, [0, 0, 255, 191]),
            (3, [231, 0, 124, 239]),
            (4, [124, 0, 231, 239]),
            (5, [255, 0, 0, 143]),
            (6, [0, 0, 255, 143]),
            (7, [255, 0, 0, 48]),
            (8, [0, 0, 255, 48]),
            (9, [225, 0, 137, 191]),
            (10, [137, 0, 225, 191]),
            (11, [188, 0, 188, 96]),
            (12, [225, 0, 225, 255]),
        ];
        for (mode, want) in expected {
            let mut pb = PaintBuf::new();
            let root = pb.composite(
                mode,
                |p| p.glyph(1, |p| p.solid(0, 0.75)),
                |p| p.glyph(1, |p| p.solid(1, 0.75)),
            );
            let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
            let img = render(&cg, &face, 7, 10.0);
            let c = px(&img, img.width as usize / 2, img.height as usize / 2);
            assert_eq!(c, want, "COLRv1 mode {mode}");
        }
    }

    #[test]
    fn src_in_bounds_unbounded_source_by_backdrop() {
        let face = full_frame_face();
        let cpal = cpal(&[[255, 0, 0, 255], [0, 0, 255, 255]]);
        let mut pb = PaintBuf::new();
        let root = pb.composite(5, |p| p.solid(0, 0.5), |p| p.glyph(1, |p| p.solid(1, 1.0)));
        let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
        let img = render(&cg, &face, 7, 10.0);
        assert_eq!(px(&img, 40, 40), [255, 0, 0, 128]);
    }

    #[test]
    fn dest_in_bounds_unbounded_backdrop_by_source() {
        let face = full_frame_face();
        let cpal = cpal(&[[255, 0, 0, 255], [0, 0, 255, 255]]);
        let mut pb = PaintBuf::new();
        let root = pb.composite(6, |p| p.glyph(1, |p| p.solid(1, 0.5)), |p| p.solid(0, 1.0));
        let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
        let img = render(&cg, &face, 7, 10.0);
        assert_eq!(px(&img, 40, 40), [255, 0, 0, 128]);
    }

    #[test]
    fn pdf_blend_uses_isolated_backdrop_alpha() {
        let face = full_frame_face();
        let cpal = cpal(&[[255, 0, 0, 255], [0, 0, 255, 255]]);
        let mut pb = PaintBuf::new();
        let root = pb.composite(
            23,
            |p| p.glyph(1, |p| p.solid(0, 1.0)),
            |p| p.glyph(1, |p| p.solid(1, 0.5)),
        );
        let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
        let img = render(&cg, &face, 7, 10.0);
        assert_eq!(px(&img, 40, 40), [188, 0, 0, 255]);
    }

    /// Flat group: opaque green, then a SRC_IN group (red .75 / blue .75).
    #[test]
    fn flat_src_in_group_over_green() {
        let face = full_frame_face();
        let cpal = cpal(&[[0, 255, 0, 255], [255, 0, 0, 255], [0, 0, 255, 255]]);
        let mut pb = PaintBuf::new();
        let root = pb.composite(
            3, // SRC_OVER the group onto the green base
            |p| {
                p.composite(
                    5, // SRC_IN
                    |p| p.glyph(1, |p| p.solid(1, 0.75)),
                    |p| p.glyph(1, |p| p.solid(2, 0.75)),
                )
            },
            |p| p.glyph(1, |p| p.solid(0, 1.0)),
        );
        let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
        let img = render(&cg, &face, 7, 10.0);
        assert_eq!(px(&img, 40, 40), [198, 177, 0, 255]);
    }

    /// Nested isolation: green base; outer SRC_IN (backdrop blue .75, source =
    /// inner SRC_OVER (backdrop yellow .25, source red .5)).
    #[test]
    fn nested_composite_isolation() {
        let face = full_frame_face();
        let cpal = cpal(&[
            [0, 255, 0, 255],
            [255, 0, 0, 255],
            [0, 0, 255, 255],
            [255, 255, 0, 255],
        ]);
        let mut pb = PaintBuf::new();
        let root = pb.composite(
            3,
            |p| {
                p.composite(
                    5, // outer SRC_IN
                    |p| {
                        p.composite(
                            3,                                    // inner SRC_OVER
                            |p| p.glyph(1, |p| p.solid(1, 0.5)),  // red source
                            |p| p.glyph(1, |p| p.solid(3, 0.25)), // yellow backdrop
                        )
                    },
                    |p| p.glyph(1, |p| p.solid(2, 0.75)), // blue backdrop
                )
            },
            |p| p.glyph(1, |p| p.solid(0, 1.0)), // green base
        );
        let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
        let img = render(&cg, &face, 7, 10.0);
        assert_eq!(px(&img, 40, 40), [182, 207, 0, 255]);
    }

    /// A linear gradient interpolates alpha per stop (not a uniform mean).
    #[test]
    fn gradient_alpha_interpolated_per_stop() {
        let face = full_frame_face();
        let cpal = cpal(&[[255, 0, 0, 255]]);
        let mut pb = PaintBuf::new();
        let root = pb.glyph(1, |p| {
            p.linear(
                (0, 0),
                (1000, 0),
                (0, 1000),
                &[(0.0, 0, 1.0), (1.0, 0, 0.0)],
            )
        });
        let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
        assert!(cg.needs_raster(7), "per-stop alpha needs raster sampling");
        let img = render(&cg, &face, 7, 10.0);
        let left = px(&img, 2, 40)[3];
        let mid = px(&img, 40, 40)[3];
        let right = px(&img, 77, 40)[3];
        assert!(left > 200, "near start alpha ~1, got {left}");
        assert!(right < 60, "near end alpha ~0, got {right}");
        assert!((100..160).contains(&mid), "mid alpha ~0.5, got {mid}");
        assert_eq!(&px(&img, 40, 40)[..3], &[255, 0, 0], "hue stays red");
    }

    #[test]
    fn pad_uniform_alpha_uses_linear_light_raster() {
        let cpal = cpal(&[[255, 0, 0, 255]]);
        let mut pb = PaintBuf::new();
        let root = pb.glyph(1, |p| {
            p.linear(
                (0, 0),
                (1000, 0),
                (0, 1000),
                &[(0.0, 0, 0.5), (1.0, 0, 0.5)],
            )
        });
        let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
        assert!(cg.needs_raster(7), "COLR stops interpolate in linear light");
    }

    #[test]
    fn pad_radial_inner_radius_uses_raster() {
        let cpal = cpal(&[[255, 0, 0, 255], [0, 0, 255, 255]]);
        let mut pb = PaintBuf::new();
        let root = pb.glyph(1, |p| {
            p.radial(
                (500, 500),
                100,
                (500, 500),
                500,
                &[(0.0, 0, 1.0), (1.0, 1, 1.0)],
            )
        });
        let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
        assert!(
            cg.needs_raster(7),
            "nonzero inner radius needs raster sampling"
        );
    }

    #[test]
    fn pad_radial_zero_inner_radius_uses_linear_light_raster() {
        let cpal = cpal(&[[255, 0, 0, 255], [0, 0, 255, 255]]);
        let mut pb = PaintBuf::new();
        let root = pb.glyph(1, |p| {
            p.radial(
                (500, 500),
                0,
                (500, 500),
                500,
                &[(0.0, 0, 1.0), (1.0, 1, 1.0)],
            )
        });
        let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
        assert!(cg.needs_raster(7), "COLR stops interpolate in linear light");
    }

    #[test]
    fn pad_radial_focus_outside_outer_circle_uses_raster() {
        let cpal = cpal(&[[255, 0, 0, 255], [0, 0, 255, 255]]);
        let mut pb = PaintBuf::new();
        let root = pb.glyph(1, |p| {
            p.radial((0, 0), 0, (100, 0), 50, &[(0.0, 0, 1.0), (1.0, 1, 1.0)])
        });
        let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
        assert!(
            cg.needs_raster(7),
            "outside focus needs transparent cone handling"
        );
    }

    #[test]
    fn pad_radial_tangent_or_degenerate_focus_uses_raster() {
        let cpal = cpal(&[[255, 0, 0, 255], [0, 0, 255, 255]]);
        for (c1, r1) in [((300, 400), 500), ((0, 0), 0)] {
            let mut pb = PaintBuf::new();
            let root = pb.glyph(1, |p| {
                p.radial((0, 0), 0, c1, r1, &[(0.0, 0, 1.0), (1.0, 1, 1.0)])
            });
            let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
            assert!(
                cg.needs_raster(7),
                "focus must be strictly inside outer circle"
            );
        }
    }

    #[test]
    fn pad_stop_domain_outside_unit_interval_uses_raster() {
        let cpal = cpal(&[[255, 0, 0, 255], [0, 0, 255, 255]]);
        let mut pb = PaintBuf::new();
        let root = pb.glyph(1, |p| {
            p.linear(
                (0, 0),
                (1000, 0),
                (0, 1000),
                &[(0.2, 0, 1.0), (1.5, 1, 1.0)],
            )
        });
        let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
        assert!(
            cg.needs_raster(7),
            "native stops must span exactly zero to one"
        );
    }

    #[test]
    fn linear_repeat_and_reflect_reach_raster() {
        let face = full_frame_face();
        let cpal = cpal(&[[255, 0, 0, 255], [0, 0, 255, 255]]);
        for (extend, expected) in [(1, [225, 0, 137, 255]), (2, [137, 0, 225, 255])] {
            let mut pb = PaintBuf::new();
            let root = pb.glyph(1, |p| {
                p.linear_extend(
                    (0, 0),
                    (405, 0),
                    (0, 405),
                    &[(0.0, 0, 1.0), (1.0, 1, 1.0)],
                    extend,
                )
            });
            let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
            assert!(cg.needs_raster(7), "extend {extend} needs raster sampling");
            let img = render(&cg, &face, 7, 10.0);
            assert_eq!(px(&img, 40, 40), expected, "extend {extend} at t=1.25");
        }
    }

    #[test]
    fn radial_parameter_is_not_clamped_before_extend() {
        let t = radial_t((0.0, 0.0), 0.0, (0.0, 0.0), 400.0, 500.0, 0.0).expect("inside cone");
        assert!((t - 1.25).abs() < 1e-9, "raw radial parameter: {t}");
    }

    #[test]
    fn radial_repeat_and_reflect_reach_raster() {
        let face = full_frame_face();
        let cpal = cpal(&[[255, 0, 0, 255], [0, 0, 255, 255]]);
        for (extend, expected) in [(1, [225, 0, 137, 255]), (2, [137, 0, 225, 255])] {
            let mut pb = PaintBuf::new();
            let root = pb.glyph(1, |p| {
                p.radial_extend(
                    (405, 305),
                    0,
                    (405, 305),
                    400,
                    &[(0.0, 0, 1.0), (1.0, 1, 1.0)],
                    extend,
                )
            });
            let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
            assert!(cg.needs_raster(7));
            let img = render(&cg, &face, 7, 12.5);
            assert_eq!(img.width, 100);
            assert_eq!(px(&img, 80, 39), expected, "radial extend {extend}");
        }
    }

    #[test]
    fn gradient_midpoint_uses_linear_light_srgb() {
        let stops = vec![
            Colrv1Stop {
                offset: 0.0,
                rgb: [1.0, 0.0, 0.0],
                alpha: 1.0,
                use_foreground: false,
            },
            Colrv1Stop {
                offset: 1.0,
                rgb: [0.0, 0.0, 1.0],
                alpha: 1.0,
                use_foreground: false,
            },
        ];
        let color = sample_stops(&stops, 0.5, [0.0; 3], GradientExtend::Pad);
        assert_eq!(color.map(|v| (v * 255.0).round() as u8), [188, 0, 188, 255]);
    }

    #[test]
    fn gradient_interpolation_premultiplies_linear_alpha() {
        let stops = vec![
            Colrv1Stop {
                offset: 0.0,
                rgb: [1.0, 0.0, 0.0],
                alpha: 1.0,
                use_foreground: false,
            },
            Colrv1Stop {
                offset: 1.0,
                rgb: [0.0, 0.0, 1.0],
                alpha: 0.0,
                use_foreground: false,
            },
        ];
        let color = sample_stops(&stops, 0.5, [0.0; 3], GradientExtend::Pad);
        assert_eq!(color.map(|v| (v * 255.0).round() as u8), [255, 0, 0, 128]);
    }

    #[test]
    fn duplicate_stop_offset_uses_last_stop_at_offset() {
        let stops = vec![
            Colrv1Stop {
                offset: 0.0,
                rgb: [1.0, 0.0, 0.0],
                alpha: 1.0,
                use_foreground: false,
            },
            Colrv1Stop {
                offset: 0.5,
                rgb: [0.0, 1.0, 0.0],
                alpha: 1.0,
                use_foreground: false,
            },
            Colrv1Stop {
                offset: 0.5,
                rgb: [0.0, 0.0, 1.0],
                alpha: 1.0,
                use_foreground: false,
            },
            Colrv1Stop {
                offset: 1.0,
                rgb: [1.0, 1.0, 0.0],
                alpha: 1.0,
                use_foreground: false,
            },
        ];
        let color = sample_stops(&stops, 0.5, [0.0; 3], GradientExtend::Pad);
        assert_eq!(color, [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn empty_color_line_is_transparent() {
        let color = sample_stops(&[], 0.5, [1.0, 0.0, 0.0], GradientExtend::Pad);
        assert_eq!(color, [0.0; 4]);
    }

    #[test]
    fn color_line_extend_uses_defined_stop_interval() {
        let stops = vec![
            Colrv1Stop {
                offset: 0.0,
                rgb: [1.0, 0.0, 0.0],
                alpha: 1.0,
                use_foreground: false,
            },
            Colrv1Stop {
                offset: 0.5,
                rgb: [0.0, 0.0, 1.0],
                alpha: 1.0,
                use_foreground: false,
            },
        ];
        let repeat = sample_stops(&stops, 0.75, [0.0; 3], GradientExtend::Repeat);
        assert_eq!(
            repeat.map(|v| (v * 255.0).round() as u8),
            [188, 0, 188, 255]
        );
        let reflect = sample_stops(&stops, 0.6, [0.0; 3], GradientExtend::Reflect);
        assert_eq!(
            reflect.map(|v| (v * 255.0).round() as u8),
            [124, 0, 231, 255]
        );
    }

    #[test]
    fn radial_outside_cone_is_transparent_for_every_extend() {
        let stops = vec![Colrv1Stop {
            offset: 0.0,
            rgb: [1.0, 0.0, 0.0],
            alpha: 1.0,
            use_foreground: false,
        }];
        for extend in [
            GradientExtend::Pad,
            GradientExtend::Repeat,
            GradientExtend::Reflect,
        ] {
            let fill = PaintFill::Radial {
                c0: (0.0, 0.0),
                r0: 0.0,
                c1: (100.0, 0.0),
                r1: 50.0,
                extend,
                stops: stops.clone(),
            };
            assert_eq!(sample_fill(&fill, -1000.0, 0.0, [0.0; 3]), [0.0; 4]);
        }
    }

    /// Dimensions clamp to 2048/axis while the placement box keeps its point size.
    #[test]
    fn raster_dimensions_clamped_to_2048() {
        let face = full_frame_face();
        let cpal = cpal(&[[255, 0, 0, 255]]);
        let mut pb = PaintBuf::new();
        let root = pb.glyph(1, |p| p.solid(0, 1.0));
        let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
        let r = cg
            .raster_glyph(7, &face, 0.0, 0.0, 400.0, [0.0, 0.0, 0.0])
            .unwrap();
        let img = decode_png(&r.png).unwrap();
        assert!(img.width <= 2048 && img.height <= 2048);
        assert_eq!(img.width, 2048);
        assert!((r.width - 400.0).abs() < 1e-6);
        assert!((r.height - 400.0).abs() < 1e-6);
    }

    #[test]
    fn non_finite_bounds_are_rejected() {
        let face = full_frame_face();
        let cpal = cpal(&[[255, 0, 0, 255]]);
        let mut pb = PaintBuf::new();
        let root = pb.transform([32767 << 16, 0, 0, 32767 << 16, 0, 0], |p| {
            p.glyph(1, |p| p.solid(0, 1.0))
        });
        let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
        assert!(cg
            .raster_glyph(7, &face, 0.0, 0.0, f64::MAX, [0.0, 0.0, 0.0])
            .is_none());
    }

    #[test]
    fn unbounded_layer_stack_is_rejected() {
        let face = full_frame_face();
        let cpal = cpal(&[[0, 0, 255, 255], [255, 0, 0, 255]]);
        let mut pb = PaintBuf::new();
        let bounded = pb.glyph(1, |p| p.solid(0, 1.0));
        let unbounded = pb.solid(1, 1.0);
        let root = pb.colr_layers(&[bounded, unbounded]);
        let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
        assert!(
            cg.needs_raster(7),
            "unbounded graphs must not use native output"
        );
        assert!(cg
            .raster_glyph(7, &face, 0.0, 0.0, 10.0, [0.0, 0.0, 0.0])
            .is_none());
    }

    /// PaintColrLayers stacks children source-over via the LayerList.
    #[test]
    fn colr_layers_source_over_stack() {
        let face = full_frame_face();
        let cpal = cpal(&[[0, 0, 255, 255], [255, 0, 0, 255]]);
        let mut pb = PaintBuf::new();
        let c0 = pb.glyph(1, |p| p.solid(0, 1.0)); // blue opaque
        let c1 = pb.glyph(1, |p| p.solid(1, 0.5)); // red half opacity
        let root = pb.colr_layers(&[c0, c1]);
        let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
        let img = render(&cg, &face, 7, 10.0);
        assert_eq!(px(&img, 40, 40), [188, 0, 188, 255]);
    }

    /// A translate transform shifts the placement box in PDF space.
    #[test]
    fn translate_shifts_placement_box() {
        let face = full_frame_face();
        let cpal = cpal(&[[255, 0, 0, 255]]);
        let mut pb = PaintBuf::new();
        let root = pb.translate(500, 0, |p| p.glyph(1, |p| p.solid(0, 1.0)));
        let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
        let r = cg
            .raster_glyph(7, &face, 0.0, 0.0, 10.0, [0.0, 0.0, 0.0])
            .unwrap();
        assert!((r.x - 5.0).abs() < 1e-6, "x={}", r.x);
        assert!((r.width - 10.0).abs() < 1e-6);
        let img = decode_png(&r.png).unwrap();
        assert_eq!(px(&img, 40, 40), [255, 0, 0, 255]);
    }

    #[test]
    fn root_clip_box_defines_the_raster_surface() {
        let face = full_frame_face();
        let cpal = cpal(&[[255, 0, 0, 255]]);
        let mut pb = PaintBuf::new();
        let root = pb.glyph(1, |p| p.solid(0, 1.0));
        let colr = with_clip_list(pb.finalize(&[(7, root)]), &[(7, 7, [100, 200, 400, 600])]);
        let cg = Colrv1::parse(&colr, &cpal).unwrap();
        assert!(
            !cg.needs_raster(7),
            "a root clip remains native in PDF output"
        );
        let r = cg
            .raster_glyph(7, &face, 0.0, 0.0, 10.0, [0.0, 0.0, 0.0])
            .unwrap();
        assert_eq!([r.x, r.y, r.width, r.height], [1.0, 2.0, 3.0, 4.0]);
        let img = decode_png(&r.png).unwrap();
        assert_eq!((img.width, img.height), (24, 32));
        assert_eq!(px(&img, 12, 16), [255, 0, 0, 255]);
    }

    #[test]
    fn clip_box_bounds_sweep_without_paint_glyph() {
        let face = full_frame_face();
        let cpal = cpal(&[[255, 0, 0, 255]]);
        let mut pb = PaintBuf::new();
        let root = pb.sweep((0, 0), 0.0, 1.0, &[(0.0, 0, 1.0), (1.0, 0, 1.0)]);
        let colr = with_clip_list(pb.finalize(&[(7, root)]), &[(7, 7, [0, 0, 1000, 1000])]);
        let cg = Colrv1::parse(&colr, &cpal).unwrap();
        assert!(cg.needs_raster(7));
        let img = render(&cg, &face, 7, 10.0);
        assert_eq!(px(&img, 40, 40), [255, 0, 0, 255]);
    }

    #[test]
    fn clipped_empty_outlines_do_not_emit_a_raster() {
        let face = full_frame_face();
        let cpal = cpal(&[[255, 0, 0, 255]]);
        let mut pb = PaintBuf::new();
        let root = pb.glyph(0, |p| p.solid(0, 1.0));
        let colr = with_clip_list(pb.finalize(&[(7, root)]), &[(7, 7, [0, 0, 1000, 1000])]);
        let cg = Colrv1::parse(&colr, &cpal).unwrap();
        assert!(cg
            .raster_glyph(7, &face, 0.0, 0.0, 10.0, [0.0, 0.0, 0.0])
            .is_none());
    }

    #[test]
    fn clipped_empty_outlines_with_raster_fill_do_not_emit_a_raster() {
        let face = full_frame_face();
        let cpal = cpal(&[[255, 0, 0, 255]]);
        let mut pb = PaintBuf::new();
        let root = pb.glyph(0, |p| {
            p.linear_extend(
                (0, 0),
                (1000, 0),
                (0, 1000),
                &[(0.0, 0, 1.0), (1.0, 0, 1.0)],
                1,
            )
        });
        let colr = with_clip_list(pb.finalize(&[(7, root)]), &[(7, 7, [0, 0, 1000, 1000])]);
        let cg = Colrv1::parse(&colr, &cpal).unwrap();
        assert!(cg.needs_raster(7));
        assert!(cg
            .raster_glyph(7, &face, 0.0, 0.0, 10.0, [0.0, 0.0, 0.0])
            .is_none());
    }

    #[test]
    fn clip_box_unbounded_leaf_survives_other_empty_outlines() {
        let face = full_frame_face();
        let cpal = cpal(&[[255, 0, 0, 255], [0, 0, 255, 255]]);
        let mut pb = PaintBuf::new();
        let empty = pb.glyph(0, |p| p.solid(1, 1.0));
        let unbounded = pb.solid(0, 0.5);
        let root = pb.colr_layers(&[empty, unbounded]);
        let colr = with_clip_list(pb.finalize(&[(7, root)]), &[(7, 7, [0, 0, 1000, 1000])]);
        let cg = Colrv1::parse(&colr, &cpal).unwrap();
        let img = render(&cg, &face, 7, 10.0);
        assert_eq!(px(&img, 40, 40), [255, 0, 0, 128]);
    }

    #[test]
    fn referenced_colr_glyph_clip_does_not_clip_reuse() {
        let face = full_frame_face();
        let cpal = cpal(&[[0, 255, 0, 255]]);
        let mut pb = PaintBuf::new();
        let inner = pb.glyph(1, |p| p.solid(0, 1.0));
        let root = pb.colr_glyph(9);
        let colr = with_clip_list(
            pb.finalize(&[(7, root), (9, inner)]),
            &[(9, 9, [0, 0, 500, 1000])],
        );
        let cg = Colrv1::parse(&colr, &cpal).unwrap();
        assert!(
            !cg.needs_raster(7),
            "a referenced ClipBox is not a paint node"
        );
        let img = render(&cg, &face, 7, 10.0);
        assert_eq!(px(&img, 20, 40), [0, 255, 0, 255]);
        assert_eq!(px(&img, 60, 40), [0, 255, 0, 255]);
    }

    /// PaintColrGlyph paints another base glyph's graph in place.
    #[test]
    fn colr_glyph_references_another_base() {
        let face = full_frame_face();
        let cpal = cpal(&[[0, 255, 0, 255]]);
        let mut pb = PaintBuf::new();
        let inner = pb.glyph(1, |p| p.solid(0, 1.0));
        let root = pb.colr_glyph(9);
        let cg = Colrv1::parse(&pb.finalize(&[(7, root), (9, inner)]), &cpal).unwrap();
        let img = render(&cg, &face, 7, 10.0);
        assert_eq!(px(&img, 40, 40), [0, 255, 0, 255]);
    }

    /// A sweep gradient samples by angle about its centre.
    #[test]
    fn sweep_gradient_samples_angle() {
        let face = full_frame_face();
        let cpal = cpal(&[[255, 0, 0, 255], [0, 0, 255, 255]]);
        let mut pb = PaintBuf::new();
        let root = pb.glyph(1, |p| {
            p.sweep((500, 500), 0.0, 1.0, &[(0.0, 0, 1.0), (1.0, 1, 1.0)])
        });
        let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
        let img = render(&cg, &face, 7, 10.0);
        let above = px(&img, 40, 10); // upper half → mid-sweep mix
        assert!(above[0] > 40 && above[2] > 40, "angular mix: {above:?}");
        assert_eq!(above[3], 255);
    }

    #[test]
    fn sweep_extend_preserves_raw_angle_outside_arc() {
        let face = full_frame_face();
        let cpal = cpal(&[[255, 0, 0, 255], [0, 0, 255, 255]]);
        for (extend, expected) in [
            (0, [0, 0, 255, 255]),
            (1, [188, 0, 188, 255]),
            (2, [188, 0, 188, 255]),
        ] {
            let mut pb = PaintBuf::new();
            let root = pb.glyph(1, |p| {
                p.sweep_extend(
                    (405, 305),
                    0.0,
                    0.5,
                    &[(0.0, 0, 1.0), (1.0, 1, 1.0)],
                    extend,
                )
            });
            let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
            assert!(cg.needs_raster(7), "sweep uses per-pixel raster sampling");
            let img = render(&cg, &face, 7, 12.5);
            assert_eq!(px(&img, 30, 59), expected, "sweep extend {extend}");
        }
    }

    #[test]
    fn sweep_repeat_and_reflect_differ_outside_arc() {
        let theta = 157.5f64.to_radians();
        let t = sweep_t(
            (0.0, 0.0),
            0.0,
            std::f64::consts::FRAC_PI_2,
            theta.cos(),
            theta.sin(),
        );
        assert!((t - 1.75).abs() < 1e-9, "raw sweep parameter: {t}");
        let stops = vec![
            Colrv1Stop {
                offset: 0.0,
                rgb: [1.0, 0.0, 0.0],
                alpha: 1.0,
                use_foreground: false,
            },
            Colrv1Stop {
                offset: 1.0,
                rgb: [0.0, 0.0, 1.0],
                alpha: 1.0,
                use_foreground: false,
            },
        ];
        let repeat = sample_stops(&stops, t, [0.0; 3], GradientExtend::Repeat);
        assert_eq!(
            repeat.map(|v| (v * 255.0).round() as u8),
            [137, 0, 225, 255]
        );
        let reflect = sample_stops(&stops, t, [0.0; 3], GradientExtend::Reflect);
        assert_eq!(
            reflect.map(|v| (v * 255.0).round() as u8),
            [225, 0, 137, 255]
        );
    }

    #[test]
    fn sweep_negative_direction_preserves_raw_angle() {
        let theta = -135.0f64.to_radians();
        let t = sweep_t(
            (0.0, 0.0),
            0.0,
            -std::f64::consts::FRAC_PI_2,
            theta.cos(),
            theta.sin(),
        );
        assert!((t + 2.5).abs() < 1e-9, "clockwise absolute phase: {t}");
    }

    #[test]
    fn sweep_equal_angles_non_pad_draws_nothing() {
        let stops = vec![Colrv1Stop {
            offset: 0.0,
            rgb: [1.0, 0.0, 0.0],
            alpha: 1.0,
            use_foreground: false,
        }];
        for extend in [GradientExtend::Repeat, GradientExtend::Reflect] {
            let fill = PaintFill::Sweep {
                center: (0.0, 0.0),
                start_angle: 0.25,
                end_angle: 0.25,
                extend,
                stops: stops.clone(),
            };
            assert_eq!(sample_fill(&fill, 1.0, 1.0, [0.0; 3]), [0.0; 4]);
        }
    }

    #[test]
    fn sweep_phase_uses_absolute_angle_before_extend() {
        let start = 110.0f64.to_radians();
        let end = 230.0f64.to_radians();
        let t = sweep_t((0.0, 0.0), start, end, 1.0, 0.0);
        assert!((t + 110.0 / 120.0).abs() < 1e-9, "absolute phase: {t}");
        let start = 90.0f64.to_radians();
        let end = 190.0f64.to_radians();
        let t = sweep_t((0.0, 0.0), start, end, 1.0, 0.0);
        assert!((t + 0.9).abs() < 1e-9, "repeat phase: {t}");
    }

    /// A radial gradient samples by radius (centre red → edge blue).
    #[test]
    fn radial_gradient_samples_radius() {
        let face = full_frame_face();
        let cpal = cpal(&[[255, 0, 0, 255], [0, 0, 255, 255]]);
        let mut pb = PaintBuf::new();
        let root = pb.glyph(1, |p| {
            p.radial(
                (500, 500),
                0,
                (500, 500),
                500,
                &[(0.0, 0, 1.0), (1.0, 1, 1.0)],
            )
        });
        let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
        let img = render(&cg, &face, 7, 10.0);
        let centre = px(&img, 40, 40);
        let corner = px(&img, 2, 2);
        assert!(centre[0] > 200 && centre[2] < 60, "centre red: {centre:?}");
        assert!(corner[2] > 200 && corner[0] < 60, "corner blue: {corner:?}");
    }

    /// A non-base glyph yields None.
    #[test]
    fn non_base_glyph_is_none() {
        let face = full_frame_face();
        let cpal = cpal(&[[255, 0, 0, 255]]);
        let mut pb = PaintBuf::new();
        let root = pb.glyph(1, |p| p.solid(0, 1.0));
        let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
        assert!(cg
            .raster_glyph(99, &face, 0.0, 0.0, 10.0, [0.0, 0.0, 0.0])
            .is_none());
    }

    /// XOR of two opaque layers cancels to fully transparent.
    #[test]
    fn xor_of_opaque_layers_cancels() {
        let face = full_frame_face();
        let cpal = cpal(&[[255, 0, 0, 255], [0, 0, 255, 255]]);
        let mut pb = PaintBuf::new();
        let root = pb.composite(
            11,
            |p| p.glyph(1, |p| p.solid(0, 1.0)),
            |p| p.glyph(1, |p| p.solid(1, 1.0)),
        );
        let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
        let img = render(&cg, &face, 7, 10.0);
        assert_eq!(px(&img, 40, 40), [0, 0, 0, 0]);
    }

    /// PLUS saturates premultiplied channels before unpremultiplying:
    /// red α=.75 + red α=.75 → (255,0,0,255), not (204,0,0,255).
    #[test]
    fn plus_clamps_channels_before_unpremultiply() {
        let face = full_frame_face();
        let cpal = cpal(&[[255, 0, 0, 255]]);
        let mut pb = PaintBuf::new();
        let root = pb.composite(
            12,
            |p| p.glyph(1, |p| p.solid(0, 0.75)),
            |p| p.glyph(1, |p| p.solid(0, 0.75)),
        );
        let cg = Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap();
        let img = render(&cg, &face, 7, 10.0);
        assert_eq!(px(&img, 40, 40), [255, 0, 0, 255]);
    }

    // ── budget / hostile-graph tests ─────────────────────────────────────────

    /// A simple opaque full-frame solid glyph (base gid 7).
    fn solid_colr() -> Colrv1 {
        let cpal = cpal(&[[255, 0, 0, 255]]);
        let mut pb = PaintBuf::new();
        let root = pb.glyph(1, |p| p.solid(0, 1.0));
        Colrv1::parse(&pb.finalize(&[(7, root)]), &cpal).unwrap()
    }

    /// An exponential DAG: base gid `i` paints `colr_layers([colr_glyph(i+1),
    /// colr_glyph(i+1)])`, so the leaf is reached along `2^levels` paths while
    /// only `levels` distinct nodes exist. Depth stays well under 64 — only a
    /// global visit budget can stop it.
    fn exponential_dag(levels: u16) -> Colrv1 {
        let cpal = cpal(&[[255, 0, 0, 255]]);
        let mut pb = PaintBuf::new();
        let mut bases = Vec::new();
        let leaf = pb.glyph(1, |p| p.solid(0, 1.0));
        bases.push((levels, leaf));
        for i in (0..levels).rev() {
            let cg = pb.colr_glyph(i + 1);
            let root = pb.colr_layers(&[cg, cg]); // same child twice → shared node
            bases.push((i, root));
        }
        Colrv1::parse(&pb.finalize(&bases), &cpal).unwrap()
    }

    /// A tiny global visit budget stops the exponential DAG with a controlled
    /// `None` (no hang, no unbounded recursion) even though depth < 64.
    #[test]
    fn small_visit_budget_stops_exponential_dag() {
        let face = full_frame_face();
        let cg = exponential_dag(16);
        let r = cg.raster_glyph_budgeted(0, &face, 0.0, 0.0, 10.0, [0.0; 3], 8, usize::MAX, 1);
        assert!(r.is_none(), "visit budget must abort the DAG");
    }

    /// The public entry point (default budgets) also refuses the exponential DAG.
    #[test]
    fn default_budget_refuses_exponential_dag() {
        let face = full_frame_face();
        let cg = exponential_dag(16);
        // size 1 → tiny 8×8 frames, so the visit budget (not bytes) is the limit.
        assert!(cg.raster_glyph(0, &face, 0.0, 0.0, 1.0, [0.0; 3]).is_none());
    }

    /// A tiny pixel budget fails controlled (None) rather than panicking/allocating.
    #[test]
    fn tiny_pixel_budget_fails_controlled() {
        let face = full_frame_face();
        let cg = solid_colr();
        let r = cg.raster_glyph_budgeted(7, &face, 0.0, 0.0, 10.0, [0.0; 3], 4096, 1024, 1);
        assert!(r.is_none(), "output cannot fit a 1 KiB budget");
    }

    /// A moderate pixel budget retries at half resolution and still yields a
    /// correct (smaller) raster; the placement box keeps its point size.
    #[test]
    fn pixel_budget_retries_at_lower_resolution() {
        let face = full_frame_face();
        let cg = solid_colr();
        // 60 KiB: full-res 80×80 does not fit, half-res 40×40 does.
        let r = cg
            .raster_glyph_budgeted(7, &face, 0.0, 0.0, 10.0, [0.0; 3], 4096, 60_000, 4)
            .expect("retry succeeds at lower resolution");
        let img = decode_png(&r.png).unwrap();
        assert!(img.width < 80 && img.width >= 1, "reduced: {}", img.width);
        assert!((r.width - 10.0).abs() < 1e-6, "placement unchanged");
        let c = px(&img, img.width as usize / 2, img.height as usize / 2);
        assert_eq!(c, [255, 0, 0, 255], "still correct at lower res");
    }

    /// A huge glyph with a tiny budget returns None at every bounded retry —
    /// no OOM/panic, and no raster ever exceeds the configured 2048/axis.
    #[test]
    fn huge_glyph_tiny_budget_no_overflow() {
        let face = full_frame_face();
        let cg = solid_colr();
        let r = cg.raster_glyph_budgeted(7, &face, 0.0, 0.0, 400.0, [0.0; 3], 4096, 1000, 4);
        assert!(r.is_none(), "cannot fit even the output at any retry");
    }

    /// A reasonable glyph keeps the full 8 px/pt quality under default budgets.
    #[test]
    fn reasonable_glyph_keeps_full_resolution() {
        let face = full_frame_face();
        let cg = solid_colr();
        let img = render(&cg, &face, 7, 10.0);
        assert_eq!((img.width, img.height), (80, 80), "10 pt × 8 px/pt");
    }
}
