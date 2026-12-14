<p align="center">
  <img src="docs/assets/open-webcam-studio.svg" width="112" alt="Open Webcam Studio icon">
</p>

# Open Webcam Studio

Real-time, hardware-accelerated webcam effects for the Linux desktop, running
locally across your **Intel NPU** and **Intel Arc / VA-API GPU** and exposed as
a native PipeWire virtual camera (`NV12`) for browsers, Google Meet, Zoom, and OBS.

> **Fork notice:** Open Webcam Studio is a fork of
> [vinoOpenEffects](https://github.com/karanshukla/vinoOpenEffects) (by Karan
> Shukla), which itself was forked from
> [openeffects](https://github.com/funinkina/openeffects) (by Aryan Kushwaha).
> Licensed under **GPL-3.0-or-later** — see [LICENSE](LICENSE) and
> [NOTICE](NOTICE).

## What's different in this fork

- **Zero-copy GPU pipeline (`VA-API DMABuf → OpenGL ES 3.2 → NV12`):**
  - Captures `2560×1440@30` MJPEG, decodes on hardware (`vajpegdec`), and
    supersamples to `1920×1080` on the GPU (`vapostproc` HQ scaling, hardware
    denoise, and skin-tone enhancement).
  - Passes frames zero-copy over `memory:DMABuf` into a custom `GstGLFilter`
    (`oe_gl_effects`) that performs 1080p full-RGB edge-aware Joint Bilateral
    matte refinement, foreground color decontamination (`fgr`), and background
    compositing directly on the GPU.
  - Advertises hardware-native `NV12` directly on the PipeWire virtual camera
    node, eliminating per-frame CPU UV de-interleaving.
- **Recurrent Video Matting (RVM) on Intel NPU:**
  - Supports static-shape 16:9 `RobustVideoMatting` (`512×288`) with recurrent
    temporal states (`r1..r4`) and foreground decontamination (`fgr`) running
    asynchronously on the Intel NPU via OpenVINO.
- **Focused, lean feature set:**
  - Purged the legacy Center Stage, Reactions, and old CPU Studio Light paths
    (and their extra ONNX models) to build a clean, GPU-first Studio Light
    pipeline from scratch.
- **Polished GTK 4 / Libadwaita GUI:**
  - Visual thumbnail cards for custom backgrounds in
    `~/.local/share/open-webcam-studio/backgrounds/`.
  - Non-blocking, low-latency live preview (`leaky` queue + multi-threaded
    conversion) safe to open mid-call alongside Google Meet / browsers.

## Current features

- **Background Replace** (custom image or solid `#RRGGBB` color) — zero-copy
  GPU + Intel NPU
- **Portrait Blur** — adjustable blur strength
- **On-demand physical camera** — webcam LED stays off while idle and only opens
  when an app streams from the virtual camera
- **CLI & GUI control** over D-Bus (`open-webcam-studio`, `open-webcam-studio-ctl`,
  `open-webcam-studio-daemon`)

## Building from source

### Requirements

- Rust toolchain (`cargo`)
- Wayland, PipeWire, WirePlumber
- GStreamer 1.24+ with `gst-plugins-base` (`opengl`), `gst-plugins-good`, and
  `gst-plugin-va` (`vajpegdec`, `vapostproc`)
- GTK 4 & Libadwaita (for the GUI)
- ONNX Runtime with OpenVINO EP for Intel NPU acceleration

### Build

```bash
cargo build --release -p open-webcam-studio-daemon -p open-webcam-studio-ctl -p open-webcam-studio --features open-webcam-studio-daemon/npu
```

## License & Attribution

Licensed under the **GNU General Public License v3.0 or later**
([GPL-3.0-or-later](LICENSE)).

- Forked from [vinoOpenEffects](https://github.com/karanshukla/vinoOpenEffects)
  (© 2026 Karan Shukla)
- Originally based on [openeffects](https://github.com/funinkina/openeffects)
  (© Aryan Kushwaha and contributors)
