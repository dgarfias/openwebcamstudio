//! One wrapper per model: each owns an `ort::Session` and turns an RGBA frame
//! into a decoded result. [`super::load_session`] picks the provider.

use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use anyhow::{Context, Result};
use ort::session::Session;

use super::{load_session, registry};

struct RvmState {
    r1: Vec<f32>,
    r2: Vec<f32>,
    r3: Vec<f32>,
    r4: Vec<f32>,
    r1_shape: [i64; 4],
    r2_shape: [i64; 4],
    r3_shape: [i64; 4],
    r4_shape: [i64; 4],
}

fn input_shape4(session: &Session, name: &str, fallback: [i64; 4]) -> [i64; 4] {
    for inp in session.inputs() {
        if inp.name() == name
            && let ort::value::ValueType::Tensor { shape, .. } = inp.dtype()
            && shape.len() == 4
            && shape.iter().all(|&d| d > 0)
        {
            return [shape[0], shape[1], shape[2], shape[3]];
        }
    }
    fallback
}

fn shape4_len(s: [i64; 4]) -> usize {
    (s[0] * s[1] * s[2] * s[3]) as usize
}

struct SegCore {
    session: Session,
    width: usize,
    height: usize,
    rvm: Option<RvmState>,
}

impl SegCore {
    fn run_tensor(&mut self, input: &[f32]) -> Result<Mask> {
        let (mw, mh) = (self.width, self.height);
        let plane = mw * mh;
        let tensor = ort::value::TensorRef::from_array_view(([1i64, 3, mh as i64, mw as i64], input))?;

        if let Some(state) = self.rvm.as_mut() {
            let r1t = ort::value::TensorRef::from_array_view((state.r1_shape, state.r1.as_slice()))?;
            let r2t = ort::value::TensorRef::from_array_view((state.r2_shape, state.r2.as_slice()))?;
            let r3t = ort::value::TensorRef::from_array_view((state.r3_shape, state.r3.as_slice()))?;
            let r4t = ort::value::TensorRef::from_array_view((state.r4_shape, state.r4.as_slice()))?;
            let outputs = self.session.run(ort::inputs![
                "src" => tensor,
                "r1i" => r1t,
                "r2i" => r2t,
                "r3i" => r3t,
                "r4i" => r4t
            ])?;
            let (_s, pha) = outputs["pha"].try_extract_tensor::<f32>()?;
            let (_s1, r1o) = outputs["r1o"].try_extract_tensor::<f32>()?;
            let (_s2, r2o) = outputs["r2o"].try_extract_tensor::<f32>()?;
            let (_s3, r3o) = outputs["r3o"].try_extract_tensor::<f32>()?;
            let (_s4, r4o) = outputs["r4o"].try_extract_tensor::<f32>()?;
            state.r1.copy_from_slice(r1o);
            state.r2.copy_from_slice(r2o);
            state.r3.copy_from_slice(r3o);
            state.r4.copy_from_slice(r4o);
            let fgr = outputs
                .get("fgr")
                .and_then(|v| v.try_extract_tensor::<f32>().ok())
                .and_then(|(_sf, data)| {
                    if data.len() == 3 * plane {
                        let mut rgb = vec![0u8; 3 * plane];
                        for i in 0..plane {
                            rgb[i * 3] = (data[i].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                            rgb[i * 3 + 1] = (data[plane + i].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                            rgb[i * 3 + 2] = (data[2 * plane + i].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        }
                        Some(rgb)
                    } else {
                        None
                    }
                });
            let values: Vec<f32> = pha.iter().map(|&v| v.clamp(0.0, 1.0)).collect();
            return Ok(Mask {
                size: mw,
                values,
                fgr,
            });
        }

        let outputs = self.session.run(ort::inputs![SelfieSeg::INPUT => tensor])?;
        let (_shape, data) = outputs[SelfieSeg::OUTPUT].try_extract_tensor::<f32>()?;
        let mut values = vec![0f32; plane];
        for (dst, &v) in values.iter_mut().zip(data.iter()) {
            *dst = if !(0.0..=1.0).contains(&v) {
                1.0 / (1.0 + (-v).exp())
            } else {
                v
            };
        }
        Ok(Mask {
            size: mw,
            values,
            fgr: None,
        })
    }
}

struct AsyncSlot {
    pending: Option<Vec<f32>>,
    recycle: Option<Vec<f32>>,
    fresh: Option<Mask>,
    last_err: Option<String>,
    shutdown: bool,
}

struct AsyncWorker {
    shared: Arc<(Mutex<AsyncSlot>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl AsyncWorker {
    fn spawn(mut core: SegCore) -> Self {
        let shared = Arc::new((
            Mutex::new(AsyncSlot {
                pending: None,
                recycle: None,
                fresh: None,
                last_err: None,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let bg = Arc::clone(&shared);
        let handle = std::thread::Builder::new()
            .name("oe-npu-seg".into())
            .spawn(move || {
                let (lock, cvar) = &*bg;
                loop {
                    let input = {
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while guard.pending.is_none() && !guard.shutdown {
                            guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                        if guard.shutdown {
                            break;
                        }
                        guard.pending.take()
                    };
                    if let Some(input) = input {
                        let res = core.run_tensor(&input);
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        guard.recycle = Some(input);
                        match res {
                            Ok(mask) => {
                                guard.fresh = Some(mask);
                                guard.last_err = None;
                            }
                            Err(err) => {
                                guard.last_err = Some(err.to_string());
                            }
                        }
                        cvar.notify_all();
                    }
                }
            })
            .expect("spawn NPU segmentation thread");
        Self {
            shared,
            handle: Some(handle),
        }
    }
}

impl Drop for AsyncWorker {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.shared;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Segmentation/matting model: supports both standard single-frame models
/// (`pixel_values -> alphas`) and recurrent Robust Video Matting (`src + r1i..r4i -> pha + fgr + r1o..r4o`).
/// Live video runs inference asynchronously on a dedicated worker thread so the camera never stalls.
pub struct SelfieSeg {
    width: usize,
    height: usize,
    input_buf: Vec<f32>,
    core: Option<SegCore>,
    worker: Option<AsyncWorker>,
}

impl SelfieSeg {
    pub const INPUT: &'static str = "pixel_values";
    pub const OUTPUT: &'static str = "alphas";

    pub fn load() -> Result<Self> {
        let (model, _, _) = Self::load_with_provider(&super::requested_ep())?;
        Ok(model)
    }

    pub fn load_with_provider(provider: &str) -> Result<(Self, &'static str, Option<String>)> {
        let resolved = registry::find_model("selfie_segmentation")
            .context("selfie_segmentation model not found; run scripts/fetch-models.sh")?;
        let loaded = load_session(&resolved.model_path, provider)?;
        let shape = &resolved.manifest.model.input.shape;
        let height = shape.get(2).copied().filter(|&n| n > 0).unwrap_or(256) as usize;
        let width = shape.get(3).copied().filter(|&n| n > 0).unwrap_or(height as i64) as usize;
        let rvm = if resolved.manifest.model.input.name == "src" {
            let r1_shape = input_shape4(
                &loaded.session,
                "r1i",
                [1, 16, (height / 2) as i64, (width / 2) as i64],
            );
            let r2_shape = input_shape4(
                &loaded.session,
                "r2i",
                [1, 20, (height / 4) as i64, (width / 4) as i64],
            );
            let r3_shape = input_shape4(
                &loaded.session,
                "r3i",
                [1, 40, (height / 8) as i64, (width / 8) as i64],
            );
            let r4_shape = input_shape4(
                &loaded.session,
                "r4i",
                [1, 64, (height / 16) as i64, (width / 16) as i64],
            );
            Some(RvmState {
                r1: vec![0f32; shape4_len(r1_shape)],
                r2: vec![0f32; shape4_len(r2_shape)],
                r3: vec![0f32; shape4_len(r3_shape)],
                r4: vec![0f32; shape4_len(r4_shape)],
                r1_shape,
                r2_shape,
                r3_shape,
                r4_shape,
            })
        } else {
            None
        };
        Ok((
            Self {
                width,
                height,
                input_buf: Vec::new(),
                core: Some(SegCore {
                    session: loaded.session,
                    width,
                    height,
                    rvm,
                }),
                worker: None,
            },
            loaded.active_ep,
            loaded.fallback,
        ))
    }

    fn downsample_into(&self, rgba: &[u8], w: usize, h: usize, stride: usize, input: &mut Vec<f32>) {
        let (mw, mh) = (self.width, self.height);
        let plane = mw * mh;
        input.resize(3 * plane, 0.0);
        let inv255 = 1.0 / 255.0;
        let (r_plane, gb) = input.split_at_mut(plane);
        let (g_plane, b_plane) = gb.split_at_mut(plane);
        for y in 0..mh {
            let sy = (y * h / mh).min(h - 1);
            let src_row = &rgba[sy * stride..];
            let dst_base = y * mw;
            for x in 0..mw {
                let sx = (x * w / mw).min(w - 1);
                let p = sx * 4;
                r_plane[dst_base + x] = src_row[p] as f32 * inv255;
                g_plane[dst_base + x] = src_row[p + 1] as f32 * inv255;
                b_plane[dst_base + x] = src_row[p + 2] as f32 * inv255;
            }
        }
    }

    /// Synchronous zero-lag segmentation reusing `input_buf` (no per-frame heap alloc).
    pub fn segment(&mut self, rgba: &[u8], w: usize, h: usize, stride: usize) -> Result<Mask> {
        let mut buf = std::mem::take(&mut self.input_buf);
        self.downsample_into(rgba, w, h, stride, &mut buf);
        let res = match self.core.as_mut() {
            Some(core) => core.run_tensor(&buf),
            None => Err(anyhow::anyhow!("selfie_segmentation moved to async worker")),
        };
        self.input_buf = buf;
        res
    }

    fn downsample_nv12_into(
        &self,
        y_plane: &[u8],
        y_stride: usize,
        uv_plane: &[u8],
        uv_stride: usize,
        w: usize,
        h: usize,
        input: &mut Vec<f32>,
    ) {
        let (mw, mh) = (self.width, self.height);
        let plane = mw * mh;
        input.resize(3 * plane, 0.0);
        let inv255 = 1.0 / 255.0;
        let (r_plane, gb) = input.split_at_mut(plane);
        let (g_plane, b_plane) = gb.split_at_mut(plane);
        for y in 0..mh {
            let sy = (y * h / mh).min(h - 1);
            let y_row = &y_plane[sy * y_stride..];
            let uv_row = &uv_plane[(sy / 2) * uv_stride..];
            let dst_base = y * mw;
            for x in 0..mw {
                let sx = (x * w / mw).min(w - 1);
                let c = (y_row[sx] as i32 - 16).max(0);
                let uv_idx = sx & !1;
                let d = uv_row[uv_idx] as i32 - 128;
                let e = uv_row[uv_idx + 1] as i32 - 128;
                let r = ((298 * c + 459 * e + 128) >> 8).clamp(0, 255);
                let g = ((298 * c - 55 * d - 136 * e + 128) >> 8).clamp(0, 255);
                let b = ((298 * c + 541 * d + 128) >> 8).clamp(0, 255);
                r_plane[dst_base + x] = r as f32 * inv255;
                g_plane[dst_base + x] = g as f32 * inv255;
                b_plane[dst_base + x] = b as f32 * inv255;
            }
        }
    }

    /// Non-blocking async segmentation directly from an NV12 frame (zero RGBA conversion).
    #[allow(clippy::too_many_arguments)]
    pub fn segment_async_nv12(
        &mut self,
        y_plane: &[u8],
        y_stride: usize,
        uv_plane: &[u8],
        uv_stride: usize,
        w: usize,
        h: usize,
        wait_first: bool,
    ) -> Result<Option<Mask>> {
        if self.worker.is_none()
            && let Some(core) = self.core.take()
        {
            self.worker = Some(AsyncWorker::spawn(core));
        }
        let Some(worker) = self.worker.as_ref() else {
            anyhow::bail!("selfie_segmentation worker unavailable");
        };
        let (lock, cvar) = &*worker.shared;
        let mut buf = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .recycle
                .take()
                .or_else(|| guard.pending.take())
                .unwrap_or_default()
        };
        self.downsample_nv12_into(y_plane, y_stride, uv_plane, uv_stride, w, h, &mut buf);
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let old = guard.pending.replace(buf);
        if old.is_some() && guard.recycle.is_none() {
            guard.recycle = old;
        }
        cvar.notify_one();
        if wait_first {
            while guard.fresh.is_none() && guard.last_err.is_none() && !guard.shutdown {
                guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        }
        if let Some(err) = guard.last_err.take() {
            anyhow::bail!("{err}");
        }
        Ok(guard.fresh.take())
    }

    pub fn dims(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    /// Non-blocking async segmentation from an exact `(width x height)` tight RGBA frame
    /// (already downscaled on GPU — zero CPU resize or YUV conversion).
    pub fn segment_async_rgba_exact(
        &mut self,
        rgba: &[u8],
        wait_first: bool,
    ) -> Result<Option<Mask>> {
        let plane = self.width * self.height;
        anyhow::ensure!(
            rgba.len() >= plane * 4,
            "segment_async_rgba_exact: expected {} bytes, got {}",
            plane * 4,
            rgba.len()
        );
        if self.worker.is_none()
            && let Some(core) = self.core.take()
        {
            self.worker = Some(AsyncWorker::spawn(core));
        }
        let Some(worker) = self.worker.as_ref() else {
            anyhow::bail!("selfie_segmentation worker unavailable");
        };
        let (lock, cvar) = &*worker.shared;
        let mut buf = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .recycle
                .take()
                .or_else(|| guard.pending.take())
                .unwrap_or_default()
        };
        buf.resize(3 * plane, 0.0);
        let inv255 = 1.0f32 / 255.0;
        let (r_plane, gb) = buf.split_at_mut(plane);
        let (g_plane, b_plane) = gb.split_at_mut(plane);
        for (i, px) in rgba[..plane * 4].chunks_exact(4).enumerate() {
            r_plane[i] = px[0] as f32 * inv255;
            g_plane[i] = px[1] as f32 * inv255;
            b_plane[i] = px[2] as f32 * inv255;
        }
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let old = guard.pending.replace(buf);
        if old.is_some() && guard.recycle.is_none() {
            guard.recycle = old;
        }
        cvar.notify_one();
        if wait_first {
            while guard.fresh.is_none() && guard.last_err.is_none() && !guard.shutdown {
                guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        }
        if let Some(err) = guard.last_err.take() {
            anyhow::bail!("{err}");
        }
        Ok(guard.fresh.take())
    }

    /// Non-blocking async segmentation for live video: submits the latest frame to the
    /// dedicated NPU thread and returns `Ok(Some(mask))` whenever a fresh mask is ready
    /// (blocking only when `wait_first` is true so frame 0 isn't shown unmasked).
    pub fn segment_async(
        &mut self,
        rgba: &[u8],
        w: usize,
        h: usize,
        stride: usize,
        wait_first: bool,
    ) -> Result<Option<Mask>> {
        if self.worker.is_none()
            && let Some(core) = self.core.take()
        {
            self.worker = Some(AsyncWorker::spawn(core));
        }
        let Some(worker) = self.worker.as_ref() else {
            anyhow::bail!("selfie_segmentation worker unavailable");
        };
        let (lock, cvar) = &*worker.shared;
        let mut buf = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.recycle.take().or_else(|| guard.pending.take()).unwrap_or_default()
        };
        self.downsample_into(rgba, w, h, stride, &mut buf);
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let old = guard.pending.replace(buf);
        if old.is_some() && guard.recycle.is_none() {
            guard.recycle = old;
        }
        cvar.notify_one();
        if wait_first {
            while guard.fresh.is_none() && guard.last_err.is_none() && !guard.shutdown {
                guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        }
        if let Some(err) = guard.last_err.take() {
            anyhow::bail!("{err}");
        }
        Ok(guard.fresh.take())
    }
}


/// A row-major foreground-probability mask (with optional decontaminated RGB foreground from RVM).
pub struct Mask {
    pub size: usize,
    pub values: Vec<f32>,
    pub fgr: Option<Vec<u8>>,
}

impl Mask {
    pub fn dims(&self) -> (usize, usize) {
        let mw = self.size;
        let mh = if mw > 0 && self.values.len() >= mw {
            self.values.len() / mw
        } else {
            mw
        };
        (mw, mh)
    }

    /// Pack `(fgr.r, fgr.g, fgr.b, pha_u8)` into a tight `mw*mh*4` RGBA buffer for GPU upload.
    /// Returns `(mw, mh, has_fgr)`.
    pub fn pack_rgba_into(&self, out: &mut Vec<u8>) -> (usize, usize, bool) {
        let (mw, mh) = self.dims();
        let plane = mw * mh;
        out.resize(plane * 4, 0);
        if let Some(fgr) = self.fgr.as_deref().filter(|f| f.len() == plane * 3) {
            for i in 0..plane {
                let p = i * 4;
                let fp = i * 3;
                out[p] = fgr[fp];
                out[p + 1] = fgr[fp + 1];
                out[p + 2] = fgr[fp + 2];
                out[p + 3] = (self.values[i].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            }
            (mw, mh, true)
        } else {
            for i in 0..plane {
                let p = i * 4;
                out[p] = 0;
                out[p + 1] = 0;
                out[p + 2] = 0;
                out[p + 3] = (self.values[i].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            }
            (mw, mh, false)
        }
    }

    /// Bilinearly sample the mask at normalized coords (`u`,`v` in `0..1`).
    pub fn sample(&self, u: f32, v: f32) -> f32 {
        let (mw, mh) = self.dims();
        let fx = (u * mw as f32 - 0.5).clamp(0.0, mw as f32 - 1.0);
        let fy = (v * mh as f32 - 0.5).clamp(0.0, mh as f32 - 1.0);
        let x0 = fx.floor() as usize;
        let y0 = fy.floor() as usize;
        let x1 = (x0 + 1).min(mw - 1);
        let y1 = (y0 + 1).min(mh - 1);
        let tx = fx - x0 as f32;
        let ty = fy - y0 as f32;
        let a = self.values[y0 * mw + x0];
        let b = self.values[y0 * mw + x1];
        let c = self.values[y1 * mw + x0];
        let d = self.values[y1 * mw + x1];
        let top = a + (b - a) * tx;
        let bot = c + (d - c) * tx;
        top + (bot - top) * ty
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_frame(w: usize, h: usize) -> Vec<u8> {
        let mut buf = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let cx = w as f32 / 2.0;
                let cy = h as f32 / 2.0;
                let d = ((x as f32 - cx).powi(2) + (y as f32 - cy).powi(2)).sqrt();
                let v = if d < w.min(h) as f32 / 4.0 { 200 } else { 20 };
                let p = (y * w + x) * 4;
                buf[p] = v;
                buf[p + 1] = v;
                buf[p + 2] = v;
                buf[p + 3] = 255;
            }
        }
        buf
    }

    #[test]
    fn selfie_seg_runs_and_returns_valid_mask() {
        if super::registry::find_model("selfie_segmentation").is_none() {
            eprintln!("skipping: selfie_segmentation model not installed");
            return;
        }
        if super::super::ensure_runtime().is_err() {
            eprintln!("skipping: onnxruntime not available");
            return;
        }
        let (w, h) = (64usize, 48usize);
        let frame = synthetic_frame(w, h);
        let mut model = SelfieSeg::load().expect("load selfie seg");
        let mask = model.segment(&frame, w, h, w * 4).expect("segment");
        assert!(mask.size > 0 && !mask.values.is_empty());
        assert!(mask.values.iter().all(|v| (0.0..=1.0).contains(v)));
        assert!(mask.sample(0.5, 0.5).is_finite());
    }
}
