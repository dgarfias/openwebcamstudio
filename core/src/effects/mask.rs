//! The shared person mask: segmented on a cadence, temporally smoothed, then
//! refined per frame into per-pixel weights.

use tracing::warn;

use crate::inference::engine::Engine;
use crate::inference::models::Mask;

use super::resample::{LUMA_X256_MAX, luma_x256};

/// Segment every Nth frame and reuse the mask in between (docs/architecture.md#the-person-mask).
const SEG_INTERVAL: u64 = 1;
/// Temporal EMA weight of each fresh segmentation; lower is steadier but laggier.
const SEG_EMA_ALPHA: f32 = 0.92;
/// Guided-filter coefficients are computed at 1/s² of the pixels.
const GF_SUBSAMPLE: usize = 4;
/// Guided-filter regularization; lower snaps harder to luma edges and is noisier.
const GF_EPS: f32 = 5e-3;
/// Half-width of the smoothstep alpha band around 0.5; smaller is a harder edge.
const GF_EDGE_WIDTH: f32 = 0.15;
const GF_RADIUS_DIVISOR: usize = 96;

#[derive(Default)]
pub(crate) struct PersonMask {
    pub(crate) mask: Option<Mask>,
    /// Temporal EMA of the raw model output, against boundary flicker.
    ema: Option<Vec<f32>>,
    /// Bumped on every fresh segmentation.
    pub(crate) generation: u64,
    /// Per-pixel weights (0–255) at canvas resolution, so the effects read one
    /// byte per pixel instead of sampling the low-res mask.
    lut: Vec<u8>,
    lut_w: usize,
    lut_h: usize,
    gf: GuidedFilter,
}

impl PersonMask {
    /// Drop the mask and everything sized to the old frame.
    pub(crate) fn reset(&mut self) {
        self.mask = None;
        self.ema = None;
        self.lut.clear();
        self.lut_w = 0;
        self.lut_h = 0;
        self.gf.low_w = 0;
        self.gf.low_h = 0;
    }

    /// The refined per-pixel weights, if they match a `w`×`h` canvas.
    pub(crate) fn lut(&self, w: usize, h: usize) -> Option<&[u8]> {
        (self.lut_w == w && self.lut_h == h).then_some(&self.lut[..])
    }

