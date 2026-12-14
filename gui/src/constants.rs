//! Static lookup tables shared across the effect cards: app id, toggle-group
//! option lists and built-in presets.

pub const APP_ID: &str = "io.github.dgarfias.openwebcamstudio";

/// The virtual camera's PipeWire node name, which the preview targets. Must
/// match the daemon's `PIPEWIRE_NODE_NAME`.
pub const VCAM_NODE_NAME: &str = "open-webcam-studio";

/// Background card modes, mapped onto the `portrait_blur` / `bg_replace`
/// enable flags. The card's switch is "off".
pub const BG_BLUR: &str = "blur";
pub const BG_REPLACE: &str = "replace";
pub const BG_MODES: &[(&str, &str)] = &[(BG_BLUR, "Blur"), (BG_REPLACE, "Replace")];

/// Blur strength buckets: toggle name (the stored `portrait_blur.strength`
/// value as a string) and display label.
pub const BLUR_LEVELS: &[(&str, &str)] = &[("33", "Low"), ("66", "Medium"), ("100", "High")];

/// Built-in solid-color backgrounds (label, `#RRGGBB`).
pub const BG_PRESETS: &[(&str, &str)] = &[
    ("Charcoal", "#1e1e2e"),
    ("Slate", "#2e3440"),
    ("Deep Blue", "#1b3a5b"),
    ("Forest", "#1f3d2b"),
    ("Plum", "#3b2e4a"),
    ("Warm Gray", "#3a3a3a"),
];

/// A built-in image background. `bg_replace.background` stores a path, so
/// `pages::background::ensure_preset_images` writes it to the data dir first.
pub struct BuiltinImage {
    pub label: &'static str,
    /// File name in the data dir.
    pub file: &'static str,
    pub bytes: &'static [u8],
}

pub const BG_IMAGE_PRESETS: &[BuiltinImage] = &[
    BuiltinImage {
        label: "Modern Living Room",
        file: "modern-living-room.jpg",
        bytes: include_bytes!("../data/backgrounds/modern-living-room.jpg"),
    },
    BuiltinImage {
        label: "Serene Nature",
        file: "serene-nature.jpg",
        bytes: include_bytes!("../data/backgrounds/serene-nature.jpg"),
    },
    BuiltinImage {
        label: "Sunset Room",
        file: "sunset-room.jpg",
        bytes: include_bytes!("../data/backgrounds/sunset-room.jpg"),
    },
    BuiltinImage {
        label: "Wall of Books",
        file: "wall-of-books.jpg",
        bytes: include_bytes!("../data/backgrounds/wall-of-books.jpg"),
    },
];

/// A model listed in Preferences.
pub struct BundledModel {
    pub id: &'static str,
    pub name: &'static str,
    /// Pango markup.
    pub purpose: &'static str,
}

pub const BUNDLED_MODELS: &[BundledModel] = &[BundledModel {
    id: "selfie_segmentation",
    name: "Portrait Segmentation",
    purpose: "Portrait blur &amp; background replace",
}];
