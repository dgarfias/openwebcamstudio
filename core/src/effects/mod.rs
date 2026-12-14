//! ML-driven background effects (background replace and portrait blur), run
//! over tight RGBA or native NV12 frames in system memory.

mod blur;
pub mod composite;
mod mask;
mod resample;
pub mod settings;

pub use settings::Settings;

use crate::inference::engine::Engine;
use blur::BlurScratch;
use composite::Background;
use mask::PersonMask;

/// Per-stream effect state: settings, the model engine, and everything
/// carried from one frame to the next.
#[derive(Default)]
pub struct Effects {
    pub settings: Settings,
    pub engine: Engine,
    frame: u64,
    mask: PersonMask,
    blur: BlurScratch,
    bg: Background,
    /// An all-background mask, for hiding the frame until a real one exists.
    hidden: Vec<u8>,
}

impl Effects {
    /// Whether frames need processing at all.
    pub fn busy(&self) -> bool {
        self.settings.active()
    }

    pub fn set_bg_path(&mut self, path: String) {
        self.settings.bg_path = path;
        self.bg.clear();
    }

    /// A resolution change invalidates the cached mask and pre-scaled background.
    pub fn reset_for_new_size(&mut self) {
        self.mask.reset();
        self.bg.clear();
    }

    pub fn pause(&mut self) {}

    /// Whether the active effects can run natively in NV12 (zero RGBA conversion).
    pub fn can_process_nv12(&self) -> bool {
        self.settings.bg_enabled && !self.settings.blur_enabled
    }

    /// Run background replacement directly on an NV12 frame in place (zero RGBA round-trip).
    #[allow(clippy::too_many_arguments)]
    pub fn process_nv12(
        &mut self,
        y_plane: &mut [u8],
        y_stride: usize,
        uv_plane: &mut [u8],
        uv_stride: usize,
        w: usize,
        h: usize,
    ) {
        self.frame = self.frame.wrapping_add(1);
        self.mask.ensure_nv12(
            &mut self.engine,
            self.frame,
            y_plane,
            y_stride,
            uv_plane,
            uv_stride,
            w,
            h,
        );
        self.mask.refine_y(y_plane, y_stride, w, h);
        let Some(lut) = self.mask.lut(w, h) else {
            if !self.engine.selfie_failed() {
                self.hidden.clear();
                self.hidden.resize(w * h, 0);
                self.bg.composite_nv12(
                    y_plane,
                    y_stride,
                    uv_plane,
                    uv_stride,
                    &self.hidden,
                    &self.settings.bg_path,
                    w,
                    h,
                    None,
                );
            }
            return;
        };
        let fgr = self.mask.mask.as_ref().and_then(|m| {
            let (mw, mh) = m.dims();
            m.fgr.as_deref().map(|rgb| (rgb, mw, mh))
        });
        self.bg.composite_nv12(
            y_plane,
            y_stride,
            uv_plane,
            uv_stride,
            lut,
            &self.settings.bg_path,
            w,
            h,
            fgr,
        );
    }

    /// Run enabled background effects over one tight `w`×`h` RGBA frame, in place.
    pub fn process(&mut self, img: &mut [u8], w: usize, h: usize) {
        self.frame = self.frame.wrapping_add(1);
        if !self.settings.needs_mask() {
            return;
        }
        self.mask.ensure(&mut self.engine, self.frame, img, w, h, w * 4);
        self.mask.refine(img, w, h);
        let Some(lut) = self.mask.lut(w, h) else {
            if self.settings.needs_composite() && !self.engine.selfie_failed() {
                self.hidden.clear();
                self.hidden.resize(w * h, 0);
                composite(
                    &mut self.bg,
                    &mut self.blur,
                    &self.settings,
                    img,
                    &self.hidden,
                    w,
                    h,
                    None,
                );
            }
            return;
        };
        if self.settings.needs_composite() {
            let fgr = self.mask.mask.as_ref().and_then(|m| {
                let (mw, mh) = m.dims();
                m.fgr.as_deref().map(|rgb| (rgb, mw, mh))
            });
            composite(&mut self.bg, &mut self.blur, &self.settings, img, lut, w, h, fgr);
        }
    }
}

/// Background replace if it's on, else portrait blur, over `lut`'s background.
#[allow(clippy::too_many_arguments)]
fn composite(
    bg: &mut Background,
    blur: &mut BlurScratch,
    s: &Settings,
    img: &mut [u8],
    lut: &[u8],
    w: usize,
    h: usize,
    fgr: Option<(&[u8], usize, usize)>,
) {
    if s.bg_enabled {
        bg.composite(img, lut, &s.bg_path, w, h, fgr);
    } else {
        blur.blur_background(img, lut, w, h, s.blur_strength);
    }
}