    /// Segment on the cadence.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ensure(
        &mut self,
        engine: &mut Engine,
        frame: u64,
        buf: &[u8],
        w: usize,
        h: usize,
        stride: usize,
    ) {
        let stale = self.mask.is_none() || frame.is_multiple_of(SEG_INTERVAL);
        if !stale {
            return;
        }
        let wait_first = self.mask.is_none();
        let Some(model) = engine.selfie() else {
            return;
        };
        match model.segment_async(buf, w, h, stride, wait_first) {
            Ok(Some(mut mask)) => {
                if mask.fgr.is_none() {
                    self.smooth(&mut mask);
                }
                self.mask = Some(mask);
                self.generation = self.generation.wrapping_add(1);
            }
            Ok(None) => {}
            Err(err) => warn!(%err, "segmentation failed this frame"),
        }
    }

    /// Blend a fresh `mask` into the temporal EMA and replace it with the result.
    fn smooth(&mut self, mask: &mut Mask) {
        let a = SEG_EMA_ALPHA;
        match &mut self.ema {
            Some(e) if e.len() == mask.values.len() => {
                for (e, &n) in e.iter_mut().zip(&mask.values) {
                    *e = a * n + (1.0 - a) * *e;
                }
                mask.values.copy_from_slice(e);
            }
            _ => self.ema = Some(mask.values.clone()),
        }
    }

    /// Native NV12 segmentation on the cadence (no RGBA conversion needed).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ensure_nv12(
        &mut self,
        engine: &mut Engine,
        frame: u64,
        y_plane: &[u8],
        y_stride: usize,
        uv_plane: &[u8],
        uv_stride: usize,
        w: usize,
        h: usize,
    ) {
        let stale = self.mask.is_none() || frame.is_multiple_of(SEG_INTERVAL);
        if !stale {
            return;
        }
        let wait_first = self.mask.is_none();
        let Some(model) = engine.selfie() else {
            return;
        };
        match model.segment_async_nv12(y_plane, y_stride, uv_plane, uv_stride, w, h, wait_first) {
            Ok(Some(mut mask)) => {
                if mask.fgr.is_none() {
                    self.smooth(&mut mask);
                }
                self.mask = Some(mask);
                self.generation = self.generation.wrapping_add(1);
            }
            Ok(None) => {}
            Err(err) => warn!(%err, "NV12 segmentation failed this frame"),
        }
    }

    /// Rasterize the mask using the NV12 luma (`Y`) plane directly — zero RGB->luma math.
    pub(crate) fn refine_y(&mut self, y_plane: &[u8], y_stride: usize, w: usize, h: usize) {
        let Some(mask) = self.mask.as_ref() else {
            return;
        };
        let sub = if w >= 1280 { 8 } else { GF_SUBSAMPLE };
        let lw = w.div_ceil(sub);
        let lh = h.div_ceil(sub);
        let gf = &mut self.gf;
        if gf.coef_gen != self.generation || gf.low_w != lw || gf.low_h != lh || gf.sub != sub {
            gf.sub = sub;
            gf.downsample_y(mask, y_plane, y_stride, w, h, lw, lh);
            gf.fit(lw, lh);
            gf.coef_gen = self.generation;
        }
        gf.rasterize_y(y_plane, y_stride, w, h, &mut self.lut);
        self.lut_w = w;
        self.lut_h = h;
    }

    /// Rasterize the mask into per-pixel weights through the guided filter,
    /// refitting it only on a fresh mask or a new size.
    pub(crate) fn refine(&mut self, img: &[u8], w: usize, h: usize) {
        let Some(mask) = self.mask.as_ref() else {
            return;
        };
        let sub = if w >= 1280 { 8 } else { GF_SUBSAMPLE };
        let lw = w.div_ceil(sub);
        let lh = h.div_ceil(sub);
        let gf = &mut self.gf;
        if gf.coef_gen != self.generation || gf.low_w != lw || gf.low_h != lh || gf.sub != sub {
            gf.sub = sub;
            gf.downsample(mask, img, w, h, lw, lh);
            gf.fit(lw, lh);
            gf.coef_gen = self.generation;
        }
        gf.rasterize(img, w, h, &mut self.lut);
        self.lut_w = w;
        self.lut_h = h;
    }
}

/// A fast guided filter: linear coefficients `a`, `b` fitted at
/// 1/`GF_SUBSAMPLE`² of the pixels, applied as `q = a·I + b` to the live
/// frame's full-resolution luma every frame, so the edge snaps to the person
/// and tracks motion while the coarse mask is held.
#[derive(Default)]
struct GuidedFilter {
    a_low: Vec<f32>,
    b_low: Vec<f32>,
    /// The mask and the luma at low resolution.
    p_low: Vec<f32>,
    i_low: Vec<f32>,
    /// Reusable scratch buffers for `fit` to avoid multi-MB allocations per mask.
    mean_i: Vec<f32>,
    mean_p: Vec<f32>,
    corr_i: Vec<f32>,
    corr_ip: Vec<f32>,
    prod: Vec<f32>,
    a_tmp: Vec<f32>,
    b_tmp: Vec<f32>,
    /// Per low-res 2×2 corner quad classification: 0 = guaranteed background,
    /// 255 = guaranteed foreground, 1 = boundary edge requiring per-pixel eval.
    quad_state: Vec<u8>,
    /// Cached horizontal runs `(x_start, x_end, x0, x1)` and `tx` weights for `cached_w`.
    x_runs: Vec<(usize, usize, usize, usize)>,
    x_tx: Vec<f32>,
    cached_w: usize,
    cached_lw: usize,
    cached_sub: usize,
    boxes: BoxMean,
    sub: usize,
    low_w: usize,
    low_h: usize,
    /// `PersonMask::generation` the coefficients were fitted for.
    coef_gen: u64,
}

