//! Background replace: `out = fg·mask + bg·(1-mask)` against a user image, a
//! solid color, or (for portrait blur) a low-res blurred background.

use tracing::warn;

use super::resample::sample_bilinear;

/// A background image decoded and rescaled to the current frame size,
/// with pre-converted BT.709 NV12 planes for zero-RGBA background replacement.
struct BgImage {
    path: String,
    w: usize,
    h: usize,
    rgba: Vec<u8>,
    nv12_y: Vec<u8>,
    nv12_uv: Vec<u8>,
}

#[inline]
pub(crate) fn rgb_to_yuv_bt709(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
    let (r, g, b) = (r as i32, g as i32, b as i32);
    let y = (16 + ((47 * r + 157 * g + 16 * b + 128) >> 8)).clamp(16, 235) as u8;
    let u = (128 + ((-26 * r - 87 * g + 112 * b + 128) >> 8)).clamp(16, 240) as u8;
    let v = (128 + ((112 * r - 102 * g - 10 * b + 128) >> 8)).clamp(16, 240) as u8;
    (y, u, v)
}

fn rgba_to_nv12_planes(rgba: &[u8], w: usize, h: usize) -> (Vec<u8>, Vec<u8>) {
    let mut y_out = vec![16u8; w * h];
    let cw = w / 2;
    let ch = h / 2;
    let mut uv_out = vec![128u8; cw * 2 * ch];
    for y in 0..h {
        let src_row = &rgba[y * w * 4..(y + 1) * w * 4];
        let y_row = &mut y_out[y * w..(y + 1) * w];
        for x in 0..w {
            let p = x * 4;
            let (yv, _, _) = rgb_to_yuv_bt709(src_row[p], src_row[p + 1], src_row[p + 2]);
            y_row[x] = yv;
        }
    }
    for cy in 0..ch {
        let r0 = &rgba[(cy * 2) * w * 4..];
        let r1 = &rgba[(cy * 2 + 1) * w * 4..];
        let uv_row = &mut uv_out[cy * cw * 2..(cy + 1) * cw * 2];
        for cx in 0..cw {
            let p0 = (cx * 2) * 4;
            let p1 = p0 + 4;
            let r = ((r0[p0] as u32 + r0[p1] as u32 + r1[p0] as u32 + r1[p1] as u32 + 2) >> 2) as u8;
            let g = ((r0[p0 + 1] as u32 + r0[p1 + 1] as u32 + r1[p0 + 1] as u32 + r1[p1 + 1] as u32 + 2) >> 2) as u8;
            let b = ((r0[p0 + 2] as u32 + r0[p1 + 2] as u32 + r1[p0 + 2] as u32 + r1[p1 + 2] as u32 + 2) >> 2) as u8;
            let (_, u, v) = rgb_to_yuv_bt709(r, g, b);
            uv_row[cx * 2] = u;
            uv_row[cx * 2 + 1] = v;
        }
    }
    (y_out, uv_out)
}

/// The replacement background: a `#RRGGBB` color, or an image cached at the
/// frame size.
#[derive(Default)]
pub(crate) struct Background {
    image: Option<BgImage>,
}

impl Background {
    /// Forget the cached image (path or frame size changed).
    pub(crate) fn clear(&mut self) {
        self.image = None;
    }

