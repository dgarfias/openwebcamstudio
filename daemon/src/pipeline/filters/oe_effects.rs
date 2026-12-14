//! The CPU filter hosting every effect; see docs/architecture.md#the-oe_effects-element.

use gst::glib;
use gst::glib::subclass::prelude::*;
use gstreamer as gst;
use gstreamer_video as gst_video;

glib::wrapper! {
    pub struct OeEffects(ObjectSubclass<imp::OeEffects>)
        @extends gst_video::VideoFilter, gstreamer_base::BaseTransform, gst::Element, gst::Object;
}

impl OeEffects {
    pub fn swap_provider(&self, target_provider: &str) -> anyhow::Result<(String, Option<String>)> {
        self.imp().swap_provider(target_provider)
    }

    pub fn generation(&self) -> u64 {
        self.imp().generation()
    }
}

mod imp {
    use std::sync::{LazyLock, Mutex};
    use std::time::Duration;

    use gst::glib;
    use gst_base::subclass::BaseTransformMode;
    use gstreamer as gst;
    use gstreamer_base as gst_base;
    use gstreamer_video as gst_video;
    use gstreamer_video::prelude::*;
    use gstreamer_video::subclass::prelude::*;
    use oe_core::effects::Effects;
    use oe_core::effects::settings::DEFAULT_STRENGTH;
    use oe_core::inference::engine::{Engine, LoadRequest};

    #[derive(Default)]
    struct State {
        effects: Effects,
        /// The packed frame, reused to skip a multi-MB allocation per frame.
        canvas: Vec<u8>,
    }

    /// Unused sessions are freed on a timer, since passthrough stops frames reaching the filter.
    const MODEL_IDLE_UNLOAD: Duration = Duration::from_secs(60);
    const REAP_INTERVAL: Duration = Duration::from_secs(5);

