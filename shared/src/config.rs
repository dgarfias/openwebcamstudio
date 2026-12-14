use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::error::ConfigError;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AppState {
    /// Bypass every effect, keeping their own `enabled` flags for when it's off.
    #[serde(default)]
    pub bypass: bool,
    #[serde(default)]
    pub inference: InferenceConfig,
    #[serde(default)]
    pub effects: EffectsConfig,
    #[serde(default)]
    pub camera: CameraConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum InferenceProvider {
    #[default]
    Auto,
    Cpu,
    Npu,
}

impl InferenceProvider {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Cpu => "cpu",
            Self::Npu => "npu",
        }
    }
}

impl std::fmt::Display for InferenceProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl std::str::FromStr for InferenceProvider {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "cpu" => Ok(Self::Cpu),
            "npu" => Ok(Self::Npu),
            other => {
                anyhow::bail!("unknown inference provider '{other}': expected auto, cpu, or npu")
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct InferenceConfig {
    #[serde(default)]
    pub provider: InferenceProvider,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EffectsConfig {
    #[serde(default)]
    pub portrait_blur: PortraitBlurState,
    #[serde(default)]
    pub bg_replace: BgReplaceState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortraitBlurState {
    pub enabled: bool,
    /// 0–100
    pub strength: u8,
}
impl Default for PortraitBlurState {
    fn default() -> Self {
        Self {
            enabled: false,
            strength: 50,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BgReplaceState {
    pub enabled: bool,
    /// path to image, or "" for none
    pub background: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CameraConfig {
    /// PipeWire node ID or /dev/videoN path; empty = auto-select
    pub selected: String,
}

impl AppState {
    pub fn config_path() -> Result<PathBuf, ConfigError> {
        Self::config_path_from(dirs::config_dir())
    }

    pub fn config_path_from(config_dir: Option<PathBuf>) -> Result<PathBuf, ConfigError> {
        config_dir
            .map(|d| d.join("open-webcam-studio/state.toml"))
            .ok_or(ConfigError::NoConfigDir)
    }

    pub fn load_or_default() -> Result<Self, ConfigError> {
        let path = Self::config_path()?;
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(&path)?;
        let state: Self = toml::from_str(&text)?;
        Ok(state)
    }

    pub fn load_or_default_from(path: PathBuf) -> Result<Self, ConfigError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(&path)?;
        let state: Self = toml::from_str(&text)?;
        Ok(state)
    }

    /// Like [`Self::load_or_default`], but a file that doesn't parse is moved
    /// aside and defaults are returned with the path it was moved to.
    pub fn load_or_recover() -> Result<(Self, Option<PathBuf>), ConfigError> {
        Self::load_or_recover_from(Self::config_path()?)
    }

    pub fn load_or_recover_from(path: PathBuf) -> Result<(Self, Option<PathBuf>), ConfigError> {
        match Self::load_or_default_from(path.clone()) {
            Ok(state) => Ok((state, None)),
            Err(ConfigError::Parse(_)) => {
                // The daemon saves on its first change, which would replace the user's file with defaults.
                let secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                let mut bad = path.clone().into_os_string();
                bad.push(format!(".bad-{secs}"));
                let bad = PathBuf::from(bad);
                std::fs::rename(&path, &bad)?;
                Ok((Self::default(), Some(bad)))
            }
            Err(err) => Err(err),
        }
    }

    pub fn save(&self) -> Result<(), ConfigError> {
        let path = Self::config_path()?;
        self.save_to(path)
    }

    pub fn save_to(&self, path: PathBuf) -> Result<(), ConfigError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = toml::to_string_pretty(self)?;
        write_atomic(&path, text.as_bytes())?;
        Ok(())
    }
}

/// Write via a synced temp file and rename, so a crash or full disk leaves
/// either the old file or the new one, never a truncated one.
fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let res = std::fs::File::create(&tmp)
        .and_then(|mut f| {
            f.write_all(bytes)?;
            f.sync_all()
        })
        .and_then(|()| std::fs::rename(&tmp, path));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_TOML: &str = r##"
[effects.portrait_blur]
enabled = false
strength = 75

[effects.bg_replace]
enabled = true
background = "#102030"

[camera]
selected = ""
"##;

    #[test]
    fn toml_round_trip() {
        let state: AppState = toml::from_str(SAMPLE_TOML).expect("parse failed");
        assert!(state.effects.bg_replace.enabled);
        assert_eq!(state.effects.bg_replace.background, "#102030");
        assert_eq!(state.effects.portrait_blur.strength, 75);

        let serialized = toml::to_string_pretty(&state).expect("serialize failed");
        let reparsed: AppState = toml::from_str(&serialized).expect("re-parse failed");
        assert_eq!(reparsed.effects.bg_replace.background, "#102030");
        assert_eq!(reparsed.effects.portrait_blur.strength, 75);
    }

    #[test]
    fn missing_file_returns_default() {
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        let state = AppState::load_or_default_from(tmp.path().join("missing/state.toml")).unwrap();
        assert!(!state.effects.bg_replace.enabled);
        assert_eq!(state.effects.portrait_blur.strength, 50);
    }

    #[test]
    fn save_creates_parent_dirs() {
        use tempfile::TempDir;
        let tmp = TempDir::new().unwrap();
        let config_path = tmp.path().join("open-webcam-studio/state.toml");

        let state = AppState::default();
        state.save_to(config_path.clone()).unwrap();

        assert!(config_path.exists());
        let loaded: AppState =
            toml::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        assert!(!loaded.effects.bg_replace.enabled);
    }

    #[test]
    fn save_replaces_existing_file_and_leaves_no_temp() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("state.toml");
        std::fs::write(
            &path,
            "garbage that is longer than the new file ".repeat(100),
        )
        .unwrap();

        let mut state = AppState::default();
        state.effects.portrait_blur.strength = 77;
        state.save_to(path.clone()).unwrap();

        let loaded = AppState::load_or_default_from(path.clone()).unwrap();
        assert_eq!(loaded.effects.portrait_blur.strength, 77);
        assert!(!tmp.path().join("state.toml.tmp").exists());
    }

    #[test]
    fn failed_save_keeps_the_old_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("state.toml");
        let mut old = AppState::default();
        old.effects.portrait_blur.strength = 90;
        old.save_to(path.clone()).unwrap();
        let before = std::fs::read(&path).unwrap();

        // A directory where the temp file goes makes the write fail before the rename.
        std::fs::create_dir(tmp.path().join("state.toml.tmp")).unwrap();
        assert!(AppState::default().save_to(path.clone()).is_err());

        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    fn mode(path: &std::path::Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn a_saved_file_has_the_mode_of_a_plainly_created_one() {
        let tmp = tempfile::TempDir::new().unwrap();
        let plain = tmp.path().join("plain");
        std::fs::write(&plain, "").unwrap();
        let path = tmp.path().join("state.toml");

        AppState::default().save_to(path.clone()).unwrap();

        assert_eq!(mode(&path), mode(&plain));
    }

    #[test]
    fn a_save_does_not_keep_the_replaced_files_mode() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let plain = tmp.path().join("plain");
        std::fs::write(&plain, "").unwrap();
        let path = tmp.path().join("state.toml");
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        AppState::default().save_to(path.clone()).unwrap();

        assert_eq!(mode(&path), mode(&plain));
    }

    #[test]
    fn a_save_renames_over_the_old_file_and_never_writes_into_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("state.toml");
        std::fs::write(&path, "old").unwrap();
        let old_inode = tmp.path().join("hard-link");
        std::fs::hard_link(&path, &old_inode).unwrap();

        AppState::default().save_to(path.clone()).unwrap();

        assert_eq!(std::fs::read_to_string(&old_inode).unwrap(), "old");
        assert_ne!(std::fs::read_to_string(&path).unwrap(), "old");
    }

    #[test]
    fn a_save_goes_through_a_temp_file_left_by_a_crashed_one() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("state.toml");
        std::fs::write(tmp.path().join("state.toml.tmp"), "half a fi").unwrap();

        AppState::default().save_to(path.clone()).unwrap();

        let left: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["state.toml"]);
    }

    #[test]
    fn a_save_that_cannot_rename_removes_its_temp_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("state.toml");
        std::fs::create_dir(&path).unwrap();

        assert!(AppState::default().save_to(path.clone()).is_err());

        let left: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["state.toml"]);
    }

    #[test]
    fn truncated_config_is_a_parse_error() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("state.toml");
        std::fs::write(&path, "[effects.portrait_blur]\nenabled = tr").unwrap();
        assert!(matches!(
            AppState::load_or_default_from(path),
            Err(ConfigError::Parse(_))
        ));
    }

    #[test]
    fn unparseable_config_is_moved_aside_not_lost() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("state.toml");
        let bytes = b"[effects.portrait_blur]\nstrength = \"lots\"\n";
        std::fs::write(&path, bytes).unwrap();

        let (state, bad) = AppState::load_or_recover_from(path.clone()).unwrap();
        assert_eq!(state.effects.portrait_blur.strength, 50);
        let bad = bad.expect("bad file path");
        assert!(
            bad.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("state.toml.bad-")
        );
        assert_eq!(std::fs::read(&bad).unwrap(), bytes);
        assert!(!path.exists());

        // The daemon's next save must not touch the moved-aside copy.
        state.save_to(path.clone()).unwrap();
        assert_eq!(std::fs::read(&bad).unwrap(), bytes);
    }

    #[test]
    fn recover_passes_good_and_missing_files_through() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("state.toml");
        let (state, bad) = AppState::load_or_recover_from(path.clone()).unwrap();
        assert!(bad.is_none());
        assert!(!state.bypass);

        std::fs::write(&path, SAMPLE_TOML).unwrap();
        let (state, bad) = AppState::load_or_recover_from(path.clone()).unwrap();
        assert!(bad.is_none());
        assert_eq!(state.effects.portrait_blur.strength, 75);
        assert!(path.exists());
    }

    #[test]
    fn unknown_keys_from_a_newer_version_still_load() {
        let text =
            format!("{SAMPLE_TOML}\nfuture_key = 1\n[effects.future_effect]\nenabled = true\n");
        let state: AppState = toml::from_str(&text).expect("unknown keys must not fail the load");
        assert_eq!(state.effects.portrait_blur.strength, 75);
    }

    #[test]
    fn bypass_defaults_off_and_round_trips() {
        let state = AppState::default();
        assert!(!state.bypass);

        let mut on = AppState {
            bypass: true,
            ..Default::default()
        };
        on.effects.portrait_blur.enabled = true;
        let text = toml::to_string_pretty(&on).unwrap();
        let reparsed: AppState = toml::from_str(&text).unwrap();
        assert!(reparsed.bypass);
        assert!(reparsed.effects.portrait_blur.enabled);
    }

    #[test]
    fn partial_toml_fills_defaults() {
        let partial = r#"
[effects.portrait_blur]
enabled = true
strength = 90
"#;
        let state: AppState = toml::from_str(partial).expect("parse failed");
        assert!(state.effects.portrait_blur.enabled);
        assert_eq!(state.effects.portrait_blur.strength, 90);
        assert!(!state.effects.bg_replace.enabled);
    }

    #[test]
    fn config_round_trip_with_and_without_inference() {
        let without_inf = r#"
bypass = false
[effects.portrait_blur]
enabled = true
strength = 50
"#;
        let loaded: AppState = toml::from_str(without_inf).expect("parse without inference table");
        assert_eq!(loaded.inference.provider, InferenceProvider::Auto);

        let with_inf = r#"
[inference]
provider = "npu"
"#;
        let loaded_npu: AppState = toml::from_str(with_inf).expect("parse with inference table");
        assert_eq!(loaded_npu.inference.provider, InferenceProvider::Npu);

        let text = toml::to_string_pretty(&loaded_npu).expect("serialize");
        let reparsed: AppState = toml::from_str(&text).expect("reparse");
        assert_eq!(reparsed.inference.provider, InferenceProvider::Npu);
    }

    #[test]
    fn provider_string_parse_and_unknown_rejected() {
        use std::str::FromStr;
        assert_eq!(
            InferenceProvider::from_str("auto").unwrap(),
            InferenceProvider::Auto
        );
        assert_eq!(
            InferenceProvider::from_str("cpu").unwrap(),
            InferenceProvider::Cpu
        );
        assert_eq!(
            InferenceProvider::from_str("npu").unwrap(),
            InferenceProvider::Npu
        );
        assert_eq!(
            InferenceProvider::from_str("  NPU  ").unwrap(),
            InferenceProvider::Npu
        );
        assert!(InferenceProvider::from_str("unknown").is_err());
        assert!(InferenceProvider::from_str("gpu").is_err());
    }
}
