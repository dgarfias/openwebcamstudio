//! GPU-accelerated background replacement filter (`GstGLFilter`).
//!
//! Runs directly on Intel Arc B390 `GLMemory` textures fed zero-copy from
//! `vapostproc` via DMABuf:
//! 1. Hardware-downscales the live 1080p camera texture to the segmentation
//!    model's exact size (e.g. `512x288`) via `glBlitFramebuffer` and submits
//!    it to the dedicated async Intel NPU worker (`oe-npu-seg`).
//! 2. Uploads fresh `512x288` RGBA (`fgr.rgb + pha.a`) masks and the
//!    replacement background image as GL textures.
//! 3. Executes a single 1080p GLSL fragment shader performing full-RGB
//!    edge-aware Joint Bilateral refinement, RVM `fgr` halo decontamination,
//!    and compositing — completely off the CPU.

use gst::glib;
use gst::glib::subclass::prelude::*;
use gstreamer as gst;
use gstreamer_gl as gst_gl;

glib::wrapper! {
    pub struct OeGlEffects(ObjectSubclass<imp::OeGlEffects>)
        @extends gst_gl::GLFilter, gst_gl::GLBaseFilter, gstreamer_base::BaseTransform, gst::Element, gst::Object;
}

impl OeGlEffects {
    pub fn swap_provider(&self, target_provider: &str) -> anyhow::Result<(String, Option<String>)> {
        self.imp().swap_provider(target_provider)
    }

    pub fn generation(&self) -> u64 {
        self.imp().generation()
    }
}

mod imp {
    use std::ffi::c_void;
    use std::sync::{LazyLock, Mutex};
    use std::time::Duration;

    use gst::glib;
    use gst::prelude::*;
    use gst_base::subclass::BaseTransformMode;
    use gst_gl::prelude::*;
    use gst_gl::subclass::prelude::*;
    use gstreamer as gst;
    use gstreamer_base as gst_base;
    use gstreamer_gl as gst_gl;
    use oe_core::effects::composite::load_background_rgba;
    use oe_core::inference::engine::{Engine, LoadRequest};

    // Standard OpenGL / OpenGL ES 3.0 constants.
    const GL_FRAGMENT_SHADER: u32 = 0x8B30;
    const GL_TEXTURE_2D: u32 = 0x0DE1;
    const GL_TEXTURE0: u32 = 0x84C0;
    const GL_TEXTURE1: u32 = 0x84C1;
    const GL_TEXTURE2: u32 = 0x84C2;
    const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
    const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
    const GL_TEXTURE_WRAP_S: u32 = 0x2802;
    const GL_TEXTURE_WRAP_T: u32 = 0x2803;
    const GL_LINEAR: i32 = 0x2601;
    const GL_CLAMP_TO_EDGE: i32 = 0x812F;
    const GL_RGBA: u32 = 0x1908;
    const GL_UNSIGNED_BYTE: u32 = 0x1401;
    const GL_FRAMEBUFFER: u32 = 0x8D40;
    const GL_READ_FRAMEBUFFER: u32 = 0x8CA8;
    const GL_DRAW_FRAMEBUFFER: u32 = 0x8CA9;
    const GL_DRAW_FRAMEBUFFER_BINDING: u32 = 0x8CA6;
    const GL_VIEWPORT: u32 = 0x0BA2;
    const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;
    const GL_COLOR_BUFFER_BIT: u32 = 0x0000_4000;
    const GL_PACK_ROW_LENGTH: u32 = 0x0D02;
    const GL_PACK_SKIP_ROWS: u32 = 0x0D03;
    const GL_PACK_SKIP_PIXELS: u32 = 0x0D04;
    const GL_PACK_ALIGNMENT: u32 = 0x0D05;
    const GL_UNPACK_ROW_LENGTH: u32 = 0x0CF2;
    const GL_UNPACK_SKIP_ROWS: u32 = 0x0CF3;
    const GL_UNPACK_SKIP_PIXELS: u32 = 0x0CF4;
    const GL_UNPACK_ALIGNMENT: u32 = 0x0CF5;
    const GL_PIXEL_PACK_BUFFER: u32 = 0x88EB;
    const GL_PIXEL_UNPACK_BUFFER: u32 = 0x88EC;
    const GL_PIXEL_PACK_BUFFER_BINDING: u32 = 0x88ED;
    const GL_PIXEL_UNPACK_BUFFER_BINDING: u32 = 0x88EF;