impl GuidedFilter {
    /// Sample the mask and limited-range BT.709 Y plane directly into `lw`×`lh`.
    #[allow(clippy::too_many_arguments)]
    fn downsample_y(
        &mut self,
        mask: &Mask,
        y_plane: &[u8],
        y_stride: usize,
        w: usize,
        h: usize,
        lw: usize,
        lh: usize,
    ) {
        let s = self.sub.max(1);
        let n = lw * lh;
        self.p_low.resize(n, 0.0);
        self.i_low.resize(n, 0.0);
        let (mw, mh) = mask.dims();
        let max_mx = (mw.saturating_sub(1)) as f32;
        let max_my = (mh.saturating_sub(1)) as f32;
        let mut mx_map: Vec<(usize, usize, f32)> = Vec::with_capacity(lw);
        for lx in 0..lw {
            let u = (lx as f32 + 0.5) / lw as f32;
            let fx = (u * mw as f32 - 0.5).clamp(0.0, max_mx);
            let x0 = fx as usize;
            let x1 = (x0 + 1).min(mw.saturating_sub(1));
            mx_map.push((x0, x1, fx - x0 as f32));
        }
        let inv_y = 1.0 / 219.0;
        let half = s / 2;
        for ly in 0..lh {
            let v = (ly as f32 + 0.5) / lh as f32;
            let fy = (v * mh as f32 - 0.5).clamp(0.0, max_my);
            let my0 = fy as usize;
            let my1 = (my0 + 1).min(mh.saturating_sub(1));
            let mty = fy - my0 as f32;
            let mrow0 = &mask.values[my0 * mw..my0 * mw + mw];
            let mrow1 = &mask.values[my1 * mw..my1 * mw + mw];

            let yc = (ly * s + half).min(h - 1);
            let y_row = &y_plane[yc * y_stride..];
            let p_row = &mut self.p_low[ly * lw..ly * lw + lw];
            let i_row = &mut self.i_low[ly * lw..ly * lw + lw];

            for lx in 0..lw {
                let (mx0, mx1, mtx) = mx_map[lx];
                let top = mrow0[mx0] + (mrow0[mx1] - mrow0[mx0]) * mtx;
                let bot = mrow1[mx0] + (mrow1[mx1] - mrow1[mx0]) * mtx;
                p_row[lx] = (top + (bot - top) * mty).clamp(0.0, 1.0);

                let xc = (lx * s + half).min(w - 1);
                i_row[lx] = ((y_row[xc] as f32 - 16.0) * inv_y).clamp(0.0, 1.0);
            }
        }
    }

