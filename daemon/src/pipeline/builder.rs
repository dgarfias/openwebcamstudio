use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender as StdSender;

use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;
use shared::config::AppState;
use tracing::{info, warn};

use super::bridge::Bridge;
use super::{PipelineFormat, WorkerMsg, cameras, effects};

/// The GStreamer half of the virtual camera: capture, the effects bin, and an
/// appsink into the [`Bridge`] that [`super::provider`] serves from. It exists
/// only while a consumer is connected; dropping it releases the camera.
pub struct BuiltCapture {
    pipeline: gst::Pipeline,
    id: u64,
    built_at: std::time::Instant,
    is_gpu_pipeline: bool,
}

static NEXT_CAPTURE_ID: AtomicU64 = AtomicU64::new(0);

const PLAYING_TIMEOUT: gst::ClockTime = gst::ClockTime::from_seconds(5);

impl BuiltCapture {
    pub fn start(&self) -> Result<()> {
        if let Err(err) = self.pipeline.set_state(gst::State::Playing) {
            let bus_err = drain_bus_error(&self.pipeline);
            let _ = self.pipeline.set_state(gst::State::Null);
            if let Some(detail) = bus_err {
                return Err(anyhow::anyhow!("set pipeline to playing: {err}: {detail}"));
            }
            return Err(anyhow::Error::new(err).context("set pipeline to playing"));
        }

        let (result, _current, _pending) = self.pipeline.state(Some(PLAYING_TIMEOUT));
        if result.is_err() {
            let bus_err = drain_bus_error(&self.pipeline);
            let _ = self.pipeline.set_state(gst::State::Null);
            if let Some(detail) = bus_err {
                return Err(anyhow::anyhow!(
                    "pipeline failed to reach PLAYING: {detail}"
                ));
            }
            return Err(anyhow::anyhow!("pipeline failed to reach PLAYING"));
        }
        Ok(())
    }

    /// Tells [`WorkerMsg::CaptureFailed`] from an earlier, already replaced pipeline apart.
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn age(&self) -> std::time::Duration {
        self.built_at.elapsed()
    }

    /// After [`Self::start`]: report the first runtime error or EOS (the camera
    /// unplugged mid-stream) to the worker, and drop every other bus message so
    /// the unwatched bus doesn't queue them for the pipeline's lifetime.
    pub fn watch_bus(&self, worker: StdSender<WorkerMsg>) {
        let Some(bus) = self.pipeline.bus() else {
            return;
        };
        let id = self.id;
        let fired = AtomicBool::new(false);
        let report = move |msg: &gst::Message| {
            let Some(error) = runtime_failure(msg) else {
                return;
            };
            if !fired.swap(true, Ordering::Relaxed) {
                let _ = worker.send(WorkerMsg::CaptureFailed { id, error });
            }
        };
        let report = Arc::new(report);
        let handler = Arc::clone(&report);
        bus.set_sync_handler(move |_, msg| {
            handler(msg);
            gst::BusSyncReply::Drop
        });
        // Anything posted before the handler went in is still queued.
        while let Some(msg) = bus.pop() {
            report(&msg);
        }
    }

    pub fn stop(self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }

    pub fn apply_app_state(&self, app: &AppState) {
        if let Some(gl_el) = self.pipeline.by_name("oe_gl_effects") {
            let active = !app.bypass;
            let bg = &app.effects.bg_replace;
            gl_el.set_property("bg-replace-enabled", bg.enabled && active);
            gl_el.set_property("bg-replace-path", &bg.background);
        } else if let Some(effects_el) = self.pipeline.by_name("oe_effects") {
            effects::apply_app_state_to_elements(&effects_el, app);
        }
    }

    /// True if the toggled effect set requires switching between the zero-copy GPU
    /// fast path (`bg_replace` / passthrough) and the CPU `oe_effects` path (`portrait_blur`).
    pub fn needs_rebuild_for(&self, app: &AppState, fmt: PipelineFormat) -> bool {
        self.is_gpu_pipeline != should_use_gpu_pipeline(app, fmt)
    }