    const FRAG_SHADER: &str = r#"
#ifdef GL_ES
precision highp float;
#endif
varying vec2 v_texcoord;
uniform sampler2D tex;
uniform sampler2D u_bg;
uniform sampler2D u_mask;
uniform vec2 u_texel;
uniform float u_has_fgr;
uniform float u_mask_ready;
uniform float u_has_bg;

void main() {
    vec3 cam = texture2D(tex, v_texcoord).rgb;
    if (u_has_bg < 0.5) {
        gl_FragColor = vec4(cam, 1.0);
        return;
    }
    vec3 bg = texture2D(u_bg, v_texcoord).rgb;
    if (u_mask_ready < 0.5) {
        gl_FragColor = vec4(bg, 1.0);
        return;
    }

    vec4 m0 = texture2D(u_mask, v_texcoord);
    float a = m0.a;

    // Fast interior/exterior early-out (skips edge taps on ~90% of pixels)
    vec2 e = u_texel * 4.0;
    float a_r = texture2D(u_mask, v_texcoord + vec2(e.x, 0.0)).a;
    float a_l = texture2D(u_mask, v_texcoord - vec2(e.x, 0.0)).a;
    float a_u = texture2D(u_mask, v_texcoord + vec2(0.0, e.y)).a;
    float a_d = texture2D(u_mask, v_texcoord - vec2(0.0, e.y)).a;
    float a_min = min(a, min(min(a_r, a_l), min(a_u, a_d)));
    float a_max = max(a, max(max(a_r, a_l), max(a_u, a_d)));

    if (a_min > 0.985) {
        gl_FragColor = vec4(cam, 1.0);
        return;
    }
    if (a_max < 0.015) {
        gl_FragColor = vec4(bg, 1.0);
        return;
    }

    // 13-tap RGB-guided Joint Bilateral refinement at native 1080p:
    // uses full 3-channel RGB color guidance to separate dark clothes vs dark chair
    // and lock the 512x288 RVM matte onto crisp live 1080p contours.
    float w_sum = 1.0;
    float a_sum = a;
    const float inv_color = 95.0;

    vec2 d1 = u_texel * 2.0;
    vec2 d2 = u_texel * 5.0;
    vec2 offsets[12];
    offsets[0]  = vec2( d1.x,   0.0);
    offsets[1]  = vec2(-d1.x,   0.0);
    offsets[2]  = vec2(  0.0,  d1.y);
    offsets[3]  = vec2(  0.0, -d1.y);
    offsets[4]  = vec2( d1.x,  d1.y);
    offsets[5]  = vec2(-d1.x,  d1.y);
    offsets[6]  = vec2( d1.x, -d1.y);
    offsets[7]  = vec2(-d1.x, -d1.y);
    offsets[8]  = vec2( d2.x,   0.0);
    offsets[9]  = vec2(-d2.x,   0.0);
    offsets[10] = vec2(  0.0,  d2.y);
    offsets[11] = vec2(  0.0, -d2.y);

    for (int i = 0; i < 12; i++) {
        vec2 uv = v_texcoord + offsets[i];
        vec3 dc = texture2D(tex, uv).rgb - cam;
        float spatial = (i < 8) ? 0.85 : 0.45;
        float w = spatial * exp(-dot(dc, dc) * inv_color);
        a_sum += texture2D(u_mask, uv).a * w;
        w_sum += w;
    }
    a = clamp((a_sum / w_sum - 0.02) / 0.96, 0.0, 1.0);

    // RVM foreground color decontamination (removes background halo on hair edges)
    vec3 fg = cam;
    if (u_has_fgr > 0.5 && a > 0.004 && a < 0.996) {
        float edge_w = min(1.0, 4.0 * a * (1.0 - a));
        fg = mix(cam, m0.rgb, edge_w);
    }

    gl_FragColor = vec4(mix(bg, fg, a), 1.0);
}
"#;