    /// Apply the coefficients directly to the NV12 `Y` plane (skipping uniform 0/255 quads).
    fn rasterize_y(
        &mut self,
        y_plane: &[u8],
        y_stride: usize,
        w: usize,
        h: usize,
        lut: &mut Vec<u8>,
    ) {
        let s = self.sub.max(1);
        let (lw, lh) = (self.low_w, self.low_h);
        lut.resize(w * h, 0);
        if w == 0 || h == 0 || lw == 0 || lh == 0 {
            return;
        }
        let inv_s = 1.0 / s as f32;
        let inv_y = 1.0 / 219.0;
        let edge_lo = 0.5 - GF_EDGE_WIDTH;
        let inv_edge = 1.0 / (2.0 * GF_EDGE_WIDTH);
        let max_lx = (lw - 1) as f32;
        let max_ly = (lh - 1) as f32;

        if self.cached_w != w || self.cached_lw != lw || self.cached_sub != s {
            self.x_tx.clear();
            self.x_tx.reserve(w);
            self.x_runs.clear();
            let mut run_start = 0usize;
            let mut cur_x0 = usize::MAX;
            let mut cur_x1 = 0usize;
            for x in 0..w {
                let fx = ((x as f32 + 0.5) * inv_s - 0.5).clamp(0.0, max_lx);
                let x0 = fx as usize;
                let x1 = (x0 + 1).min(lw - 1);
                self.x_tx.push(fx - x0 as f32);
                if x0 != cur_x0 {
                    if cur_x0 != usize::MAX {
                        self.x_runs.push((run_start, x, cur_x0, cur_x1));
                    }
                    run_start = x;
                    cur_x0 = x0;
                    cur_x1 = x1;
                }
            }
            if cur_x0 != usize::MAX {
                self.x_runs.push((run_start, w, cur_x0, cur_x1));
            }
            self.cached_w = w;
            self.cached_lw = lw;
            self.cached_sub = s;
        }

        let a_low = &self.a_low[..];
        let b_low = &self.b_low[..];
        let quad_state = &self.quad_state[..];
        let x_runs = &self.x_runs[..];
        let x_tx = &self.x_tx[..];

        for y in 0..h {
            let fy = ((y as f32 + 0.5) * inv_s - 0.5).clamp(0.0, max_ly);
            let y0 = fy as usize;
            let y1 = (y0 + 1).min(lh - 1);
            let ty = fy - y0 as f32;
            let row0 = y0 * lw;
            let row1 = y1 * lw;
            let a_row0 = &a_low[row0..row0 + lw];
            let a_row1 = &a_low[row1..row1 + lw];
            let b_row0 = &b_low[row0..row0 + lw];
            let b_row1 = &b_low[row1..row1 + lw];
            let qs_row = &quad_state[row0..row0 + lw];
            let y_row = &y_plane[y * y_stride..y * y_stride + w];
            let lut_row = &mut lut[y * w..(y + 1) * w];

            for &(xs, xe, x0, x1) in x_runs {
                match qs_row[x0] {
                    0 => lut_row[xs..xe].fill(0),
                    255 => lut_row[xs..xe].fill(255),
                    _ => {
                        let a_l = a_row0[x0] + (a_row1[x0] - a_row0[x0]) * ty;
                        let a_r = a_row0[x1] + (a_row1[x1] - a_row0[x1]) * ty;
                        let b_l = b_row0[x0] + (b_row1[x0] - b_row0[x0]) * ty;
                        let b_r = b_row0[x1] + (b_row1[x1] - b_row0[x1]) * ty;
                        let da = a_r - a_l;
                        let db = b_r - b_l;
                        for x in xs..xe {
                            let tx = x_tx[x];
                            let a = a_l + da * tx;
                            let b = b_l + db * tx;
                            let lum = ((y_row[x] as f32 - 16.0) * inv_y).clamp(0.0, 1.0);
                            let q = a * lum + b;
                            let t = ((q - edge_lo) * inv_edge).clamp(0.0, 1.0);
                            let alpha = t * t * (3.0 - 2.0 * t);
                            lut_row[x] = (alpha * 255.0) as u8;
                        }
                    }
                }
            }
        }
    }

