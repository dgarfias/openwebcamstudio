pub const DEFAULT_STRENGTH: u32 = 50;

#[derive(Debug, Clone)]
pub struct Settings {
    pub blur_enabled: bool,
    pub blur_strength: u32,
    pub bg_enabled: bool,
    pub bg_path: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            blur_enabled: false,
            blur_strength: DEFAULT_STRENGTH,
            bg_enabled: false,
            bg_path: String::new(),
        }
    }
}

impl Settings {
    /// Whether any effect does real work; otherwise the element is passthrough.
    pub fn active(&self) -> bool {
        self.blur_enabled || self.bg_enabled
    }

    /// Whether the blur/bg-replace composite step should run.
    pub fn needs_composite(&self) -> bool {
        self.blur_enabled || self.bg_enabled
    }

    /// Whether any effect needs the person mask.
    pub fn needs_mask(&self) -> bool {
        self.blur_enabled || self.bg_enabled
    }
}