    struct GlFns {
        gen_textures: unsafe extern "C" fn(i32, *mut u32),
        delete_textures: unsafe extern "C" fn(i32, *const u32),
        bind_texture: unsafe extern "C" fn(u32, u32),
        active_texture: unsafe extern "C" fn(u32),
        tex_parameteri: unsafe extern "C" fn(u32, u32, i32),
        tex_image_2d: unsafe extern "C" fn(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void),
        tex_sub_image_2d: unsafe extern "C" fn(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void),
        gen_framebuffers: unsafe extern "C" fn(i32, *mut u32),
        delete_framebuffers: unsafe extern "C" fn(i32, *const u32),
        bind_framebuffer: unsafe extern "C" fn(u32, u32),
        framebuffer_texture_2d: unsafe extern "C" fn(u32, u32, u32, u32, i32),
        blit_framebuffer: unsafe extern "C" fn(i32, i32, i32, i32, i32, i32, i32, i32, u32, u32),
        read_pixels: unsafe extern "C" fn(i32, i32, i32, i32, u32, u32, *mut c_void),
        pixel_storei: unsafe extern "C" fn(u32, i32),
        bind_buffer: unsafe extern "C" fn(u32, u32),
        get_integerv: unsafe extern "C" fn(u32, *mut i32),
        viewport: unsafe extern "C" fn(i32, i32, i32, i32),
    }

    impl GlFns {
        unsafe fn reset_unpack_state(&self) -> (i32, i32, i32, i32, i32) {
            unsafe {
                let (mut pbo, mut row, mut sr, mut sp, mut al) = (0, 0, 0, 0, 4);
                (self.get_integerv)(GL_PIXEL_UNPACK_BUFFER_BINDING, &mut pbo);
                (self.get_integerv)(GL_UNPACK_ROW_LENGTH, &mut row);
                (self.get_integerv)(GL_UNPACK_SKIP_ROWS, &mut sr);
                (self.get_integerv)(GL_UNPACK_SKIP_PIXELS, &mut sp);
                (self.get_integerv)(GL_UNPACK_ALIGNMENT, &mut al);
                (self.bind_buffer)(GL_PIXEL_UNPACK_BUFFER, 0);
                (self.pixel_storei)(GL_UNPACK_ROW_LENGTH, 0);
                (self.pixel_storei)(GL_UNPACK_SKIP_ROWS, 0);
                (self.pixel_storei)(GL_UNPACK_SKIP_PIXELS, 0);
                (self.pixel_storei)(GL_UNPACK_ALIGNMENT, 1);
                (pbo, row, sr, sp, al)
            }
        }

        unsafe fn restore_unpack_state(&self, s: (i32, i32, i32, i32, i32)) {
            unsafe {
                (self.bind_buffer)(GL_PIXEL_UNPACK_BUFFER, s.0 as u32);
                (self.pixel_storei)(GL_UNPACK_ROW_LENGTH, s.1);
                (self.pixel_storei)(GL_UNPACK_SKIP_ROWS, s.2);
                (self.pixel_storei)(GL_UNPACK_SKIP_PIXELS, s.3);
                (self.pixel_storei)(GL_UNPACK_ALIGNMENT, s.4);
            }
        }

        unsafe fn reset_pack_state(&self) -> (i32, i32, i32, i32, i32) {
            unsafe {
                let (mut pbo, mut row, mut sr, mut sp, mut al) = (0, 0, 0, 0, 4);
                (self.get_integerv)(GL_PIXEL_PACK_BUFFER_BINDING, &mut pbo);
                (self.get_integerv)(GL_PACK_ROW_LENGTH, &mut row);
                (self.get_integerv)(GL_PACK_SKIP_ROWS, &mut sr);
                (self.get_integerv)(GL_PACK_SKIP_PIXELS, &mut sp);
                (self.get_integerv)(GL_PACK_ALIGNMENT, &mut al);
                (self.bind_buffer)(GL_PIXEL_PACK_BUFFER, 0);
                (self.pixel_storei)(GL_PACK_ROW_LENGTH, 0);
                (self.pixel_storei)(GL_PACK_SKIP_ROWS, 0);
                (self.pixel_storei)(GL_PACK_SKIP_PIXELS, 0);
                (self.pixel_storei)(GL_PACK_ALIGNMENT, 1);
                (pbo, row, sr, sp, al)
            }
        }

        unsafe fn restore_pack_state(&self, s: (i32, i32, i32, i32, i32)) {
            unsafe {
                (self.bind_buffer)(GL_PIXEL_PACK_BUFFER, s.0 as u32);
                (self.pixel_storei)(GL_PACK_ROW_LENGTH, s.1);
                (self.pixel_storei)(GL_PACK_SKIP_ROWS, s.2);
                (self.pixel_storei)(GL_PACK_SKIP_PIXELS, s.3);
                (self.pixel_storei)(GL_PACK_ALIGNMENT, s.4);
            }
        }