    pub fn swap_inference(&self, provider: &str) -> anyhow::Result<(String, Option<String>)> {
        if let Some(gl) = self.oe_gl_effects() {
            gl.swap_provider(provider)
        } else if let Some(oe) = self.oe_effects() {
            oe.swap_provider(provider)
        } else {
            let (active, detail) = oe_core::inference::predicted_active(provider);
            Ok((active.to_string(), detail))
        }
    }

    /// Report the live models' provider each time a background load changes it.
    pub fn watch_inference(&self, events: tokio::sync::mpsc::Sender<super::PipelineEvent>) {
        let el: Option<gst::Element> = self
            .pipeline
            .by_name("oe_gl_effects")
            .or_else(|| self.pipeline.by_name("oe_effects"));
        let Some(el) = el else { return };
        el.connect_notify(Some("inference-active"), move |el, _| {
            let _ = events.try_send(super::PipelineEvent::InferenceChanged {
                active: el.property("inference-active"),
                detail: el.property("inference-detail"),
            });
        });
    }

    /// The provider the live models are on, e.g. after a failed swap left them
    /// where they were.
    pub fn inference_active(&self) -> Option<String> {
        self.pipeline
            .by_name("oe_gl_effects")
            .or_else(|| self.pipeline.by_name("oe_effects"))
            .map(|el| el.property::<String>("inference-active"))
    }

    fn oe_effects(&self) -> Option<crate::pipeline::filters::oe_effects::OeEffects> {
        self.pipeline.by_name("oe_effects")?.downcast().ok()
    }

    fn oe_gl_effects(&self) -> Option<crate::pipeline::filters::oe_gl_effects::OeGlEffects> {
        self.pipeline.by_name("oe_gl_effects")?.downcast().ok()
    }
}

/// True when the active effects can run on the zero-copy VA-API + OpenGL ES shader
/// fast path (background replacement and/or passthrough) and all required GPU plugins exist.
fn wants_gpu_effects(app: &AppState) -> bool {
    app.bypass || !app.effects.portrait_blur.enabled
}

fn should_use_gpu_pipeline(app: &AppState, fmt: PipelineFormat) -> bool {
    fmt.width == 1920
        && fmt.height == 1080
        && wants_gpu_effects(app)
        && gst::ElementFactory::find("vajpegdec").is_some()
        && gst::ElementFactory::find("vapostproc").is_some()
        && gst::ElementFactory::find("glupload").is_some()
        && gst::ElementFactory::find("glcolorconvert").is_some()
        && gst::ElementFactory::find("gldownload").is_some()
        && gst::ElementFactory::find("oe_gl_effects").is_some()
        && resolve_camera(app)
            .is_some_and(|info| cameras::supports_mjpeg_mode(&info, 2560, 1440, fmt.fps))
}

/// The output caps: hardware-native NV12 when `vapostproc` is available (avoids
/// slow CPU detile+deinterleave inside the Intel VA driver on map), else I420.
fn output_caps(fmt: PipelineFormat, format: &str) -> gst::Caps {
    gst::Caps::builder("video/x-raw")
        .field("format", format)
        .field("width", fmt.width as i32)
        .field("height", fmt.height as i32)
        .field("framerate", gst::Fraction::new(fmt.fps, 1))
        .build()
}

/// Caps pinned on the camera source: the output's size and rate, raw or MJPEG.
/// Left to negotiate, a camera that only does 720p in MJPEG picks raw 640x480,
/// which videoscale then stretches.
fn source_caps(fmt: PipelineFormat) -> gst::Caps {
    let dims = |name: &str| {
        gst::Structure::builder(name)
            .field("width", fmt.width as i32)
            .field("height", fmt.height as i32)
            .field("framerate", gst::Fraction::new(fmt.fps, 1))
            .build()
    };
    gst::Caps::builder_full()
        .structure(dims("video/x-raw"))
        .structure(dims("image/jpeg"))
        .build()
}