    /// Sample the mask and subsampled-average the luma into the `lw`×`lh` planes.
    fn downsample(&mut self, mask: &Mask, img: &[u8], w: usize, h: usize, lw: usize, lh: usize) {
        let s = self.sub.max(1);
        let n = lw * lh;
        self.p_low.resize(n, 0.0);
        self.i_low.resize(n, 0.0);
        let (mw, mh) = mask.dims();
        let max_mx = (mw.saturating_sub(1)) as f32;
        let max_my = (mh.saturating_sub(1)) as f32;
        let mut mx_map: Vec<(usize, usize, f32)> = Vec::with_capacity(lw);
        for lx in 0..lw {
            let u = (lx as f32 + 0.5) / lw as f32;
            let fx = (u * mw as f32 - 0.5).clamp(0.0, max_mx);
            let x0 = fx as usize;
            let x1 = (x0 + 1).min(mw.saturating_sub(1));
            mx_map.push((x0, x1, fx - x0 as f32));
        }
        let inv_luma = 1.0 / LUMA_X256_MAX;
        let half = s / 2;
        for ly in 0..lh {
            let v = (ly as f32 + 0.5) / lh as f32;
            let fy = (v * mh as f32 - 0.5).clamp(0.0, max_my);
            let my0 = fy as usize;
            let my1 = (my0 + 1).min(mh.saturating_sub(1));
            let mty = fy - my0 as f32;
            let mrow0 = &mask.values[my0 * mw..my0 * mw + mw];
            let mrow1 = &mask.values[my1 * mw..my1 * mw + mw];

            let yc = (ly * s + half).min(h - 1);
            let row_base = yc * w;
            let p_row = &mut self.p_low[ly * lw..ly * lw + lw];
            let i_row = &mut self.i_low[ly * lw..ly * lw + lw];

            for lx in 0..lw {
                let (mx0, mx1, mtx) = mx_map[lx];
                let top = mrow0[mx0] + (mrow0[mx1] - mrow0[mx0]) * mtx;
                let bot = mrow1[mx0] + (mrow1[mx1] - mrow1[mx0]) * mtx;
                p_row[lx] = (top + (bot - top) * mty).clamp(0.0, 1.0);

                let xc = (lx * s + half).min(w - 1);
                i_row[lx] = luma_x256(&img[(row_base + xc) * 4..]) as f32 * inv_luma;
            }
        }
    }

    /// Fit `a`, `b` per low-res pixel from the box statistics of mask and luma,
    /// and preclassify uniform background/foreground quads for fast rasterization.
    fn fit(&mut self, lw: usize, lh: usize) {
        let n = lw * lh;
        let r = (lw.min(lh) / GF_RADIUS_DIVISOR).max(1);
        self.mean_i.resize(n, 0.0);
        self.mean_p.resize(n, 0.0);
        self.corr_i.resize(n, 0.0);
        self.corr_ip.resize(n, 0.0);
        self.prod.resize(n, 0.0);
        self.a_tmp.resize(n, 0.0);
        self.b_tmp.resize(n, 0.0);

        self.boxes.mean(&self.i_low, &mut self.mean_i, lw, lh, r);
        self.boxes.mean(&self.p_low, &mut self.mean_p, lw, lh, r);
        for (p, &a) in self.prod.iter_mut().zip(&self.i_low).take(n) {
            *p = a * a;
        }
        self.boxes.mean(&self.prod, &mut self.corr_i, lw, lh, r);
        for (p, (&a, &b)) in self
            .prod
            .iter_mut()
            .zip(self.i_low.iter().zip(&self.p_low))
            .take(n)
        {
            *p = a * b;
        }
        self.boxes.mean(&self.prod, &mut self.corr_ip, lw, lh, r);

        for i in 0..n {
            let var_i = self.corr_i[i] - self.mean_i[i] * self.mean_i[i];
            let cov = self.corr_ip[i] - self.mean_i[i] * self.mean_p[i];
            let a = cov / (var_i + GF_EPS);
            self.a_tmp[i] = a;
            self.b_tmp[i] = self.mean_p[i] - a * self.mean_i[i];
        }
        self.boxes.mean(&self.a_tmp, &mut self.a_low, lw, lh, r);
        self.boxes.mean(&self.b_tmp, &mut self.b_low, lw, lh, r);
        self.low_w = lw;
        self.low_h = lh;

        // Classify each 2×2 corner quad: since bilinear interpolation is convex and
        // luma ∈ [0, 1], a quad whose corner bounds lie entirely below `edge_lo` or
        // above `edge_hi` produces constant 0 or 255 for every full-res pixel in it.
        let edge_lo = 0.5 - GF_EDGE_WIDTH;
        let edge_hi = 0.5 + GF_EDGE_WIDTH;
        self.quad_state.resize(n, 1);
        for ly in 0..lh {
            let ly1 = (ly + 1).min(lh - 1);
            let r0 = ly * lw;
            let r1 = ly1 * lw;
            for lx in 0..lw {
                let lx1 = (lx + 1).min(lw - 1);
                let mut q_min = f32::INFINITY;
                let mut q_max = f32::NEG_INFINITY;
                for idx in [r0 + lx, r0 + lx1, r1 + lx, r1 + lx1] {
                    let a = self.a_low[idx];
                    let b = self.b_low[idx];
                    let lo = b.min(a + b);
                    let hi = b.max(a + b);
                    q_min = q_min.min(lo);
                    q_max = q_max.max(hi);
                }
                self.quad_state[r0 + lx] = if q_max <= edge_lo {
                    0
                } else if q_min >= edge_hi {
                    255
                } else {
                    1
                };
            }
        }
    }

