use shared::{
    config::AppState,
    dbus::{
        VariantMap, bool_value, str_value, u32_value, value_as_string, value_as_u32,
    },
};
use zvariant::OwnedValue;

use crate::pipeline::{PipelineEvent, probe::PIPEWIRE_NODE_NAME};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonStatus {
    Stopped,
    Starting,
    Running,
    #[allow(dead_code)]
    Idle,
    Error,
}

impl DaemonStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Idle => "idle",
            Self::Error => "error",
        }
    }

    pub fn can_start(self) -> bool {
        matches!(self, Self::Stopped | Self::Idle | Self::Error)
    }

    pub fn can_stop(self) -> bool {
        matches!(
            self,
            Self::Starting | Self::Running | Self::Idle | Self::Error
        )
    }
}

/// What the D-Bus side has to announce after a pipeline event was applied.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Announcements {
    /// The new status, only when it differs from the one before the event.
    pub status: Option<DaemonStatus>,
    /// The active provider and its detail, on every inference change.
    pub inference: Option<(String, Option<String>)>,
}

#[derive(Debug, Clone)]
pub struct DaemonState {
    pub status: DaemonStatus,
    pub app: AppState,
    pub active_camera: String,
    pub virtual_camera_name: String,
    pub output_sink: String,
    pub virtual_camera_verified: Option<bool>,
    pub last_error: Option<String>,
    pub models_ready: bool,
    pub inference_active: String,
    pub inference_detail: Option<String>,
    /// Where `save_config` writes; `None` is the XDG default. Tests point it at a temp dir.
    pub config_path: Option<std::path::PathBuf>,
}

impl DaemonState {
    pub fn new(app: AppState, models_ready: bool) -> Self {
        let active_camera = app.camera.selected.clone();
        let mut state = Self {
            status: DaemonStatus::Stopped,
            app,
            active_camera,
            virtual_camera_name: PIPEWIRE_NODE_NAME.into(),
            output_sink: "none".into(),
            virtual_camera_verified: None,
            last_error: None,
            models_ready,
            inference_active: "cpu".into(),
            inference_detail: None,
            config_path: None,
        };
        state.sync_inference_from_config();
        state
    }

    pub fn save_config(&self) -> Result<(), shared::error::ConfigError> {
        match &self.config_path {
            Some(path) => self.app.save_to(path.clone()),
            None => self.app.save(),
        }
    }

    pub fn sync_inference_from_config(&mut self) -> (String, Option<String>) {
        let (active, detail) =
            oe_core::inference::predicted_active(&self.requested_inference_provider());
        self.inference_active = active.into();
        self.inference_detail = detail;
        (self.inference_active.clone(), self.inference_detail.clone())
    }

    pub fn requested_inference_provider(&self) -> String {
        oe_core::inference::effective_ep(self.app.inference.provider.as_str())
    }

    /// Folds one pipeline event into the state and says what changed for listeners.
    pub fn apply_pipeline_event(&mut self, event: PipelineEvent) -> Announcements {
        let status_before = self.status;
        let mut announcements = Announcements::default();
        match event {
            PipelineEvent::Advertised { sink } => {
                self.status = DaemonStatus::Idle;
                self.output_sink = sink;
                self.last_error = None;
            }
            PipelineEvent::Started { sink } => {
                self.status = DaemonStatus::Running;
                self.output_sink = sink;
                self.last_error = None;
            }
            PipelineEvent::Idle => self.status = DaemonStatus::Idle,
            PipelineEvent::Stopped => {
                self.status = DaemonStatus::Stopped;
                self.virtual_camera_verified = None;
            }
            PipelineEvent::Error(error) => {
                self.status = DaemonStatus::Error;
                self.last_error = Some(error);
            }
            PipelineEvent::VirtualCameraVerified { node_name, found } => {
                self.virtual_camera_name = node_name;
                self.virtual_camera_verified = Some(found);
            }
            PipelineEvent::InferenceChanged { active, detail } => {
                self.inference_active = active.clone();
                self.inference_detail = detail.clone();
                announcements.inference = Some((active, detail));
            }
        }
        if self.status != status_before {
            announcements.status = Some(self.status);
        }
        announcements
    }

    pub fn inference_degraded(&self) -> bool {
        oe_core::inference::degraded(&self.requested_inference_provider(), &self.inference_active)
    }