/// The format the virtual camera should advertise for the currently selected
/// camera: its preferred native mode, or the default if nothing can be probed
/// (no camera -> `videotestsrc`, which renders any mode).
pub fn probe_format(app: &AppState) -> PipelineFormat {
    resolve_camera(app)
        .and_then(|info| cameras::preferred_format(&info))
        .unwrap_or(PipelineFormat::DEFAULT)
}

pub fn build_capture_pipeline(
    app: &AppState,
    fmt: PipelineFormat,
    bridge: Arc<Bridge>,
) -> Result<BuiltCapture> {
    let pipeline = gst::Pipeline::new();
    let source = build_source(app)?;

    let sink_caps = output_caps(fmt, "NV12");
    let appsink = gst_app::AppSink::builder()
        .name("oe_appsink")
        .caps(&sink_caps)
        .max_buffers(1)
        .drop(true)
        .build();

    appsink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                let caps = sample.caps().ok_or(gst::FlowError::Error)?;
                let info = gst_video::VideoInfo::from_caps(caps)
                    .map_err(|_| gst::FlowError::Error)?;
                let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info)
                    .map_err(|_| gst::FlowError::Error)?;
                let y_stride = frame.plane_stride()[0] as usize;
                let uv_stride = frame.plane_stride()[1] as usize;
                let y_plane = frame.plane_data(0).map_err(|_| gst::FlowError::Error)?;
                let uv_plane = frame.plane_data(1).map_err(|_| gst::FlowError::Error)?;
                bridge.store_nv12(
                    y_plane,
                    y_stride,
                    uv_plane,
                    uv_stride,
                    frame.width() as usize,
                    frame.height() as usize,
                );
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );

    let use_gpu_pipeline = should_use_gpu_pipeline(app, fmt);
    // Fast path: 2560x1440 MJPG -> hardware VA-API JPEG decode -> VA-API GPU supersample to 1080p.
    let use_va_supersample = fmt.width == 1920
        && fmt.height == 1080
        && gst::ElementFactory::find("vajpegdec").is_some()
        && gst::ElementFactory::find("vapostproc").is_some()
        && resolve_camera(app).is_some_and(|info| cameras::supports_mjpeg_mode(&info, 2560, 1440, fmt.fps));

    if use_gpu_pipeline {
        info!("using zero-copy VA-API DMABuf -> Arc B390 OpenGL ES shader -> native NV12 pipeline");
        let ss_caps = gst::Caps::builder("image/jpeg")
            .field("width", 2560i32)
            .field("height", 1440i32)
            .field("framerate", gst::Fraction::new(fmt.fps, 1))
            .build();
        let src_filter = gst::ElementFactory::make("capsfilter")
            .name("oe_src_caps")
            .property("caps", ss_caps)
            .build()
            .context("create supersample source capsfilter")?;
        let va_dec = gst::ElementFactory::make("vajpegdec")
            .name("oe_va_jpegdec")
            .build()
            .context("create vajpegdec")?;
        let va_post = gst::ElementFactory::make("vapostproc")
            .name("oe_va_postproc")
            .build()
            .context("create vapostproc")?;
        if va_post.has_property("denoise") {
            va_post.set_property("denoise", 18.0f32);
        }
        if va_post.has_property("skin-tone") {
            va_post.set_property("skin-tone", 4.0f32);
        }
        if va_post.has_property("scale-method") {
            va_post.set_property_from_str("scale-method", "hq");
        }
        if va_post.has_property("interpolation-method") {
            va_post.set_property_from_str("interpolation-method", "advanced");
        }
        let dmabuf_caps = gst::Caps::builder("video/x-raw")
            .features(["memory:DMABuf"])
            .field("format", "DMA_DRM")
            .field("width", fmt.width as i32)
            .field("height", fmt.height as i32)
            .field("framerate", gst::Fraction::new(fmt.fps, 1))
            .build();
        let dmabuf_filter = gst::ElementFactory::make("capsfilter")
            .name("oe_dmabuf_caps")
            .property("caps", dmabuf_caps)
            .build()
            .context("create DMABuf capsfilter")?;
        let gl_upload = gst::ElementFactory::make("glupload")
            .name("oe_gl_upload")
            .build()
            .context("create glupload")?;
        let gl_conv_in = gst::ElementFactory::make("glcolorconvert")
            .name("oe_gl_conv_in")
            .build()
            .context("create glcolorconvert (in)")?;
        let gl_rgba_caps = gst::Caps::builder("video/x-raw")
            .features(["memory:GLMemory"])
            .field("format", "RGBA")
            .field("texture-target", "2D")
            .field("width", fmt.width as i32)
            .field("height", fmt.height as i32)
            .build();
        let gl_rgba_filter = gst::ElementFactory::make("capsfilter")
            .name("oe_gl_rgba_caps")
            .property("caps", gl_rgba_caps)
            .build()
            .context("create GL RGBA capsfilter")?;
        let gl_effects = gst::ElementFactory::make("oe_gl_effects")
            .name("oe_gl_effects")
            .build()
            .context("create oe_gl_effects")?;

        let active = !app.bypass;
        gl_effects.set_property("bg-replace-enabled", app.effects.bg_replace.enabled && active);
        gl_effects.set_property("bg-replace-path", &app.effects.bg_replace.background);
        let provider = oe_core::inference::effective_ep(app.inference.provider.as_str());
        if gl_effects.property::<String>("inference-provider") != provider {
            gl_effects.set_property("inference-provider", provider);
        }

        let gl_conv_out = gst::ElementFactory::make("glcolorconvert")
            .name("oe_gl_conv_out")
            .build()
            .context("create glcolorconvert (out)")?;
        let gl_nv12_caps = gst::Caps::builder("video/x-raw")
            .features(["memory:GLMemory"])
            .field("format", "NV12")
            .field("width", fmt.width as i32)
            .field("height", fmt.height as i32)
            .field("colorimetry", "bt709")
            .build();
        let gl_nv12_filter = gst::ElementFactory::make("capsfilter")
            .name("oe_gl_nv12_caps")
            .property("caps", gl_nv12_caps)
            .build()
            .context("create GL NV12 capsfilter")?;
        let gl_download = gst::ElementFactory::make("gldownload")
            .name("oe_gl_download")
            .build()
            .context("create gldownload")?;

        pipeline.add_many([
            &source,
            &src_filter,
            &va_dec,
            &va_post,
            &dmabuf_filter,
            &gl_upload,
            &gl_conv_in,
            &gl_rgba_filter,
            &gl_effects,
            &gl_conv_out,
            &gl_nv12_filter,
            &gl_download,
            appsink.upcast_ref(),
        ])?;
        gst::Element::link_many([
            &source,
            &src_filter,
            &va_dec,
            &va_post,
            &dmabuf_filter,
            &gl_upload,
            &gl_conv_in,
            &gl_rgba_filter,
            &gl_effects,
            &gl_conv_out,
            &gl_nv12_filter,
            &gl_download,
            appsink.upcast_ref(),
        ])
        .context("link zero-copy GPU capture pipeline")?;
    } else if use_va_supersample {
        let effects_bin = effects::build_effects_bin(app)?;
        info!("using VA-API hardware MJPEG decode + 2560x1440->1920x1080 HQ NV12 supersampling + CPU effects fallback");
        let ss_caps = gst::Caps::builder("image/jpeg")
            .field("width", 2560i32)
            .field("height", 1440i32)
            .field("framerate", gst::Fraction::new(fmt.fps, 1))
            .build();
        let src_filter = gst::ElementFactory::make("capsfilter")
            .name("oe_src_caps")
            .property("caps", ss_caps)
            .build()
            .context("create supersample source capsfilter")?;
        let va_dec = gst::ElementFactory::make("vajpegdec")
            .name("oe_va_jpegdec")
            .build()
            .context("create vajpegdec")?;
        let va_post = gst::ElementFactory::make("vapostproc")
            .name("oe_va_postproc")
            .build()
            .context("create vapostproc")?;
        if va_post.has_property("denoise") {
            va_post.set_property("denoise", 18.0f32);
        }
        if va_post.has_property("skin-tone") {
            va_post.set_property("skin-tone", 4.0f32);
        }
        if va_post.has_property("scale-method") {
            va_post.set_property_from_str("scale-method", "hq");
        }
        if va_post.has_property("interpolation-method") {
            va_post.set_property_from_str("interpolation-method", "advanced");
        }
        let va_nv12_caps = gst::Caps::builder("video/x-raw")
            .field("format", "NV12")
            .field("width", fmt.width as i32)
            .field("height", fmt.height as i32)
            .field("framerate", gst::Fraction::new(fmt.fps, 1))
            .build();
        let va_caps = gst::ElementFactory::make("capsfilter")
            .name("oe_va_nv12_caps")
            .property("caps", va_nv12_caps)
            .build()
            .context("create VA NV12 capsfilter")?;

        pipeline.add_many([
            &source,
            &src_filter,
            &va_dec,
            &va_post,
            &va_caps,
            effects_bin.upcast_ref(),
            appsink.upcast_ref(),
        ])?;
        gst::Element::link_many([
            &source,
            &src_filter,
            &va_dec,
            &va_post,
            &va_caps,
            effects_bin.upcast_ref(),
            appsink.upcast_ref(),
        ])
        .context("link VA-API supersample capture pipeline")?;
    } else {
        let effects_bin = effects::build_effects_bin(app)?;
        let caps = gst::ElementFactory::make("capsfilter")
            .property("caps", output_caps(fmt, "NV12"))
            .build()
            .context("create capsfilter")?;
        let src_filter = gst::ElementFactory::make("capsfilter")
            .name("oe_src_caps")
            .property("caps", source_caps(fmt))
            .build()
            .context("create source capsfilter")?;

        let decoder = gst::ElementFactory::make("decodebin")
            .name("oe_in_decode")
            .build()
            .context("create input decodebin")?;

        let convert = gst::ElementFactory::make("videoconvert")
            .name("oe_in_convert")
            .build()
            .context("create input videoconvert")?;
        let scale = gst::ElementFactory::make("videoscale")
            .name("oe_in_scale")
            .build()
            .context("create input videoscale")?;

        pipeline.add_many([
            &source,
            &src_filter,
            &decoder,
            &convert,
            &scale,
            &caps,
            effects_bin.upcast_ref(),
            appsink.upcast_ref(),
        ])?;

        gst::Element::link_many([&source, &src_filter, &decoder])
            .context("link source -> src caps -> decoder")?;
        let convert_weak = convert.downgrade();
        decoder.connect_pad_added(move |_dbin, src_pad| {
            let Some(convert) = convert_weak.upgrade() else {
                return;
            };
            let Some(sink_pad) = convert.static_pad("sink") else {
                return;
            };
            if sink_pad.is_linked() {
                return;
            }
            if let Err(err) = src_pad.link(&sink_pad) {
                tracing::error!(?err, "failed to link decodebin -> videoconvert");
            }
        });
        gst::Element::link_many([
            &convert,
            &scale,
            &caps,
            effects_bin.upcast_ref(),
            appsink.upcast_ref(),
        ])?;
    }

    Ok(BuiltCapture {
        pipeline,
        id: NEXT_CAPTURE_ID.fetch_add(1, Ordering::Relaxed),
        built_at: std::time::Instant::now(),
        is_gpu_pipeline: use_gpu_pipeline,
    })
}