        fn load(ctx: &gst_gl::GLContext) -> Option<Self> {
            macro_rules! load_fn {
                ($name:literal, $ty:ty) => {{
                    let ptr = ctx.proc_address($name);
                    if ptr == 0 {
                        tracing::error!(func = $name, "missing required GL function");
                        return None;
                    }
                    unsafe { std::mem::transmute::<usize, $ty>(ptr) }
                }};
            }
            Some(Self {
                gen_textures: load_fn!("glGenTextures", unsafe extern "C" fn(i32, *mut u32)),
                delete_textures: load_fn!("glDeleteTextures", unsafe extern "C" fn(i32, *const u32)),
                bind_texture: load_fn!("glBindTexture", unsafe extern "C" fn(u32, u32)),
                active_texture: load_fn!("glActiveTexture", unsafe extern "C" fn(u32)),
                tex_parameteri: load_fn!("glTexParameteri", unsafe extern "C" fn(u32, u32, i32)),
                tex_image_2d: load_fn!(
                    "glTexImage2D",
                    unsafe extern "C" fn(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void)
                ),
                tex_sub_image_2d: load_fn!(
                    "glTexSubImage2D",
                    unsafe extern "C" fn(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void)
                ),
                gen_framebuffers: load_fn!("glGenFramebuffers", unsafe extern "C" fn(i32, *mut u32)),
                delete_framebuffers: load_fn!(
                    "glDeleteFramebuffers",
                    unsafe extern "C" fn(i32, *const u32)
                ),
                bind_framebuffer: load_fn!("glBindFramebuffer", unsafe extern "C" fn(u32, u32)),
                framebuffer_texture_2d: load_fn!(
                    "glFramebufferTexture2D",
                    unsafe extern "C" fn(u32, u32, u32, u32, i32)
                ),
                blit_framebuffer: load_fn!(
                    "glBlitFramebuffer",
                    unsafe extern "C" fn(i32, i32, i32, i32, i32, i32, i32, i32, u32, u32)
                ),
                read_pixels: load_fn!(
                    "glReadPixels",
                    unsafe extern "C" fn(i32, i32, i32, i32, u32, u32, *mut c_void)
                ),
                pixel_storei: load_fn!("glPixelStorei", unsafe extern "C" fn(u32, i32)),
                bind_buffer: load_fn!("glBindBuffer", unsafe extern "C" fn(u32, u32)),
                get_integerv: load_fn!("glGetIntegerv", unsafe extern "C" fn(u32, *mut i32)),
                viewport: load_fn!("glViewport", unsafe extern "C" fn(i32, i32, i32, i32)),
            })
        }
    }

    struct GlResources {
        fns: GlFns,
        shader: gst_gl::GLShader,
        attr_pos_loc: i32,
        attr_tex_loc: i32,
        bg_tex: u32,
        mask_tex: u32,
        small_tex: u32,
        read_fbo: u32,
        small_fbo: u32,
        small_dims: (usize, usize),
        mask_dims: (usize, usize),
        bg_loaded_path: String,
        bg_loaded_dims: (usize, usize),
        has_bg: bool,
        has_mask: bool,
        has_fgr: bool,
    }

    impl GlResources {
        unsafe fn cleanup(&mut self) {
            unsafe {
                let texs = [self.bg_tex, self.mask_tex, self.small_tex];
                (self.fns.delete_textures)(texs.len() as i32, texs.as_ptr());
                let fbos = [self.read_fbo, self.small_fbo];
                (self.fns.delete_framebuffers)(fbos.len() as i32, fbos.as_ptr());
                self.bg_tex = 0;
                self.mask_tex = 0;
                self.small_tex = 0;
                self.read_fbo = 0;
                self.small_fbo = 0;
            }
        }
    }

    #[derive(Default)]
    struct State {
        engine: Engine,
        bg_enabled: bool,
        bg_path: String,
        gl: Option<GlResources>,
        small_rgba: Vec<u8>,
        mask_rgba: Vec<u8>,
        seg_failed_logged: bool,
    }

    const MODEL_IDLE_UNLOAD: Duration = Duration::from_secs(60);
    const REAP_INTERVAL: Duration = Duration::from_secs(5);

