use anyhow::{Context, Result};
use gst::prelude::*;
use gstreamer as gst;

use shared::config::AppState;

/// The effects bin: `queue → videoconvert → RGBA caps → oe_effects →
/// videoconvert → videoscale`. Every effect runs in `oe_effects` on RGBA
/// system memory; the trailing converters head back to the I420 output.
pub fn build_effects_bin(app: &AppState) -> Result<gst::Bin> {
    let bin = gst::Bin::new();

    let queue = gst::ElementFactory::make("queue")
        .property("max-size-buffers", 2u32)
        .property_from_str("leaky", "downstream")
        .build()
        .context("create queue")?;
    let convert_in = gst::ElementFactory::make("videoconvert")
        .property("n-threads", 4u32)
        .build()
        .context("create videoconvert (to RGBA)")?;
    let rgba_caps = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gstreamer_video::VideoCapsBuilder::new()
                .format_list([
                    gstreamer_video::VideoFormat::Nv12,
                    gstreamer_video::VideoFormat::Rgba,
                ])
                .build(),
        )
        .build()
        .context("create NV12/RGBA capsfilter")?;
    let effects = gst::ElementFactory::make("oe_effects")
        .name("oe_effects")
        .build()
        .context("create oe_effects")?;
    // videoconvert is zero-cost passthrough when both oe_effects and appsink use NV12.
    let convert_out = gst::ElementFactory::make("videoconvert")
        .property("n-threads", 4u32)
        .build()
        .context("create videoconvert (output)")?;
    let scale = gst::ElementFactory::make("videoscale")
        .build()
        .context("create videoscale")?;

    apply_app_state_to_elements(&effects, app);
    // Not in apply_app_state_to_elements, which runs per change: this reloads every model.
    let provider = oe_core::inference::effective_ep(app.inference.provider.as_str());
    if effects.property::<String>("inference-provider") != provider {
        effects.set_property("inference-provider", provider);
    }

    bin.add_many([
        &queue,
        &convert_in,
        &rgba_caps,
        &effects,
        &convert_out,
        &scale,
    ])?;
    gst::Element::link_many([
        &queue,
        &convert_in,
        &rgba_caps,
        &effects,
        &convert_out,
        &scale,
    ])?;

    let sink_pad = queue.static_pad("sink").context("queue sink pad")?;
    let src_pad = scale.static_pad("src").context("scale src pad")?;
    bin.add_pad(&gst::GhostPad::with_target(&sink_pad)?)?;
    bin.add_pad(&gst::GhostPad::with_target(&src_pad)?)?;

    Ok(bin)
}

pub fn apply_app_state_to_elements(effects: &gst::Element, app: &AppState) {
    let active = !app.bypass;

    let blur = &app.effects.portrait_blur;
    effects.set_property("portrait-blur-enabled", blur.enabled && active);
    effects.set_property("portrait-blur-strength", blur.strength as u32);

    let bg = &app.effects.bg_replace;
    effects.set_property("bg-replace-enabled", bg.enabled && active);
    effects.set_property("bg-replace-path", &bg.background);
}

