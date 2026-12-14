use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::types::{Check, Status};

#[derive(Debug, Clone, Deserialize)]
pub struct ManifestToml {
    pub model: ModelHeader,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ModelHeader {
    pub id: String,
    pub variants: Vec<VariantHeader>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VariantHeader {
    pub name: String,
    pub file: String,
    pub sha256: String,
}

pub struct ModelDef {
    pub id: &'static str,
    pub name: &'static str,
    pub required: bool,
}

pub const KNOWN_MODELS: &[ModelDef] = &[ModelDef {
    id: "selfie_segmentation",
    name: "Portrait Segmentation",
    required: true,
}];

pub fn model_verdict(
    id: &str,
    name: &str,
    required: bool,
    manifest_found: bool,
    file_found: bool,
    sha_matches: Option<bool>,
    model_path: Option<&Path>,
) -> Check {
    let check_name = id.to_string();
    if !manifest_found {
        if required {
            return Check::new(
                "models",
                check_name,
                Status::Fail,
                format!("{name} ({id}): manifest.toml missing"),
                Some("run `scripts/fetch-models.sh`".into()),
            );
        } else {
            return Check::new(
                "models",
                check_name,
                Status::Info,
                format!("{name} ({id}): not installed (optional)"),
                None,
            );
        }
    }

    if !file_found {
        if required {
            return Check::new(
                "models",
                check_name,
                Status::Fail,
                format!("{name} ({id}): model file missing"),
                Some("run `scripts/fetch-models.sh`".into()),
            );
        } else {
            return Check::new(
                "models",
                check_name,
                Status::Info,
                format!("{name} ({id}): model file not installed (optional)"),
                None,
            );
        }
    }

    match sha_matches {
        Some(true) => {
            let path_str = model_path
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| id.to_string());
            Check::new(
                "models",
                check_name,
                Status::Ok,
                format!("{path_str} verified"),
                None,
            )
        }
        Some(false) => Check::new(
            "models",
            check_name,
            Status::Fail,
            format!("{name} ({id}): SHA256 checksum mismatch (corrupted or modified)"),
            Some("re-fetch model with `scripts/fetch-models.sh`".into()),
        ),
        None => Check::new(
            "models",
            check_name,
            Status::Warn,
            format!("{name} ({id}): model file exists but manifest has no sha256 checksum"),
            None,
        ),
    }
}

pub fn model_search_dirs(home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(h) = home {
        dirs.push(h.join(".local/share/open-webcam-studio/models"));
    }
    dirs.extend(system_model_dirs());
    dirs
}

/// Where a system-wide install puts the models: the running binary's prefix
/// (`sudo scripts/install.sh --prefix DIR` writes `DIR/share/...`), then the
/// usual prefixes. The daemon searches these after the per-user directory.
pub fn system_model_dirs() -> Vec<PathBuf> {
    let exe_prefix = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.parent()?.to_path_buf()));
    let mut dirs: Vec<PathBuf> = Vec::new();
    for prefix in exe_prefix
        .into_iter()
        .chain([PathBuf::from("/usr/local"), PathBuf::from("/usr")])
    {
        let dir = prefix.join("share/open-webcam-studio/models");
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

pub fn probe_model(
    search_dirs: &[PathBuf],
    id: &str,
) -> (bool, bool, Option<bool>, Option<PathBuf>) {
    for base in search_dirs {
        let model_dir = base.join(id);
        let manifest_path = model_dir.join("manifest.toml");
        if !manifest_path.exists() {
            continue;
        }

        let Ok(content) = std::fs::read_to_string(&manifest_path) else {
            return (true, false, None, None);
        };
        let Ok(manifest) = toml::from_str::<ManifestToml>(&content) else {
            return (true, false, None, None);
        };

        for variant in &manifest.model.variants {
            if !is_plain_file_name(&variant.file) {
                continue;
            }
            let file_path = model_dir.join(&variant.file);
            if file_path.exists() {
                let actual_sha = crate::checksum::sha256_hex(&file_path).ok();
                let matches = actual_sha.map(|s| s.eq_ignore_ascii_case(&variant.sha256));
                return (true, true, matches, Some(file_path));
            }
        }
        return (true, false, None, None);
    }
    (false, false, None, None)
}

/// A bare file name: `dir.join` replaces `dir` for an absolute path, and `..` walks out of it.
/// The daemon's manifest loader and `doctor` both use it, so they agree on which files count.
pub fn is_plain_file_name(file: &str) -> bool {
    let mut parts = Path::new(file).components();
    matches!(
        (parts.next(), parts.next()),
        (Some(std::path::Component::Normal(_)), None)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_file_name_rejects_traversal_and_separators() {
        assert!(is_plain_file_name("model.onnx"));
        assert!(!is_plain_file_name(""));
        assert!(!is_plain_file_name("."));
        assert!(!is_plain_file_name(".."));
        assert!(!is_plain_file_name("../secret.onnx"));
        assert!(!is_plain_file_name("sub/model.onnx"));
        assert!(!is_plain_file_name("/etc/passwd"));
    }

    #[test]
    fn system_model_dirs_cover_both_prefixes_once() {
        let dirs = system_model_dirs();
        for want in [
            "/usr/local/share/open-webcam-studio/models",
            "/usr/share/open-webcam-studio/models",
        ] {
            assert_eq!(
                dirs.iter()
                    .filter(|d| d.as_path() == Path::new(want))
                    .count(),
                1
            );
        }
    }

    #[test]
    fn test_model_verdict_verified() {
        let p = PathBuf::from("/models/selfie_segmentation/model.onnx");
        let c = model_verdict(
            "selfie_segmentation",
            "Selfie",
            true,
            true,
            true,
            Some(true),
            Some(&p),
        );
        assert_eq!(c.status, Status::Ok);
        assert!(c.detail.contains("verified"));
    }

    #[test]
    fn test_model_verdict_corrupted() {
        let c = model_verdict(
            "selfie_segmentation",
            "Selfie",
            true,
            true,
            true,
            Some(false),
            None,
        );
        assert_eq!(c.status, Status::Fail);
        assert!(c.detail.contains("checksum mismatch"));
        assert!(c.fix.is_some());
    }

    #[test]
    fn test_model_verdict_missing_required() {
        let c = model_verdict("yunet", "YuNet", true, false, false, None, None);
        assert_eq!(c.status, Status::Fail);
        assert!(c.fix.is_some());
    }

    #[test]
    fn test_model_verdict_missing_optional() {
        let c = model_verdict("iat_lowlight", "IAT", false, false, false, None, None);
        assert_eq!(c.status, Status::Info);
    }
}