fn runtime_failure(msg: &gst::Message) -> Option<String> {
    match msg.view() {
        gst::MessageView::Error(err) => Some(describe_error(err)),
        gst::MessageView::Eos(_) => Some("camera stream ended".into()),
        _ => None,
    }
}

fn describe_error(err: &gst::message::Error) -> String {
    let src = err
        .src()
        .map(|s| s.path_string().to_string())
        .unwrap_or_else(|| "<unknown>".into());
    let debug = err.debug().map(|d| format!(" [{d}]")).unwrap_or_default();
    format!("{src}: {}{debug}", err.error())
}

fn drain_bus_error(pipeline: &gst::Pipeline) -> Option<String> {
    let bus = pipeline.bus()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
    while std::time::Instant::now() < deadline {
        let Some(msg) = bus.timed_pop(Some(gst::ClockTime::from_mseconds(50))) else {
            continue;
        };
        if let gst::MessageView::Error(err) = msg.view() {
            return Some(describe_error(err));
        }
    }
    None
}

/// The configured camera if it exists, else the autodetected one; `None`
/// means `videotestsrc`. `probe_format` and `build_source` both use it, so
/// the probed mode belongs to the camera that opens.
pub(crate) fn resolve_camera(app: &AppState) -> Option<cameras::CameraInfo> {
    let selected = app.camera.selected.trim();

    if !selected.is_empty() {
        if let Some(info) = cameras::enumerate().into_iter().find(|c| c.id == selected) {
            return Some(info);
        }
        if is_v4l2_video_node(selected) {
            return Some(cameras::CameraInfo {
                id: selected.to_string(),
                name: selected.to_string(),
                path: selected.to_string(),
                api: String::from("v4l2"),
            });
        }
        warn!(
            selected,
            "configured camera not found; falling back to autodetect"
        );
    }

    cameras::autodetect()
}