/// The models the effects [`apply_app_state_to_elements`] enables will ask for.
pub fn wanted_models(app: &AppState) -> oe_core::inference::engine::LoadedModels {
    let fx = &app.effects;
    let on = |enabled: bool| enabled && !app.bypass;
    oe_core::inference::engine::LoadedModels {
        selfie: on(fx.portrait_blur.enabled || fx.bg_replace.enabled),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn effects_available() -> bool {
        gst::init().unwrap();
        super::super::filters::register().unwrap();
        gst::ElementFactory::find("videoconvert").is_some()
    }

    #[test]
    fn effects_bin_builds_without_panic() {
        if !effects_available() {
            eprintln!("skipping: base GStreamer plugins not available");
            return;
        }
        let bin = build_effects_bin(&AppState::default()).unwrap();
        assert!(bin.static_pad("sink").is_some());
        assert!(bin.static_pad("src").is_some());
    }

    #[test]
    fn oe_effects_registers_with_default_properties() {
        gst::init().unwrap();
        super::super::filters::register().unwrap();

        let effects = gst::ElementFactory::make("oe_effects").build().unwrap();
        assert!(!effects.property::<bool>("portrait-blur-enabled"));
        assert_eq!(effects.property::<u32>("portrait-blur-strength"), 50);
        assert!(!effects.property::<bool>("bg-replace-enabled"));
    }

    #[test]
    fn app_state_maps_to_elements() {
        gst::init().unwrap();
        super::super::filters::register().unwrap();
        let effects = gst::ElementFactory::make("oe_effects").build().unwrap();
        let mut app = AppState::default();

        apply_app_state_to_elements(&effects, &app);
        assert!(!effects.property::<bool>("portrait-blur-enabled"));
        assert!(!effects.property::<bool>("bg-replace-enabled"));

        app.effects.portrait_blur.enabled = true;
        app.effects.portrait_blur.strength = 75;
        app.effects.bg_replace.enabled = true;
        app.effects.bg_replace.background = "#102030".into();

        apply_app_state_to_elements(&effects, &app);
        assert!(effects.property::<bool>("portrait-blur-enabled"));
        assert_eq!(effects.property::<u32>("portrait-blur-strength"), 75);
        assert!(effects.property::<bool>("bg-replace-enabled"));
        assert_eq!(effects.property::<String>("bg-replace-path"), "#102030");
    }

    /// Master bypass turns every effect off whatever its own setting.
    #[test]
    fn bypass_forces_all_effects_off() {
        gst::init().unwrap();
        super::super::filters::register().unwrap();
        let effects = gst::ElementFactory::make("oe_effects").build().unwrap();
        let mut app = AppState::default();
        app.effects.portrait_blur.enabled = true;
        app.effects.bg_replace.enabled = true;
        app.bypass = true;

        apply_app_state_to_elements(&effects, &app);
        assert!(!effects.property::<bool>("portrait-blur-enabled"));
        assert!(!effects.property::<bool>("bg-replace-enabled"));

        app.bypass = false;
        apply_app_state_to_elements(&effects, &app);
        assert!(effects.property::<bool>("portrait-blur-enabled"));
        assert!(effects.property::<bool>("bg-replace-enabled"));
    }

    /// Real frames through the bin with blur on, to EOS.
    #[test]
    fn effects_bin_processes_frames() {
        if !effects_available() || gst::ElementFactory::find("videotestsrc").is_none() {
            eprintln!("skipping: GStreamer plugins not available");
            return;
        }
        let mut app = AppState::default();
        app.effects.portrait_blur.enabled = true;
        app.effects.portrait_blur.strength = 70;

        let pipeline = gst::Pipeline::new();
        let src = gst::ElementFactory::make("videotestsrc")
            .property("num-buffers", 6i32)
            .build()
            .unwrap();
        let caps = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("width", 320i32)
                    .field("height", 240i32)
                    .build(),
            )
            .build()
            .unwrap();
        let bin = build_effects_bin(&app).unwrap();
        let sink = gst::ElementFactory::make("fakesink").build().unwrap();
        pipeline
            .add_many([&src, &caps, bin.upcast_ref(), &sink])
            .unwrap();
        gst::Element::link_many([&src, &caps, bin.upcast_ref(), &sink]).unwrap();

        pipeline.set_state(gst::State::Playing).unwrap();
        let bus = pipeline.bus().unwrap();
        let mut saw_eos = false;
        for msg in bus.iter_timed(gst::ClockTime::from_seconds(15)) {
            match msg.view() {
                gst::MessageView::Eos(_) => {
                    saw_eos = true;
                    break;
                }
                gst::MessageView::Error(err) => {
                    pipeline.set_state(gst::State::Null).unwrap();
                    panic!("pipeline error: {} ({:?})", err.error(), err.debug());
                }
                _ => {}
            }
        }
        pipeline.set_state(gst::State::Null).unwrap();
        oe_core::inference::engine::wait_for_loads(std::time::Duration::from_secs(30));
        assert!(saw_eos, "pipeline did not reach EOS within timeout");
    }

    #[test]
    fn effects_bin_hot_swaps_provider_during_streaming() {
        if !effects_available() || gst::ElementFactory::find("videotestsrc").is_none() {
            eprintln!("skipping: GStreamer plugins not available");
            return;
        }
        let mut app = AppState::default();
        app.effects.portrait_blur.enabled = true;

        let pipeline = gst::Pipeline::new();
        let src = gst::ElementFactory::make("videotestsrc")
            .property("num-buffers", 20i32)
            .build()
            .unwrap();
        let caps = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("width", 320i32)
                    .field("height", 240i32)
                    .build(),
            )
            .build()
            .unwrap();
        let bin = build_effects_bin(&app).unwrap();
        let sink = gst::ElementFactory::make("fakesink").build().unwrap();
        pipeline
            .add_many([&src, &caps, bin.upcast_ref(), &sink])
            .unwrap();
        gst::Element::link_many([&src, &caps, bin.upcast_ref(), &sink]).unwrap();

        pipeline.set_state(gst::State::Playing).unwrap();

        let effects = bin.by_name("oe_effects").unwrap();
        let gen0: u64 = effects.property("inference-generation");
        assert_eq!(gen0, 0);

        effects.set_property("inference-provider", "cpu");
        let gen1: u64 = effects.property("inference-generation");
        assert_eq!(gen1, 1);

        effects.set_property("inference-provider", "auto");
        let gen2: u64 = effects.property("inference-generation");
        assert_eq!(gen2, 2);

        let bus = pipeline.bus().unwrap();
        let mut saw_eos = false;
        for msg in bus.iter_timed(gst::ClockTime::from_seconds(15)) {
            match msg.view() {
                gst::MessageView::Eos(_) => {
                    saw_eos = true;
                    break;
                }
                gst::MessageView::Error(err) => {
                    pipeline.set_state(gst::State::Null).unwrap();
                    panic!(
                        "pipeline error during hot swap: {} ({:?})",
                        err.error(),
                        err.debug()
                    );
                }
                _ => {}
            }
        }
        pipeline.set_state(gst::State::Null).unwrap();
        oe_core::inference::engine::wait_for_loads(std::time::Duration::from_secs(30));
        assert!(
            saw_eos,
            "pipeline did not reach EOS within timeout during hot swap"
        );
    }
}