    /// Apply the coefficients to `img`'s luma, smoothstepped into `lut`.
    /// Skips uniform 0/255 quads (~85-90% of pixels) without reading `img`.
    fn rasterize(&mut self, img: &[u8], w: usize, h: usize, lut: &mut Vec<u8>) {
        let s = self.sub.max(1);
        let (lw, lh) = (self.low_w, self.low_h);
        lut.resize(w * h, 0);
        if w == 0 || h == 0 || lw == 0 || lh == 0 {
            return;
        }
        let inv_s = 1.0 / s as f32;
        let inv_luma = 1.0 / LUMA_X256_MAX;
        let edge_lo = 0.5 - GF_EDGE_WIDTH;
        let inv_edge = 1.0 / (2.0 * GF_EDGE_WIDTH);
        let max_lx = (lw - 1) as f32;
        let max_ly = (lh - 1) as f32;

        if self.cached_w != w || self.cached_lw != lw || self.cached_sub != s {
            self.x_tx.clear();
            self.x_tx.reserve(w);
            self.x_runs.clear();
            let mut run_start = 0usize;
            let mut cur_x0 = usize::MAX;
            let mut cur_x1 = 0usize;
            for x in 0..w {
                let fx = ((x as f32 + 0.5) * inv_s - 0.5).clamp(0.0, max_lx);
                let x0 = fx as usize;
                let x1 = (x0 + 1).min(lw - 1);
                self.x_tx.push(fx - x0 as f32);
                if x0 != cur_x0 {
                    if cur_x0 != usize::MAX {
                        self.x_runs.push((run_start, x, cur_x0, cur_x1));
                    }
                    run_start = x;
                    cur_x0 = x0;
                    cur_x1 = x1;
                }
            }
            if cur_x0 != usize::MAX {
                self.x_runs.push((run_start, w, cur_x0, cur_x1));
            }
            self.cached_w = w;
            self.cached_lw = lw;
            self.cached_sub = s;
        }

        let a_low = &self.a_low[..];
        let b_low = &self.b_low[..];
        let quad_state = &self.quad_state[..];
        let x_runs = &self.x_runs[..];
        let x_tx = &self.x_tx[..];

        for y in 0..h {
            let fy = ((y as f32 + 0.5) * inv_s - 0.5).clamp(0.0, max_ly);
            let y0 = fy as usize;
            let y1 = (y0 + 1).min(lh - 1);
            let ty = fy - y0 as f32;
            let row0 = y0 * lw;
            let row1 = y1 * lw;
            let a_row0 = &a_low[row0..row0 + lw];
            let a_row1 = &a_low[row1..row1 + lw];
            let b_row0 = &b_low[row0..row0 + lw];
            let b_row1 = &b_low[row1..row1 + lw];
            let qs_row = &quad_state[row0..row0 + lw];
            let img_row = &img[y * w * 4..(y + 1) * w * 4];
            let lut_row = &mut lut[y * w..(y + 1) * w];

            for &(xs, xe, x0, x1) in x_runs {
                match qs_row[x0] {
                    0 => lut_row[xs..xe].fill(0),
                    255 => lut_row[xs..xe].fill(255),
                    _ => {
                        let a_l = a_row0[x0] + (a_row1[x0] - a_row0[x0]) * ty;
                        let a_r = a_row0[x1] + (a_row1[x1] - a_row0[x1]) * ty;
                        let b_l = b_row0[x0] + (b_row1[x0] - b_row0[x0]) * ty;
                        let b_r = b_row0[x1] + (b_row1[x1] - b_row0[x1]) * ty;
                        let da = a_r - a_l;
                        let db = b_r - b_l;
                        for x in xs..xe {
                            let tx = x_tx[x];
                            let a = a_l + da * tx;
                            let b = b_l + db * tx;
                            let lum = luma_x256(&img_row[x * 4..]) as f32 * inv_luma;
                            let q = a * lum + b;
                            let t = ((q - edge_lo) * inv_edge).clamp(0.0, 1.0);
                            let alpha = t * t * (3.0 - 2.0 * t);
                            lut_row[x] = (alpha * 255.0) as u8;
                        }
                    }
                }
            }
        }
    }
}