    fn spawn_model_reaper(weak: glib::WeakRef<super::OeGlEffects>) {
        std::thread::spawn(move || loop {
            std::thread::sleep(REAP_INTERVAL);
            let Some(obj) = weak.upgrade() else { return };
            let freed = obj
                .imp()
                .state
                .lock()
                .unwrap()
                .engine
                .unload_idle(MODEL_IDLE_UNLOAD);
            if freed {
                tracing::info!("unloaded idle GPU pipeline models");
                unsafe { libc::malloc_trim(0) };
            }
        });
    }

    fn spawn_loader(weak: glib::WeakRef<super::OeGlEffects>, request: LoadRequest) {
        std::thread::spawn(move || {
            let loaded = request.run();
            let Some(obj) = weak.upgrade() else { return };
            let adopted = obj.imp().state.lock().unwrap().engine.adopt(loaded);
            if adopted {
                obj.notify("inference-active");
            }
        });
    }

    #[derive(Default)]
    pub struct OeGlEffects {
        state: Mutex<State>,
    }

    impl OeGlEffects {
        pub fn generation(&self) -> u64 {
            self.state.lock().unwrap().engine.generation
        }

        pub fn swap_provider(
            &self,
            target_provider: &str,
        ) -> anyhow::Result<(String, Option<String>)> {
            let target = target_provider.trim().to_ascii_lowercase();
            let wanted = self.state.lock().unwrap().engine.loaded();
            let fresh = Engine::load(&target, wanted)?;
            let mut state = self.state.lock().unwrap();
            state.engine.replace(fresh);
            Ok((state.engine.active.to_string(), state.engine.detail.clone()))
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for OeGlEffects {
        const NAME: &'static str = "OeGlEffects";
        type Type = super::OeGlEffects;
        type ParentType = gst_gl::GLFilter;
    }

    impl ObjectImpl for OeGlEffects {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
                vec![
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
            match pspec.name() {
                "bg-replace-enabled" => {
                    let enabled: bool = value.get().unwrap();
                    if !enabled
                        && let Some(gl) = state.gl.as_mut()
                    {
                        gl.has_mask = false;
                    }
                    state.bg_enabled = enabled;
                }
                "bg-replace-path" => {
                    state.bg_path = value.get::<Option<String>>().unwrap().unwrap_or_default();
                }
                "inference-provider" => {
                    let p = value
                        .get::<Option<String>>()
                        .unwrap()
                        .unwrap_or_else(|| "auto".into());
                    drop(state);
                    if let Err(err) = self.swap_provider(&p) {
                        tracing::error!(%err, "failed to swap GPU pipeline inference provider");
                    }
                    return;
                }
                _ => unimplemented!(),
            }
        }

        fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
            let state = self.state.lock().unwrap();
            match pspec.name() {
                "bg-replace-enabled" => state.bg_enabled.to_value(),
                "bg-replace-path" => state.bg_path.to_value(),
                "inference-provider" => state.engine.provider.to_value(),
                "inference-generation" => state.engine.generation.to_value(),
                "inference-active" => state.engine.active.to_value(),
                "inference-detail" => state.engine.detail.to_value(),
                _ => unimplemented!(),
            }
        }

        fn constructed(&self) {
            self.parent_constructed();
            let mut state = self.state.lock().unwrap();
            state.engine.background = true;
            drop(state);
            // Keep passthrough disabled so GstGLFilter always maintains its GLMemory
            // output pool; toggling bg-replace off/on mid-stream is then instant and glitch-free.
            self.obj().set_passthrough(false);
            spawn_model_reaper(self.obj().downgrade());
        }
    }

    impl GstObjectImpl for OeGlEffects {}