    pub fn capabilities(&self) -> VariantMap {
        let mut values = VariantMap::new();
        values.insert("models_ready".into(), bool_value(self.models_ready));
        values.insert("output_sink".into(), str_value(&self.output_sink));
        values.insert(
            "virtual_camera".into(),
            str_value(&self.virtual_camera_name),
        );
        if let Some(error) = &self.last_error {
            values.insert("error".into(), str_value(error));
        }

        values.insert(
            "inference_requested".into(),
            str_value(self.requested_inference_provider()),
        );
        values.insert("inference_active".into(), str_value(&self.inference_active));
        values.insert(
            "inference_degraded".into(),
            bool_value(self.inference_degraded()),
        );
        values.insert(
            "inference_available".into(),
            shared::dbus::str_array_value(&oe_core::inference::available_providers()),
        );
        if let Some(ref detail) = self.inference_detail {
            values.insert("inference_detail".into(), str_value(detail));
        }
        values
    }

    pub fn virtual_camera_info(&self) -> VariantMap {
        let mut values = VariantMap::new();
        values.insert("node_name".into(), str_value(&self.virtual_camera_name));
        values.insert(
            "description".into(),
            str_value("Open Webcam Studio Virtual Camera"),
        );
        values.insert("sink".into(), str_value(&self.output_sink));
        if self.output_sink.starts_with("pipewire:") {
            values.insert("media.class".into(), str_value("Video/Source"));
        }
        if let Some(verified) = self.virtual_camera_verified {
            values.insert("verified".into(), bool_value(verified));
        }
        values
    }

    pub fn effect_params(&self, id: &str) -> Option<VariantMap> {
        let effects = &self.app.effects;
        let params: Vec<(&str, OwnedValue)> = match id {
            "portrait_blur" => vec![
                ("enabled", bool_value(effects.portrait_blur.enabled)),
                (
                    "strength",
                    u32_value(u32::from(effects.portrait_blur.strength)),
                ),
            ],
            "bg_replace" => vec![
                ("enabled", bool_value(effects.bg_replace.enabled)),
                ("background", str_value(&effects.bg_replace.background)),
            ],
            _ => return None,
        };
        Some(
            params
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value))
                .collect(),
        )
    }

    pub fn all_effect_state(&self) -> VariantMap {
        let mut values = VariantMap::new();
        values.insert("bypass".into(), bool_value(self.app.bypass));
        for id in shared::dbus::EFFECT_IDS {
            if let Some(params) = self.effect_params(id) {
                for (key, value) in params {
                    values.insert(format!("{id}.{key}"), value);
                }
            }
        }
        values
    }

    pub fn bypass(&self) -> bool {
        self.app.bypass
    }

    pub fn set_bypass(&mut self, on: bool) {
        self.app.bypass = on;
    }

    pub fn set_enabled(&mut self, id: &str, on: bool) -> bool {
        match id {
            "portrait_blur" => self.app.effects.portrait_blur.enabled = on,
            "bg_replace" => self.app.effects.bg_replace.enabled = on,
            _ => return false,
        }
        true
    }

    /// False for an unknown `id.key` or a value of the wrong type; out-of-range numbers are
    /// clamped (pinned by `tests::set_param_clamps_out_of_range_values`).
    pub fn set_param(&mut self, id: &str, key: &str, value: &OwnedValue) -> bool {
        let effects = &mut self.app.effects;
        match (id, key) {
            ("portrait_blur", "strength") => {
                store(&mut effects.portrait_blur.strength, percent(value))
            }
            ("bg_replace", "background") => {
                store(&mut effects.bg_replace.background, value_as_string(value))
            }
            _ => false,
        }
    }
}

const MAX_PERCENT: u32 = 100;

/// Overwrites `slot` when the D-Bus value had the expected type; says whether it did.
fn store<T>(slot: &mut T, parsed: Option<T>) -> bool {
    match parsed {
        Some(parsed) => {
            *slot = parsed;
            true
        }
        None => false,
    }
}

fn percent(value: &OwnedValue) -> Option<u8> {
    value_as_u32(value).map(|percent| percent.min(MAX_PERCENT) as u8)
}

#[cfg(test)]
mod tests {
    use shared::dbus::{
        EFFECT_IDS, bool_value, i32_value, str_value, u32_value, value_as_bool, value_as_i32,
        value_as_string, value_as_u32,
    };

    use super::{Announcements, DaemonState, DaemonStatus};
    use crate::pipeline::PipelineEvent;

    fn default_state() -> DaemonState {
        DaemonState::new(shared::config::AppState::default(), false)
    }

    #[test]
    fn a_started_pipeline_is_running_and_clears_the_last_error() {
        let mut state = default_state();
        state.apply_pipeline_event(PipelineEvent::Error("camera busy".into()));
        assert_eq!(state.last_error.as_deref(), Some("camera busy"));

        let announced = state.apply_pipeline_event(PipelineEvent::Started {
            sink: "pipewire".into(),
        });
        assert_eq!(announced.status, Some(DaemonStatus::Running));
        assert_eq!(state.status, DaemonStatus::Running);
        assert_eq!(state.output_sink, "pipewire");
        assert_eq!(state.last_error, None);
    }