    fn spawn_model_reaper(weak: glib::WeakRef<super::OeEffects>) {
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(REAP_INTERVAL);
                let Some(obj) = weak.upgrade() else { return };
                let freed = obj
                    .imp()
                    .state
                    .lock()
                    .unwrap()
                    .effects
                    .engine
                    .unload_idle(MODEL_IDLE_UNLOAD);
                if freed {
                    tracing::info!("unloaded idle models");
                    unsafe { libc::malloc_trim(0) };
                }
            }
        });
    }

    /// Compile queued models off the streaming thread; their effects skip frames until they land.
    fn spawn_loader(weak: glib::WeakRef<super::OeEffects>, request: LoadRequest) {
        std::thread::spawn(move || {
            let loaded = request.run();
            let Some(obj) = weak.upgrade() else { return };
            let adopted = obj.imp().state.lock().unwrap().effects.engine.adopt(loaded);
            if adopted {
                obj.notify("inference-active");
            }
        });
    }

    #[derive(Default)]
    pub struct OeEffects {
        state: Mutex<State>,
    }

    impl OeEffects {
        pub fn generation(&self) -> u64 {
            self.state.lock().unwrap().effects.engine.generation
        }

        /// Reload every model on `target_provider` off the state lock, then swap; see docs/architecture.md#inference.
        pub fn swap_provider(
            &self,
            target_provider: &str,
        ) -> anyhow::Result<(String, Option<String>)> {
            let target = target_provider.trim().to_ascii_lowercase();
            let wanted = self.state.lock().unwrap().effects.engine.loaded();
            let fresh = Engine::load(&target, wanted)?;
            let mut state = self.state.lock().unwrap();
            let engine = &mut state.effects.engine;
            engine.replace(fresh);
            Ok((engine.active.to_string(), engine.detail.clone()))
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for OeEffects {
        const NAME: &'static str = "OeEffects";
        type Type = super::OeEffects;
        type ParentType = gst_video::VideoFilter;
    }

    impl ObjectImpl for OeEffects {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
                vec![
                    glib::ParamSpecBoolean::builder("portrait-blur-enabled").build(),
                    glib::ParamSpecUInt::builder("portrait-blur-strength")
                        .minimum(0)
                        .maximum(100)
                        .default_value(DEFAULT_STRENGTH)
                        .build(),
                    glib::ParamSpecBoolean::builder("bg-replace-enabled").build(),
                    glib::ParamSpecString::builder("bg-replace-path").build(),
                    glib::ParamSpecString::builder("inference-provider")
                        .default_value(Some("auto"))
                        .build(),
                    glib::ParamSpecUInt64::builder("inference-generation")
                        .default_value(0)
                        .read_only()
                        .build(),
                    glib::ParamSpecString::builder("inference-active")
                        .default_value(Some("cpu"))
                        .read_only()
                        .build(),
                    glib::ParamSpecString::builder("inference-detail")
                        .read_only()
                        .build(),
                ]
            });
            PROPERTIES.as_ref()
        }

        fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
            let mut state = self.state.lock().unwrap();
            let fx = &mut state.effects;
            let s = &mut fx.settings;
            match pspec.name() {
                "portrait-blur-enabled" => s.blur_enabled = value.get().unwrap(),
                "portrait-blur-strength" => s.blur_strength = value.get().unwrap(),
                "bg-replace-enabled" => s.bg_enabled = value.get().unwrap(),
                "bg-replace-path" => {
                    fx.set_bg_path(value.get::<Option<String>>().unwrap().unwrap_or_default())
                }
                "inference-provider" => {
                    let p = value
                        .get::<Option<String>>()
                        .unwrap()
                        .unwrap_or_else(|| "auto".into());
                    drop(state);
                    if let Err(err) = self.swap_provider(&p) {
                        tracing::error!(%err, "failed to swap inference provider");
                    }
                    return;
                }
                _ => unimplemented!(),
            }
            let active = state.effects.settings.active();
            if !active {
                state.effects.pause();
            }
            drop(state);
            self.obj().set_passthrough(!active);
        }

        fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
            let state = self.state.lock().unwrap();
            let s = &state.effects.settings;
            let engine = &state.effects.engine;
            match pspec.name() {
                "portrait-blur-enabled" => s.blur_enabled.to_value(),
                "portrait-blur-strength" => s.blur_strength.to_value(),
                "bg-replace-enabled" => s.bg_enabled.to_value(),
                "bg-replace-path" => s.bg_path.to_value(),
                "inference-provider" => engine.provider.to_value(),
                "inference-generation" => engine.generation.to_value(),
                "inference-active" => engine.active.to_value(),
                "inference-detail" => engine.detail.to_value(),
                _ => unimplemented!(),
            }
        }

        fn constructed(&self) {
            self.parent_constructed();
            let mut state = self.state.lock().unwrap();
            state.effects.engine.background = true;
            let active = state.effects.settings.active();
            drop(state);
            self.obj().set_passthrough(!active);
            spawn_model_reaper(self.obj().downgrade());
        }
    }

    impl GstObjectImpl for OeEffects {}

    impl ElementImpl for OeEffects {
        fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
            static META: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
                gst::subclass::ElementMetadata::new(
                    "Open Webcam Studio ML Effects",
                    "Filter/Effect/Video",
                    "Portrait blur, background replace, and center stage via ONNX inference",
                    "Aryan <hello@funinkina.co.in>",
                )
            });
            Some(&*META)
        }

        fn pad_templates() -> &'static [gst::PadTemplate] {
            static TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
                let caps = gst_video::VideoCapsBuilder::new()
                    .format_list([gst_video::VideoFormat::Nv12, gst_video::VideoFormat::Rgba])
                    .build();
                let src = gst::PadTemplate::new(
                    "src",
                    gst::PadDirection::Src,
                    gst::PadPresence::Always,
                    &caps,
                )
                .unwrap();
                let sink = gst::PadTemplate::new(
                    "sink",
                    gst::PadDirection::Sink,
                    gst::PadPresence::Always,
                    &caps,
                )
                .unwrap();
                vec![src, sink]
            });
            TEMPLATES.as_ref()
        }
    }

    impl BaseTransformImpl for OeEffects {
        const MODE: BaseTransformMode = BaseTransformMode::AlwaysInPlace;
        const PASSTHROUGH_ON_SAME_CAPS: bool = false;
        const TRANSFORM_IP_ON_PASSTHROUGH: bool = false;
    }

    impl VideoFilterImpl for OeEffects {
        fn set_info(
            &self,
            incaps: &gst::Caps,
            in_info: &gst_video::VideoInfo,
            outcaps: &gst::Caps,
            out_info: &gst_video::VideoInfo,
        ) -> Result<(), gst::LoggableError> {
            self.state.lock().unwrap().effects.reset_for_new_size();
            self.parent_set_info(incaps, in_info, outcaps, out_info)
        }

        fn transform_frame_ip(
            &self,
            frame: &mut gst_video::VideoFrameRef<&mut gst::BufferRef>,
        ) -> Result<gst::FlowSuccess, gst::FlowError> {
            let w = frame.width() as usize;
            let h = frame.height() as usize;
            if w == 0 || h == 0 {
                return Ok(gst::FlowSuccess::Ok);
            }
            let format = frame.format();

            let mut state = self.state.lock().unwrap();
            if !state.effects.busy() {
                state.effects.pause();
                drop(state);
                self.obj().set_passthrough(true);
                return Ok(gst::FlowSuccess::Ok);
            }

            if format == gst_video::VideoFormat::Nv12 {
                let y_stride = frame.plane_stride()[0] as usize;
                let uv_stride = frame.plane_stride()[1] as usize;
                let (y_ptr, y_len) = {
                    let p = frame.plane_data_mut(0).map_err(|_| gst::FlowError::Error)?;
                    (p.as_mut_ptr(), p.len())
                };
                let (uv_ptr, uv_len) = {
                    let p = frame.plane_data_mut(1).map_err(|_| gst::FlowError::Error)?;
                    (p.as_mut_ptr(), p.len())
                };
                let y_start = y_ptr as usize;
                let uv_start = uv_ptr as usize;
                if !(uv_start >= y_start + y_len || y_start >= uv_start + uv_len) {
                    return Err(gst::FlowError::Error);
                }
                // SAFETY: `frame` holds an exclusive writable mapping of both planes,
                // and we verified the Y and UV address ranges are strictly disjoint.
                let (y_plane, uv_plane) = unsafe {
                    (
                        std::slice::from_raw_parts_mut(y_ptr, y_len),
                        std::slice::from_raw_parts_mut(uv_ptr, uv_len),
                    )
                };
                if state.effects.can_process_nv12() {
                    state
                        .effects
                        .process_nv12(y_plane, y_stride, uv_plane, uv_stride, w, h);
                } else {
                    let mut img = std::mem::take(&mut state.canvas);
                    nv12_to_rgba(y_plane, y_stride, uv_plane, uv_stride, &mut img, w, h);
                    state.effects.process(&mut img, w, h);
                    rgba_to_nv12(&img, y_plane, y_stride, uv_plane, uv_stride, w, h);
                    state.canvas = img;
                }
            } else {
                let stride = frame.plane_stride()[0] as usize;
                let plane = frame.plane_data_mut(0).map_err(|_| gst::FlowError::Error)?;
                let row_bytes = w * 4;
                if stride == row_bytes && plane.len() >= row_bytes * h {
                    state.effects.process(&mut plane[..row_bytes * h], w, h);
                } else {
                    let mut img = std::mem::take(&mut state.canvas);
                    pack_into(plane, &mut img, w, h, stride);
                    state.effects.process(&mut img, w, h);
                    unpack(&img, plane, w, h, stride);
                    state.canvas = img;
                }
            }
            let request = state.effects.engine.take_request();
            drop(state);
            if let Some(request) = request {
                spawn_loader(self.obj().downgrade(), request);
            }
            Ok(gst::FlowSuccess::Ok)
        }
    }

    /// Fallback BT.709 NV12 -> tight RGBA conversion (only when non-NV12 effects are enabled).
    fn nv12_to_rgba(
        y_plane: &[u8],
        y_stride: usize,
        uv_plane: &[u8],
        uv_stride: usize,
        out: &mut Vec<u8>,
        w: usize,
        h: usize,
    ) {
        out.resize(w * h * 4, 255);
        for y in 0..h {
            let y_row = &y_plane[y * y_stride..];
            let uv_row = &uv_plane[(y / 2) * uv_stride..];
            let dst_row = &mut out[y * w * 4..(y + 1) * w * 4];
            for x in 0..w {
                let c = (y_row[x] as i32 - 16).max(0);
                let uv_i = x & !1;
                let d = uv_row[uv_i] as i32 - 128;
                let e = uv_row[uv_i + 1] as i32 - 128;
                let p = x * 4;
                dst_row[p] = ((298 * c + 459 * e + 128) >> 8).clamp(0, 255) as u8;
                dst_row[p + 1] = ((298 * c - 55 * d - 136 * e + 128) >> 8).clamp(0, 255) as u8;
                dst_row[p + 2] = ((298 * c + 541 * d + 128) >> 8).clamp(0, 255) as u8;
                dst_row[p + 3] = 255;
            }
        }
    }

    /// Fallback tight RGBA -> BT.709 NV12 conversion.
    fn rgba_to_nv12(
        img: &[u8],
        y_plane: &mut [u8],
        y_stride: usize,
        uv_plane: &mut [u8],
        uv_stride: usize,
        w: usize,
        h: usize,
    ) {
        for y in 0..h {
            let src_row = &img[y * w * 4..(y + 1) * w * 4];
            let y_row = &mut y_plane[y * y_stride..y * y_stride + w];
            for x in 0..w {
                let p = x * 4;
                let (r, g, b) = (src_row[p] as i32, src_row[p + 1] as i32, src_row[p + 2] as i32);
                y_row[x] = (16 + ((47 * r + 157 * g + 16 * b + 128) >> 8)).clamp(16, 235) as u8;
            }
        }
        let cw = w / 2;
        let ch = h / 2;
        for cy in 0..ch {
            let r0 = &img[(cy * 2) * w * 4..];
            let r1 = &img[(cy * 2 + 1) * w * 4..];
            let uv_row = &mut uv_plane[cy * uv_stride..cy * uv_stride + cw * 2];
            for cx in 0..cw {
                let p0 = (cx * 2) * 4;
                let p1 = p0 + 4;
                let r = ((r0[p0] as i32 + r0[p1] as i32 + r1[p0] as i32 + r1[p1] as i32 + 2) >> 2);
                let g = ((r0[p0 + 1] as i32 + r0[p1 + 1] as i32 + r1[p0 + 1] as i32 + r1[p1 + 1] as i32 + 2) >> 2);
                let b = ((r0[p0 + 2] as i32 + r0[p1 + 2] as i32 + r1[p0 + 2] as i32 + r1[p1 + 2] as i32 + 2) >> 2);
                uv_row[cx * 2] = (128 + ((-26 * r - 87 * g + 112 * b + 128) >> 8)).clamp(16, 240) as u8;
                uv_row[cx * 2 + 1] = (128 + ((112 * r - 102 * g - 10 * b + 128) >> 8)).clamp(16, 240) as u8;
            }
        }
    }

    /// Pack a strided RGBA plane into the reusable tight `w*h*4` buffer.
    fn pack_into(plane: &[u8], out: &mut Vec<u8>, w: usize, h: usize, stride: usize) {
        let row = w * 4;
        out.resize(row * h, 0);
        for y in 0..h {
            out[y * row..y * row + row].copy_from_slice(&plane[y * stride..y * stride + row]);
        }
    }

    /// Write a tight RGBA buffer back into the strided plane.
    fn unpack(img: &[u8], plane: &mut [u8], w: usize, h: usize, stride: usize) {
        let row = w * 4;
        for y in 0..h {
            plane[y * stride..y * stride + row].copy_from_slice(&img[y * row..y * row + row]);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn element_swap_provider_bumps_generation_and_updates_active() {
            let element = OeEffects::default();
            assert_eq!(element.generation(), 0);

            let (active, _) = element.swap_provider("cpu").expect("swap to cpu");
            assert_eq!(element.generation(), 1);
            assert_eq!(active, "cpu");

            let (_active2, _) = element.swap_provider("auto").expect("swap to auto");
            assert_eq!(element.generation(), 2);
        }

        #[test]
        fn npu_request_without_npu_reports_cpu_and_why() {
            if oe_core::inference::probe_npu_cached().available {
                eprintln!("skipping: an NPU is present");
                return;
            }
            let element = OeEffects::default();
            let (active, detail) = element.swap_provider(" NPU ").expect("swap to npu");
            assert_eq!(active, "cpu");
            assert!(detail.is_some(), "the CPU fallback must say why");
            assert_eq!(element.state.lock().unwrap().effects.engine.provider, "npu");

            let (active, detail) = element.swap_provider("cpu").expect("swap to cpu");
            assert_eq!((active.as_str(), detail), ("cpu", None));
        }
    }
}