    impl ElementImpl for OeGlEffects {
        fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
            static META: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
                gst::subclass::ElementMetadata::new(
                    "Open Webcam Studio GPU Effects",
                    "Filter/Effect/Video",
                    "Zero-copy GPU background replacement via OpenGL ES shader + Intel NPU",
                    "Open Webcam Studio",
                )
            });
            Some(&*META)
        }
    }

    impl BaseTransformImpl for OeGlEffects {
        const MODE: BaseTransformMode = BaseTransformMode::NeverInPlace;
        const PASSTHROUGH_ON_SAME_CAPS: bool = false;
        const TRANSFORM_IP_ON_PASSTHROUGH: bool = false;
    }

    impl GLBaseFilterImpl for OeGlEffects {
        fn gl_start(&self) -> Result<(), gst::LoggableError> {
            self.parent_gl_start()?;
            let ctx = gst_gl::prelude::GLBaseFilterExt::context(&*self.obj()).ok_or_else(|| {
                gst::loggable_error!(gst::CAT_RUST, "oe_gl_effects: missing GLContext")
            })?;
            let fns = GlFns::load(&ctx).ok_or_else(|| {
                gst::loggable_error!(gst::CAT_RUST, "oe_gl_effects: failed to load GL symbols")
            })?;

            let shader = gst_gl::GLShader::new(&ctx);
            let vert = gst_gl::GLSLStage::new_default_vertex(&ctx);
            let frag = gst_gl::GLSLStage::with_string(
                &ctx,
                GL_FRAGMENT_SHADER,
                gst_gl::GLSLVersion::None,
                gst_gl::GLSLProfile::empty(),
                FRAG_SHADER,
            );
            shader.compile_attach_stage(&vert).map_err(|e| {
                gst::loggable_error!(gst::CAT_RUST, "compile vertex shader: {e}")
            })?;
            shader.compile_attach_stage(&frag).map_err(|e| {
                gst::loggable_error!(gst::CAT_RUST, "compile fragment shader: {e}")
            })?;
            shader
                .link()
                .map_err(|e| gst::loggable_error!(gst::CAT_RUST, "link GPU shader: {e}"))?;

            let (mut texs, mut fbos) = ([0u32; 3], [0u32; 2]);
            unsafe {
                (fns.gen_textures)(3, texs.as_mut_ptr());
                for &t in &texs {
                    (fns.bind_texture)(GL_TEXTURE_2D, t);
                    (fns.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
                    (fns.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
                    (fns.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
                    (fns.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
                }
                (fns.bind_texture)(GL_TEXTURE_2D, 0);
                (fns.gen_framebuffers)(2, fbos.as_mut_ptr());
            }

            let attr_pos_loc = shader.attribute_location("a_position");
            let attr_tex_loc = shader.attribute_location("a_texcoord");

            let mut state = self.state.lock().unwrap();
            state.gl = Some(GlResources {
                fns,
                shader,
                attr_pos_loc,
                attr_tex_loc,
                bg_tex: texs[0],
                mask_tex: texs[1],
                small_tex: texs[2],
                read_fbo: fbos[0],
                small_fbo: fbos[1],
                small_dims: (0, 0),
                mask_dims: (0, 0),
                bg_loaded_path: String::new(),
                bg_loaded_dims: (0, 0),
                has_bg: false,
                has_mask: false,
                has_fgr: false,
            });
            tracing::info!("oe_gl_effects: Arc B390 GPU shader initialized");
            Ok(())
        }

        fn gl_stop(&self) {
            let mut state = self.state.lock().unwrap();
            if let Some(mut gl) = state.gl.take() {
                unsafe { gl.cleanup() };
            }
            drop(state);
            self.parent_gl_stop();
        }
    }

    impl GLFilterImpl for OeGlEffects {
        const MODE: gst_gl::subclass::GLFilterMode = gst_gl::subclass::GLFilterMode::Texture;
        const ADD_RGBA_PAD_TEMPLATES: bool = true;

        fn filter_texture(
            &self,
            input: &gst_gl::GLMemory,
            output: &gst_gl::GLMemory,
        ) -> Result<(), gst::LoggableError> {
            let mut load_request: Option<LoadRequest> = None;

            // `render_to_target` executes our closure directly on GStreamer's GL thread
            // with the EGL/GLES3 context current and the output FBO bound.
            self.obj()
                .render_to_target(input, output, |filter, in_tex| {
                    let in_w = in_tex.texture_width() as usize;
                    let in_h = in_tex.texture_height() as usize;
                    let in_tex_id = in_tex.texture_id();
                    if in_w == 0 || in_h == 0 {
                        return true;
                    }

                    let mut state = self.state.lock().unwrap();
                    let State {
                        engine,
                        bg_enabled,
                        bg_path,
                        gl,
                        small_rgba,
                        mask_rgba,
                        seg_failed_logged,
                    } = &mut *state;

                    let Some(gl) = gl.as_mut() else {
                        return false;
                    };

                    // Save render_to_target's bound output FBO and viewport before touching FBOs.
                    let mut out_fbo = 0i32;
                    let mut saved_vp = [0i32; 4];
                    unsafe {
                        (gl.fns.get_integerv)(GL_DRAW_FRAMEBUFFER_BINDING, &mut out_fbo);
                        (gl.fns.get_integerv)(GL_VIEWPORT, saved_vp.as_mut_ptr());
                    }

                    if *bg_enabled {
                        // 1. Refresh background texture if path or frame size changed.
                        if gl.bg_loaded_path != *bg_path || gl.bg_loaded_dims != (in_w, in_h) {
                            gl.bg_loaded_path = bg_path.clone();
                            gl.bg_loaded_dims = (in_w, in_h);
                            if let Some((rgba, bw, bh)) = load_background_rgba(bg_path, in_w, in_h)
                            {
                                unsafe {
                                    let saved = gl.fns.reset_unpack_state();
                                    (gl.fns.active_texture)(GL_TEXTURE1);
                                    (gl.fns.bind_texture)(GL_TEXTURE_2D, gl.bg_tex);
                                    (gl.fns.tex_image_2d)(
                                        GL_TEXTURE_2D,
                                        0,
                                        GL_RGBA as i32,
                                        bw as i32,
                                        bh as i32,
                                        0,
                                        GL_RGBA,
                                        GL_UNSIGNED_BYTE,
                                        rgba.as_ptr() as *const c_void,
                                    );
                                    gl.fns.restore_unpack_state(saved);
                                }
                                gl.has_bg = true;
                            } else {
                                gl.has_bg = false;
                            }
                        }

                        // 2. GPU-downscale live camera -> exact model dims (512x288) and submit to NPU.
                        if let Some(selfie) = engine.selfie() {
                            let (mw, mh) = selfie.dims();
                            if mw > 0 && mh > 0 {
                                unsafe {
                                    if gl.small_dims != (mw, mh) {
                                        let saved = gl.fns.reset_unpack_state();
                                        (gl.fns.active_texture)(GL_TEXTURE0);
                                        (gl.fns.bind_texture)(GL_TEXTURE_2D, gl.small_tex);
                                        (gl.fns.tex_image_2d)(
                                            GL_TEXTURE_2D,
                                            0,
                                            GL_RGBA as i32,
                                            mw as i32,
                                            mh as i32,
                                            0,
                                            GL_RGBA,
                                            GL_UNSIGNED_BYTE,
                                            std::ptr::null(),
                                        );
                                        gl.fns.restore_unpack_state(saved);
                                        (gl.fns.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, gl.small_fbo);
                                        (gl.fns.framebuffer_texture_2d)(
                                            GL_DRAW_FRAMEBUFFER,
                                            GL_COLOR_ATTACHMENT0,
                                            GL_TEXTURE_2D,
                                            gl.small_tex,
                                            0,
                                        );
                                        gl.small_dims = (mw, mh);
                                    }

                                    // Blit 1080p input texture -> 512x288 FBO on Arc B390 GPU.
                                    (gl.fns.bind_framebuffer)(GL_READ_FRAMEBUFFER, gl.read_fbo);
                                    (gl.fns.framebuffer_texture_2d)(
                                        GL_READ_FRAMEBUFFER,
                                        GL_COLOR_ATTACHMENT0,
                                        GL_TEXTURE_2D,
                                        in_tex_id,
                                        0,
                                    );
                                    (gl.fns.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, gl.small_fbo);
                                    (gl.fns.blit_framebuffer)(
                                        0,
                                        0,
                                        in_w as i32,
                                        in_h as i32,
                                        0,
                                        0,
                                        mw as i32,
                                        mh as i32,
                                        GL_COLOR_BUFFER_BIT,
                                        GL_LINEAR as u32,
                                    );
                                    // Detach pooled GStreamer texture before readback.
                                    (gl.fns.framebuffer_texture_2d)(
                                        GL_READ_FRAMEBUFFER,
                                        GL_COLOR_ATTACHMENT0,
                                        GL_TEXTURE_2D,
                                        0,
                                        0,
                                    );

                                    // Read back tiny 512x288 RGBA (589 KB) for async NPU worker.
                                    small_rgba.resize(mw * mh * 4, 0);
                                    let saved_pack = gl.fns.reset_pack_state();
                                    (gl.fns.bind_framebuffer)(GL_READ_FRAMEBUFFER, gl.small_fbo);
                                    (gl.fns.read_pixels)(
                                        0,
                                        0,
                                        mw as i32,
                                        mh as i32,
                                        GL_RGBA,
                                        GL_UNSIGNED_BYTE,
                                        small_rgba.as_mut_ptr() as *mut c_void,
                                    );
                                    gl.fns.restore_pack_state(saved_pack);
                                }

                                match selfie.segment_async_rgba_exact(small_rgba, !gl.has_mask) {
                                    Ok(Some(fresh)) => {
                                        *seg_failed_logged = false;
                                        let (fw, fh, has_fgr) = fresh.pack_rgba_into(mask_rgba);
                                        unsafe {
                                            let saved_unpack = gl.fns.reset_unpack_state();
                                            (gl.fns.active_texture)(GL_TEXTURE2);
                                            (gl.fns.bind_texture)(GL_TEXTURE_2D, gl.mask_tex);
                                            if gl.mask_dims != (fw, fh) {
                                                (gl.fns.tex_image_2d)(
                                                    GL_TEXTURE_2D,
                                                    0,
                                                    GL_RGBA as i32,
                                                    fw as i32,
                                                    fh as i32,
                                                    0,
                                                    GL_RGBA,
                                                    GL_UNSIGNED_BYTE,
                                                    mask_rgba.as_ptr() as *const c_void,
                                                );
                                                gl.mask_dims = (fw, fh);
                                            } else {
                                                (gl.fns.tex_sub_image_2d)(
                                                    GL_TEXTURE_2D,
                                                    0,
                                                    0,
                                                    0,
                                                    fw as i32,
                                                    fh as i32,
                                                    GL_RGBA,
                                                    GL_UNSIGNED_BYTE,
                                                    mask_rgba.as_ptr() as *const c_void,
                                                );
                                            }
                                            gl.fns.restore_unpack_state(saved_unpack);
                                        }
                                        gl.has_mask = true;
                                        gl.has_fgr = has_fgr;
                                    }
                                    Ok(None) => {}
                                    Err(err) => {
                                        if !*seg_failed_logged {
                                            tracing::warn!(%err, "GPU pipeline selfie_segmentation failed");
                                            *seg_failed_logged = true;
                                        }
                                    }
                                }
                            }
                        } else {
                            load_request = engine.take_request();
                        }
                    }

                    // 3. Restore output FBO/viewport, bind all 3 textures, set uniforms, draw quad.
                    let has_bg = if *bg_enabled && gl.has_bg && !engine.selfie_failed() {
                        1.0f32
                    } else {
                        0.0f32
                    };
                    let mask_ready = if gl.has_mask { 1.0f32 } else { 0.0f32 };
                    let has_fgr = if gl.has_fgr { 1.0f32 } else { 0.0f32 };

                    unsafe {
                        (gl.fns.bind_framebuffer)(GL_FRAMEBUFFER, out_fbo as u32);
                        (gl.fns.viewport)(saved_vp[0], saved_vp[1], saved_vp[2], saved_vp[3]);
                        (gl.fns.active_texture)(GL_TEXTURE1);
                        (gl.fns.bind_texture)(GL_TEXTURE_2D, gl.bg_tex);
                        (gl.fns.active_texture)(GL_TEXTURE2);
                        (gl.fns.bind_texture)(GL_TEXTURE_2D, gl.mask_tex);
                        (gl.fns.active_texture)(GL_TEXTURE0);
                        (gl.fns.bind_texture)(GL_TEXTURE_2D, in_tex_id);

                        let raw_filter = filter.as_ptr() as *mut gst_gl::ffi::GstGLFilter;
                        (*raw_filter).draw_attr_position_loc = gl.attr_pos_loc;
                        (*raw_filter).draw_attr_texture_loc = gl.attr_tex_loc;
                    }

                    gl.shader.use_();
                    gl.shader.set_uniform_1i("tex", 0);
                    gl.shader.set_uniform_1i("u_bg", 1);
                    gl.shader.set_uniform_1i("u_mask", 2);
                    gl.shader
                        .set_uniform_2f("u_texel", 1.0 / in_w as f32, 1.0 / in_h as f32);
                    gl.shader.set_uniform_1f("u_has_bg", has_bg);
                    gl.shader.set_uniform_1f("u_mask_ready", mask_ready);
                    gl.shader.set_uniform_1f("u_has_fgr", has_fgr);

                    filter.draw_fullscreen_quad();
                    true
                })
                .map_err(|e| gst::loggable_error!(gst::CAT_RUST, "render_to_target: {e}"))?;

            if let Some(request) = load_request {
                spawn_loader(self.obj().downgrade(), request);
            }
            Ok(())
        }
    }
}