    #[test]
    fn a_status_is_announced_only_when_it_changes() {
        let mut state = default_state();
        let first = state.apply_pipeline_event(PipelineEvent::Idle);
        assert_eq!(first.status, Some(DaemonStatus::Idle));
        let repeat = state.apply_pipeline_event(PipelineEvent::Idle);
        assert_eq!(repeat, Announcements::default());
        let advertised = state.apply_pipeline_event(PipelineEvent::Advertised {
            sink: "pipewire".into(),
        });
        assert_eq!(advertised.status, None);
    }

    #[test]
    fn stopping_forgets_whether_the_virtual_camera_was_verified() {
        let mut state = default_state();
        let verified = state.apply_pipeline_event(PipelineEvent::VirtualCameraVerified {
            node_name: "node".into(),
            found: true,
        });
        assert_eq!(verified, Announcements::default());
        assert_eq!(state.virtual_camera_name, "node");
        assert_eq!(state.virtual_camera_verified, Some(true));

        state.apply_pipeline_event(PipelineEvent::Started {
            sink: "pipewire".into(),
        });
        let stopped = state.apply_pipeline_event(PipelineEvent::Stopped);
        assert_eq!(stopped.status, Some(DaemonStatus::Stopped));
        assert_eq!(state.virtual_camera_verified, None);
    }

    #[test]
    fn an_inference_change_is_announced_even_when_nothing_differs() {
        let mut state = default_state();
        let event = || PipelineEvent::InferenceChanged {
            active: "cpu".into(),
            detail: Some("no NPU".into()),
        };
        let expected = Announcements {
            status: None,
            inference: Some(("cpu".into(), Some("no NPU".into()))),
        };
        assert_eq!(state.apply_pipeline_event(event()), expected);
        assert_eq!(state.apply_pipeline_event(event()), expected);
        assert_eq!(state.inference_active, "cpu");
        assert_eq!(state.inference_detail.as_deref(), Some("no NPU"));
    }

    #[test]
    fn state_transition_guards_match_prd() {
        assert!(DaemonStatus::Stopped.can_start());
        assert!(DaemonStatus::Idle.can_start());
        assert!(DaemonStatus::Error.can_start());
        assert!(!DaemonStatus::Running.can_start());

        assert!(DaemonStatus::Running.can_stop());
        assert!(DaemonStatus::Idle.can_stop());
        assert!(!DaemonStatus::Stopped.can_stop());
    }

    #[test]
    fn bypass_round_trips_through_state_and_all_state() {
        let mut state = DaemonState::new(shared::config::AppState::default(), false);
        assert!(!state.bypass());
        assert_eq!(
            state
                .all_effect_state()
                .get("bypass")
                .and_then(value_as_bool),
            Some(false)
        );

        state.set_bypass(true);
        assert!(state.bypass());
        assert_eq!(
            state
                .all_effect_state()
                .get("bypass")
                .and_then(value_as_bool),
            Some(true)
        );
    }

    #[test]
    fn capabilities_report_inference_engine_state() {
        let state = DaemonState::new(shared::config::AppState::default(), true);
        let caps = state.capabilities();
        assert_eq!(caps.get("models_ready").and_then(value_as_bool), Some(true));

        let req = caps.get("inference_requested").and_then(value_as_string);
        assert_eq!(req.as_deref(), Some("auto"));

        let act = caps.get("inference_active").and_then(value_as_string);
        assert!(matches!(act.as_deref(), Some("cpu") | Some("npu")));

        let avail = caps
            .get("inference_available")
            .and_then(shared::dbus::value_as_str_array);
        assert!(avail.is_some());
        let avail = avail.unwrap();
        assert!(avail.contains(&"cpu".to_string()));
        assert!(
            caps.get("inference_degraded")
                .and_then(value_as_bool)
                .is_some()
        );
    }

    #[test]
    fn sync_inference_from_config_updates_state() {
        let mut state = DaemonState::new(shared::config::AppState::default(), true);
        state.app.inference.provider = shared::config::InferenceProvider::Cpu;
        let (active, detail) = state.sync_inference_from_config();
        assert_eq!(active, "cpu");
        assert_eq!(detail, None);

        let caps = state.capabilities();
        assert_eq!(
            caps.get("inference_requested")
                .and_then(value_as_string)
                .as_deref(),
            Some("cpu")
        );
        assert_eq!(
            caps.get("inference_active")
                .and_then(value_as_string)
                .as_deref(),
            Some("cpu")
        );
        assert!(!caps.contains_key("inference_detail"));
        assert_eq!(
            caps.get("inference_degraded").and_then(value_as_bool),
            Some(false),
            "an explicit cpu is never degraded"
        );
    }