fn is_v4l2_video_node(path: &str) -> bool {
    path.strip_prefix("/dev/video")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn build_source(app: &AppState) -> Result<gst::Element> {
    if let Some(info) = resolve_camera(app) {
        info!(id = %info.id, name = %info.name, api = %info.api, "using camera");
        return cameras::build_source_for(&info);
    }

    warn!("no camera available; using videotestsrc fallback");
    gst::ElementFactory::make("videotestsrc")
        .property("is-live", true)
        .property_from_str("pattern", "smpte")
        .build()
        .context("create videotestsrc fallback")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_dev_video_n_is_opened_unenumerated() {
        assert!(is_v4l2_video_node("/dev/video0"));
        assert!(is_v4l2_video_node("/dev/video12"));
        assert!(!is_v4l2_video_node("/dev/video"));
        assert!(!is_v4l2_video_node("/dev/video0/../sda"));
        assert!(!is_v4l2_video_node("/dev/videox"));
    }

    fn failure(rx: &std::sync::mpsc::Receiver<WorkerMsg>) -> Option<(u64, String)> {
        match rx.try_recv().ok()? {
            WorkerMsg::CaptureFailed { id, error } => Some((id, error)),
            _ => None,
        }
    }

    #[test]
    fn bus_watch_reports_the_first_runtime_error_once() {
        gst::init().unwrap();
        let capture = BuiltCapture {
            pipeline: gst::Pipeline::new(),
            id: 7,
            built_at: std::time::Instant::now(),
            is_gpu_pipeline: false,
        };
        let bus = capture.pipeline.bus().unwrap();
        let post_error = || {
            let msg = gst::message::Error::builder(gst::ResourceError::Read, "No such device")
                .src(&capture.pipeline)
                .build();
            bus.post(msg).unwrap();
        };
        // Posted before the watch: still reported.
        post_error();
        let (tx, rx) = std::sync::mpsc::channel();
        capture.watch_bus(tx);
        let (id, error) = failure(&rx).expect("queued error was not reported");
        assert_eq!(id, 7);
        assert!(error.contains("No such device"), "{error}");

        post_error();
        assert!(failure(&rx).is_none(), "a second error was reported");
        assert!(bus.pop().is_none(), "the watched bus still queues messages");
    }

    #[test]
    fn bus_watch_reports_eos() {
        gst::init().unwrap();
        let capture = BuiltCapture {
            pipeline: gst::Pipeline::new(),
            id: 1,
            built_at: std::time::Instant::now(),
            is_gpu_pipeline: false,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        capture.watch_bus(tx);
        let bus = capture.pipeline.bus().unwrap();
        bus.post(gst::message::Latency::new()).unwrap();
        assert!(failure(&rx).is_none(), "latency counted as a failure");
        bus.post(gst::message::Eos::new()).unwrap();
        assert!(failure(&rx).is_some(), "EOS was not reported");
    }
}