/// Scratch for a separable box mean over an f32 plane.
#[derive(Default)]
struct BoxMean {
    /// The horizontal pass.
    tmp: Vec<f32>,
    /// Row or column prefix sums; `prefix[0]` is never written and stays 0,
    /// which the window subtraction at `lo == 0` relies on.
    prefix: Vec<f32>,
}

impl BoxMean {
    /// Mean of `src` over a `(2r+1)²` window (clipped at the edges) into
    /// `dst`, using row-major sequential passes for cache locality & SIMD.
    fn mean(&mut self, src: &[f32], dst: &mut Vec<f32>, w: usize, h: usize, r: usize) {
        let (tmp, prefix) = (&mut self.tmp, &mut self.prefix);
        let n = w * h;
        dst.resize(n, 0.0);
        tmp.resize(n, 0.0);
        prefix.resize(w + 1, 0.0);
        prefix[0] = 0.0;
        for y in 0..h {
            let base = y * w;
            let srow = &src[base..base + w];
            let trow = &mut tmp[base..base + w];
            let mut acc = 0.0f32;
            for x in 0..w {
                acc += srow[x];
                prefix[x + 1] = acc;
            }
            for x in 0..w {
                let lo = x.saturating_sub(r);
                let hi = (x + r + 1).min(w);
                trow[x] = (prefix[hi] - prefix[lo]) / (hi - lo) as f32;
            }
        }
        // Row-major sliding-window vertical pass (no column-strided cache misses).
        let col_sum = prefix;
        col_sum.clear();
        col_sum.resize(w, 0.0);
        let init_hi = (r + 1).min(h);
        for yy in 0..init_hi {
            let row = &tmp[yy * w..(yy + 1) * w];
            for x in 0..w {
                col_sum[x] += row[x];
            }
        }
        for y in 0..h {
            let lo = y.saturating_sub(r);
            let hi = (y + r + 1).min(h);
            if y > 0 {
                if y + r < h {
                    let add_row = &tmp[(y + r) * w..(y + r + 1) * w];
                    for x in 0..w {
                        col_sum[x] += add_row[x];
                    }
                }
                if y > r {
                    let sub_row = &tmp[(y - r - 1) * w..(y - r) * w];
                    for x in 0..w {
                        col_sum[x] -= sub_row[x];
                    }
                }
            }
            let inv_cnt = 1.0 / (hi - lo) as f32;
            let dst_row = &mut dst[y * w..(y + 1) * w];
            for x in 0..w {
                dst_row[x] = col_sum[x] * inv_cnt;
            }
        }
    }
}