    #[test]
    fn status_strings_are_stable() {
        let all = [
            (DaemonStatus::Stopped, "stopped"),
            (DaemonStatus::Starting, "starting"),
            (DaemonStatus::Running, "running"),
            (DaemonStatus::Idle, "idle"),
            (DaemonStatus::Error, "error"),
        ];
        for (status, s) in all {
            assert_eq!(status.as_str(), s);
        }
        assert!(!DaemonStatus::Starting.can_start());
        assert!(DaemonStatus::Starting.can_stop());
        assert!(DaemonStatus::Error.can_stop());
    }

    #[test]
    fn every_effect_has_params_and_toggles() {
        let mut state = default_state();
        for id in EFFECT_IDS {
            assert!(state.set_enabled(id, true), "{id}");
            let params = state.effect_params(id).expect(id);
            assert_eq!(params.get("enabled").and_then(value_as_bool), Some(true));

            assert!(state.set_enabled(id, false), "{id}");
            let params = state.effect_params(id).expect(id);
            assert_eq!(params.get("enabled").and_then(value_as_bool), Some(false));
        }
    }

    #[test]
    fn unknown_effects_are_rejected() {
        let mut state = default_state();
        assert!(!state.set_enabled("sparkles", true));
        assert!(state.effect_params("sparkles").is_none());
        assert!(!state.set_param("sparkles", "enabled", &bool_value(true)));
        assert!(!state.set_param("portrait_blur", "radius", &u32_value(5)));
    }

    #[test]
    fn every_reported_param_is_settable() {
        let mut state = default_state();
        for id in EFFECT_IDS {
            let params = state.effect_params(id).unwrap();
            for (key, value) in params {
                if key == "enabled" {
                    continue;
                }
                assert!(state.set_param(id, &key, &value), "{id}.{key}");
            }
        }
    }

    #[test]
    fn set_param_rejects_wrong_types() {
        let mut state = default_state();
        assert!(!state.set_param("portrait_blur", "strength", &bool_value(true)));
        assert!(!state.set_param("bg_replace", "background", &bool_value(false)));
    }

    #[test]
    fn set_param_clamps_out_of_range_values() {
        let mut state = default_state();
        assert!(state.set_param("portrait_blur", "strength", &u32_value(250)));

        let pb = state.effect_params("portrait_blur").unwrap();
        assert_eq!(pb.get("strength").and_then(value_as_u32), Some(100));
    }

    #[test]
    fn string_params_round_trip() {
        let mut state = default_state();
        assert!(state.set_param("bg_replace", "background", &str_value("#00ff00")));

        let bg = state.effect_params("bg_replace").unwrap();
        assert_eq!(
            bg.get("background").and_then(value_as_string).as_deref(),
            Some("#00ff00")
        );
    }

    #[test]
    fn all_effect_state_prefixes_keys_with_effect_id() {
        let state = default_state();
        let all = state.all_effect_state();
        let expected: usize = EFFECT_IDS
            .iter()
            .map(|id| state.effect_params(id).unwrap().len())
            .sum();
        assert_eq!(all.len(), expected + 1, "every param plus bypass");
        for id in EFFECT_IDS {
            assert!(all.contains_key(&format!("{id}.enabled")), "{id}");
        }
    }

    #[test]
    fn virtual_camera_info_reflects_sink() {
        let mut state = default_state();
        let info = state.virtual_camera_info();
        assert_eq!(
            info.get("sink").and_then(value_as_string).as_deref(),
            Some("none")
        );
        assert!(!info.contains_key("media.class"));
        assert!(!info.contains_key("verified"));

        state.output_sink = "pipewire:open-webcam-studio".into();
        state.virtual_camera_verified = Some(true);
        let info = state.virtual_camera_info();
        assert_eq!(
            info.get("media.class").and_then(value_as_string).as_deref(),
            Some("Video/Source")
        );
        assert_eq!(info.get("verified").and_then(value_as_bool), Some(true));
    }

    #[test]
    fn capabilities_surface_last_error() {
        let mut state = default_state();
        assert!(!state.capabilities().contains_key("error"));
        state.last_error = Some("camera busy".into());
        assert_eq!(
            state
                .capabilities()
                .get("error")
                .and_then(value_as_string)
                .as_deref(),
            Some("camera busy")
        );
    }

    #[test]
    fn new_state_starts_on_the_configured_camera() {
        let mut app = shared::config::AppState::default();
        app.camera.selected = "/dev/video2".into();
        let state = DaemonState::new(app, false);
        assert_eq!(state.active_camera, "/dev/video2");
        assert_eq!(state.status, DaemonStatus::Stopped);
    }
}