    /// Composite `path`'s background behind the subject in `img`.
    /// When `fgr` is present (RVM decontaminated foreground RGB), semi-transparent
    /// boundary pixels (`0 < m < 255`) are color-decontaminated to remove room halo.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn composite(
        &mut self,
        img: &mut [u8],
        lut: &[u8],
        path: &str,
        w: usize,
        h: usize,
        fgr: Option<(&[u8], usize, usize)>,
    ) {
        self.ensure(path, w, h);
        if let Some(color) = path.strip_prefix('#').and_then(parse_hex_color) {
            composite_color(img, color, lut, w, h, fgr);
        } else if let Some(bg) = self.image.as_ref().filter(|b| b.w == w && b.h == h) {
            composite_full(img, &bg.rgba, lut, w, h, fgr);
        }
    }

    /// Composite `path`'s background directly in NV12 (YUV 4:2:0) — zero RGBA conversion.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn composite_nv12(
        &mut self,
        y_plane: &mut [u8],
        y_stride: usize,
        uv_plane: &mut [u8],
        uv_stride: usize,
        lut: &[u8],
        path: &str,
        w: usize,
        h: usize,
        fgr: Option<(&[u8], usize, usize)>,
    ) {
        self.ensure(path, w, h);
        if let Some(color) = path.strip_prefix('#').and_then(parse_hex_color) {
            let yuv = rgb_to_yuv_bt709(color[0], color[1], color[2]);
            composite_nv12_color(y_plane, y_stride, uv_plane, uv_stride, yuv, lut, w, h, fgr);
        } else if let Some(bg) = self.image.as_ref().filter(|b| b.w == w && b.h == h) {
            composite_nv12_full(
                y_plane,
                y_stride,
                uv_plane,
                uv_stride,
                &bg.nv12_y,
                &bg.nv12_uv,
                lut,
                w,
                h,
                fgr,
            );
        }
    }

    /// Refresh the cached image if the configured path changed or no image is
    /// cached at the current size. Solid colors (`#RRGGBB`) need no cache.
    fn ensure(&mut self, path: &str, w: usize, h: usize) {
        if path.is_empty() || path.starts_with('#') {
            return;
        }
        let fresh = self
            .image
            .as_ref()
            .map(|b| b.path == path && b.w == w && b.h == h)
            .unwrap_or(false);
        if fresh {
            return;
        }
        match load_image_rgba(path, w, h) {
            Ok(rgba) => {
                let (nv12_y, nv12_uv) = rgba_to_nv12_planes(&rgba, w, h);
                self.image = Some(BgImage {
                    path: path.to_string(),
                    w,
                    h,
                    rgba,
                    nv12_y,
                    nv12_uv,
                })
            }
            Err(err) => {
                warn!(%err, path, "failed to load background image");
                self.image = None;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn composite_nv12_full(
    y_plane: &mut [u8],
    y_stride: usize,
    uv_plane: &mut [u8],
    uv_stride: usize,
    bg_y: &[u8],
    bg_uv: &[u8],
    lut: &[u8],
    w: usize,
    h: usize,
    fgr: Option<(&[u8], usize, usize)>,
) {
    if w == 0 || h == 0 {
        return;
    }
    // 1. Y plane (1 byte/pixel): 8-pixel skips + contiguous memcpy for background spans.
    for y in 0..h {
        let row_lut = &lut[y * w..(y + 1) * w];
        let row_y = &mut y_plane[y * y_stride..y * y_stride + w];
        let row_bgy = &bg_y[y * w..(y + 1) * w];
        let fy = fgr.map(|(_, _, fh)| (y * fh / h).min(fh - 1));

        let mut x = 0usize;
        while x < w {
            if x + 8 <= w {
                let word = u64::from_ne_bytes(row_lut[x..x + 8].try_into().unwrap());
                if word == u64::MAX {
                    x += 8;
                    continue;
                }
                if word == 0 {
                    let start = x;
                    x += 8;
                    while x + 8 <= w
                        && u64::from_ne_bytes(row_lut[x..x + 8].try_into().unwrap()) == 0
                    {
                        x += 8;
                    }
                    while x < w && row_lut[x] == 0 {
                        x += 1;
                    }
                    row_y[start..x].copy_from_slice(&row_bgy[start..x]);
                    continue;
                }
            }
            let end = (x + 8).min(w);
            while x < end {
                let m = row_lut[x];
                if m == 255 {
                    x += 1;
                    continue;
                }
                if m == 0 {
                    row_y[x] = row_bgy[x];
                    x += 1;
                    continue;
                }
                let m = m as u32;
                let inv = 255 - m;
                let fg_y = if let (Some((fgr_rgb, fw, _)), Some(fy)) = (fgr, fy) {
                    let fx = (x * fw / w).min(fw - 1);
                    let fp = (fy * fw + fx) * 3;
                    let (fgr_y, _, _) =
                        rgb_to_yuv_bt709(fgr_rgb[fp], fgr_rgb[fp + 1], fgr_rgb[fp + 2]);
                    (row_y[x] as u32 * m + fgr_y as u32 * inv + 127) / 255
                } else {
                    row_y[x] as u32
                };
                row_y[x] = ((fg_y * m + row_bgy[x] as u32 * inv + 127) / 255) as u8;
                x += 1;
            }
        }
    }

    // 2. UV plane (quarter resolution: cw = w/2, ch = h/2 interleaved [U, V]).
    let cw = w / 2;
    let ch = h / 2;
    for cy in 0..ch {
        let row_lut = &lut[(cy * 2) * w..(cy * 2 + 1) * w];
        let row_uv = &mut uv_plane[cy * uv_stride..cy * uv_stride + cw * 2];
        let row_bguv = &bg_uv[cy * cw * 2..(cy + 1) * cw * 2];
        let fy = fgr.map(|(_, _, fh)| ((cy * 2) * fh / h).min(fh - 1));

        let mut cx = 0usize;
        while cx < cw {
            let m = row_lut[cx * 2];
            if m == 255 {
                cx += 1;
                continue;
            }
            if m == 0 {
                let start = cx;
                cx += 1;
                while cx < cw && row_lut[cx * 2] == 0 {
                    cx += 1;
                }
                row_uv[start * 2..cx * 2].copy_from_slice(&row_bguv[start * 2..cx * 2]);
                continue;
            }
            let m = m as u32;
            let inv = 255 - m;
            let p = cx * 2;
            if let (Some((fgr_rgb, fw, _)), Some(fy)) = (fgr, fy) {
                let fx = ((cx * 2) * fw / w).min(fw - 1);
                let fp = (fy * fw + fx) * 3;
                let (_, fgr_u, fgr_v) =
                    rgb_to_yuv_bt709(fgr_rgb[fp], fgr_rgb[fp + 1], fgr_rgb[fp + 2]);
                let cu = (row_uv[p] as u32 * m + fgr_u as u32 * inv + 127) / 255;
                let cv = (row_uv[p + 1] as u32 * m + fgr_v as u32 * inv + 127) / 255;
                row_uv[p] = ((cu * m + row_bguv[p] as u32 * inv + 127) / 255) as u8;
                row_uv[p + 1] = ((cv * m + row_bguv[p + 1] as u32 * inv + 127) / 255) as u8;
            } else {
                row_uv[p] = ((row_uv[p] as u32 * m + row_bguv[p] as u32 * inv + 127) / 255) as u8;
                row_uv[p + 1] =
                    ((row_uv[p + 1] as u32 * m + row_bguv[p + 1] as u32 * inv + 127) / 255) as u8;
            }
            cx += 1;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn composite_nv12_color(
    y_plane: &mut [u8],
    y_stride: usize,
    uv_plane: &mut [u8],
    uv_stride: usize,
    yuv: (u8, u8, u8),
    lut: &[u8],
    w: usize,
    h: usize,
    fgr: Option<(&[u8], usize, usize)>,
) {
    if w == 0 || h == 0 {
        return;
    }
    let (cy_val, cu_val, cv_val) = yuv;
    for y in 0..h {
        let row_lut = &lut[y * w..(y + 1) * w];
        let row_y = &mut y_plane[y * y_stride..y * y_stride + w];
        let fy = fgr.map(|(_, _, fh)| (y * fh / h).min(fh - 1));
        let mut x = 0usize;
        while x < w {
            if x + 8 <= w {
                let word = u64::from_ne_bytes(row_lut[x..x + 8].try_into().unwrap());
                if word == u64::MAX {
                    x += 8;
                    continue;
                }
                if word == 0 {
                    row_y[x..x + 8].fill(cy_val);
                    x += 8;
                    continue;
                }
            }
            let end = (x + 8).min(w);
            while x < end {
                let m = row_lut[x];
                if m == 255 {
                    x += 1;
                    continue;
                }
                if m == 0 {
                    row_y[x] = cy_val;
                    x += 1;
                    continue;
                }
                let m = m as u32;
                let inv = 255 - m;
                let fg_y = if let (Some((fgr_rgb, fw, _)), Some(fy)) = (fgr, fy) {
                    let fx = (x * fw / w).min(fw - 1);
                    let fp = (fy * fw + fx) * 3;
                    let (fgr_y, _, _) =
                        rgb_to_yuv_bt709(fgr_rgb[fp], fgr_rgb[fp + 1], fgr_rgb[fp + 2]);
                    (row_y[x] as u32 * m + fgr_y as u32 * inv + 127) / 255
                } else {
                    row_y[x] as u32
                };
                row_y[x] = ((fg_y * m + cy_val as u32 * inv + 127) / 255) as u8;
                x += 1;
            }
        }
    }
    let cw = w / 2;
    let ch = h / 2;
    for cy in 0..ch {
        let row_lut = &lut[(cy * 2) * w..(cy * 2 + 1) * w];
        let row_uv = &mut uv_plane[cy * uv_stride..cy * uv_stride + cw * 2];
        let fy = fgr.map(|(_, _, fh)| ((cy * 2) * fh / h).min(fh - 1));
        for cx in 0..cw {
            let m = row_lut[cx * 2];
            if m == 255 {
                continue;
            }
            let p = cx * 2;
            if m == 0 {
                row_uv[p] = cu_val;
                row_uv[p + 1] = cv_val;
                continue;
            }
            let m = m as u32;
            let inv = 255 - m;
            if let (Some((fgr_rgb, fw, _)), Some(fy)) = (fgr, fy) {
                let fx = ((cx * 2) * fw / w).min(fw - 1);
                let fp = (fy * fw + fx) * 3;
                let (_, fgr_u, fgr_v) =
                    rgb_to_yuv_bt709(fgr_rgb[fp], fgr_rgb[fp + 1], fgr_rgb[fp + 2]);
                let cu = (row_uv[p] as u32 * m + fgr_u as u32 * inv + 127) / 255;
                let cv = (row_uv[p + 1] as u32 * m + fgr_v as u32 * inv + 127) / 255;
                row_uv[p] = ((cu * m + cu_val as u32 * inv + 127) / 255) as u8;
                row_uv[p + 1] = ((cv * m + cv_val as u32 * inv + 127) / 255) as u8;
            } else {
                row_uv[p] = ((row_uv[p] as u32 * m + cu_val as u32 * inv + 127) / 255) as u8;
                row_uv[p + 1] =
                    ((row_uv[p + 1] as u32 * m + cv_val as u32 * inv + 127) / 255) as u8;
            }
        }
    }
}

/// `out = fg·m + bg·(1-m)` against a background at frame size, with optional
/// RVM foreground color decontamination on semi-transparent boundary pixels.
/// Fast path scans `lut` in 8-pixel chunks: skips solid foreground runs and
/// uses slice `memcpy` (`copy_from_slice`) for contiguous background spans.
fn composite_full(
    fg: &mut [u8],
    bg: &[u8],
    lut: &[u8],
    w: usize,
    h: usize,
    fgr: Option<(&[u8], usize, usize)>,
) {
    if w == 0 || h == 0 {
        return;
    }
    for y in 0..h {
        let row_lut = &lut[y * w..(y + 1) * w];
        let row_fg = &mut fg[y * w * 4..(y + 1) * w * 4];
        let row_bg = &bg[y * w * 4..(y + 1) * w * 4];
        let fy = fgr.map(|(_, _, fh)| (y * fh / h).min(fh - 1));

        let mut x = 0usize;
        while x < w {
            if x + 8 <= w {
                let word = u64::from_ne_bytes(row_lut[x..x + 8].try_into().unwrap());
                if word == u64::MAX {
                    x += 8;
                    continue;
                }
                if word == 0 {
                    let start = x;
                    x += 8;
                    while x + 8 <= w
                        && u64::from_ne_bytes(row_lut[x..x + 8].try_into().unwrap()) == 0
                    {
                        x += 8;
                    }
                    while x < w && row_lut[x] == 0 {
                        x += 1;
                    }
                    row_fg[start * 4..x * 4].copy_from_slice(&row_bg[start * 4..x * 4]);
                    continue;
                }
            }
            let end = (x + 8).min(w);
            while x < end {
                let m = row_lut[x];
                if m == 255 {
                    x += 1;
                    continue;
                }
                let p = x * 4;
                if m == 0 {
                    row_fg[p..p + 4].copy_from_slice(&row_bg[p..p + 4]);
                    x += 1;
                    continue;
                }
                let m = m as u32;
                let inv = 255 - m;
                if let (Some((fgr_rgb, fw, _)), Some(fy)) = (fgr, fy) {
                    let fx = (x * fw / w).min(fw - 1);
                    let fp = (fy * fw + fx) * 3;
                    for c in 0..3 {
                        let clean_fg = (row_fg[p + c] as u32 * m
                            + fgr_rgb[fp + c] as u32 * inv
                            + 127)
                            / 255;
                        row_fg[p + c] =
                            ((clean_fg * m + row_bg[p + c] as u32 * inv + 127) / 255) as u8;
                    }
                } else {
                    for c in 0..3 {
                        row_fg[p + c] = ((row_fg[p + c] as u32 * m
                            + row_bg[p + c] as u32 * inv
                            + 127)
                            / 255) as u8;
                    }
                }
                x += 1;
            }
        }
    }
}

/// Composite a solid color behind the subject, with optional RVM edge decontamination.
fn composite_color(
    fg: &mut [u8],
    color: [u8; 4],
    lut: &[u8],
    w: usize,
    h: usize,
    fgr: Option<(&[u8], usize, usize)>,
) {
    if w == 0 || h == 0 {
        return;
    }
    for y in 0..h {
        let row_lut = &lut[y * w..(y + 1) * w];
        let row_fg = &mut fg[y * w * 4..(y + 1) * w * 4];
        let fy = fgr.map(|(_, _, fh)| (y * fh / h).min(fh - 1));

        let mut x = 0usize;
        while x < w {
            if x + 8 <= w {
                let word = u64::from_ne_bytes(row_lut[x..x + 8].try_into().unwrap());
                if word == u64::MAX {
                    x += 8;
                    continue;
                }
                if word == 0 {
                    for chunk in row_fg[x * 4..(x + 8) * 4].chunks_exact_mut(4) {
                        chunk.copy_from_slice(&color);
                    }
                    x += 8;
                    continue;
                }
            }
            let end = (x + 8).min(w);
            while x < end {
                let m = row_lut[x];
                if m == 255 {
                    x += 1;
                    continue;
                }
                let p = x * 4;
                if m == 0 {
                    row_fg[p..p + 4].copy_from_slice(&color);
                    x += 1;
                    continue;
                }
                let m = m as u32;
                let inv = 255 - m;
                if let (Some((fgr_rgb, fw, _)), Some(fy)) = (fgr, fy) {
                    let fx = (x * fw / w).min(fw - 1);
                    let fp = (fy * fw + fx) * 3;
                    for c in 0..3 {
                        let clean_fg = (row_fg[p + c] as u32 * m
                            + fgr_rgb[fp + c] as u32 * inv
                            + 127)
                            / 255;
                        row_fg[p + c] = ((clean_fg * m + color[c] as u32 * inv + 127) / 255) as u8;
                    }
                } else {
                    for c in 0..3 {
                        row_fg[p + c] =
                            ((row_fg[p + c] as u32 * m + color[c] as u32 * inv + 127) / 255) as u8;
                    }
                }
                x += 1;
            }
        }
    }
}

/// Composite the low-res blurred background behind the subject, upsampling
/// it on the fly. `low` is premultiplied by background weight (see
/// `downsample_masked`), so `rgb·255/alpha` is the background's own color;
/// where alpha is 0 the pixel is deep inside the subject and keeps its own.
#[allow(clippy::too_many_arguments)]
pub(crate) fn composite_low(
    fg: &mut [u8],
    low: &[u8],
    lw: usize,
    lh: usize,
    scale: usize,
    lut: &[u8],
    w: usize,
    h: usize,
) {
    let inv = 1.0 / scale as f32;
    for y in 0..h {
        let sv = (y as f32 + 0.5) * inv - 0.5;
        for x in 0..w {
            let m = lut[y * w + x];
            if m == 255 {
                continue;
            }
            let su = (x as f32 + 0.5) * inv - 0.5;
            let mut s = [0u8; 4];
            sample_bilinear(low, lw, lh, su, sv, &mut s);
            let wbg = s[3] as u32;
            let p = (y * w + x) * 4;
            let m = m as u32;
            for c in 0..3 {
                let bg = (s[c] as u32 * 255)
                    .checked_div(wbg)
                    .map_or(fg[p + c] as u32, |v| v.min(255));
                fg[p + c] = ((fg[p + c] as u32 * m + bg * (255 - m) + 127) / 255) as u8;
            }
        }
    }
}

/// Load a background (`#RRGGBB` solid color or image file) as tight RGBA bytes
/// for GPU texture upload. Solid colors return a `1x1` texture; images are
/// bilinear-resized only when larger than `(target_w, target_h)`.
pub fn load_background_rgba(path: &str, target_w: usize, target_h: usize) -> Option<(Vec<u8>, usize, usize)> {
    if path.is_empty() {
        return None;
    }
    if let Some(color) = path.strip_prefix('#').and_then(parse_hex_color) {
        return Some((color.to_vec(), 1, 1));
    }
    match image::ImageReader::open(path).and_then(|r| {
        r.decode()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }) {
        Ok(img) => {
            let rgba = if img.width() as usize != target_w || img.height() as usize != target_h {
                img.resize_exact(
                    target_w as u32,
                    target_h as u32,
                    image::imageops::FilterType::Triangle,
                )
                .to_rgba8()
            } else {
                img.to_rgba8()
            };
            let (w, h) = (rgba.width() as usize, rgba.height() as usize);
            Some((rgba.into_raw(), w, h))
        }
        Err(err) => {
            warn!(%err, path, "failed to load background image for GPU");
            None
        }
    }
}

/// `#RRGGBB` → RGBA bytes.
fn parse_hex_color(hex: &str) -> Option<[u8; 4]> {
    if !hex.is_ascii() || hex.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b, 255])
}

/// Decode an image file and nearest-neighbor rescale it to `w`×`h` RGBA.
fn load_image_rgba(path: &str, w: usize, h: usize) -> anyhow::Result<Vec<u8>> {
    let src = image::ImageReader::open(path)?.decode()?.to_rgba8();
    let (sw, sh) = (src.width() as usize, src.height() as usize);
    anyhow::ensure!(sw > 0 && sh > 0, "empty background image");
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        let sy = (y * sh / h).min(sh - 1);
        for x in 0..w {
            let sx = (x * sw / w).min(sw - 1);
            let sp = (sy * sw + sx) * 4;
            let dp = (y * w + x) * 4;
            out[dp..dp + 3].copy_from_slice(&src.as_raw()[sp..sp + 3]);
            out[dp + 3] = 255;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hex_color_handles_multi_byte_utf8_without_panicking() {
        assert_eq!("€€".len(), 6);
        assert_eq!(parse_hex_color("€€"), None);
        assert_eq!(parse_hex_color("ff0080"), Some([255, 0, 128, 255]));
        assert_eq!(parse_hex_color("ff00"), None);
    }
}
