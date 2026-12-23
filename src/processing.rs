//! High-speed multi-threaded native Rust NV12 -> bottom-up RGBA frame processor, color LUT, standby cards, and JPEG preview.

use crate::h264::Nv12Frame;
use crate::state::Settings;
use image::codecs::jpeg::JpegEncoder;
use image::ColorType;
use std::io::Cursor;

struct ColorAdjust {
    use_lut: bool,
    use_sat: bool,
    lut_r: [u8; 256],
    lut_g: [u8; 256],
    lut_b: [u8; 256],
    sat_fp: i32, // fixed-point 8-bit (256 = 1.0)
}

impl ColorAdjust {
    fn from_settings(s: &Settings) -> Self {
        let use_lut = s.brightness.abs() > 0.05
            || (s.contrast - 1.0).abs() > 0.005
            || s.warmth.abs() > 0.05;
        let use_sat = (s.saturation - 1.0).abs() > 0.01;

        let mut lut_r = [0u8; 256];
        let mut lut_g = [0u8; 256];
        let mut lut_b = [0u8; 256];
        if use_lut {
            for i in 0..256 {
                let base = (i as f32 - 128.0) * s.contrast + 128.0 + s.brightness;
                lut_r[i] = (base + s.warmth).clamp(0.0, 255.0) as u8;
                lut_g[i] = (base + s.warmth * 0.15).clamp(0.0, 255.0) as u8;
                lut_b[i] = (base - s.warmth).clamp(0.0, 255.0) as u8;
            }
        }
        Self {
            use_lut,
            use_sat,
            lut_r,
            lut_g,
            lut_b,
            sat_fp: (s.saturation * 256.0).round() as i32,
        }
    }

    #[inline(always)]
    fn apply(&self, mut r: u8, mut g: u8, mut b: u8) -> (u8, u8, u8) {
        if self.use_lut {
            r = self.lut_r[r as usize];
            g = self.lut_g[g as usize];
            b = self.lut_b[b as usize];
        }
        if self.use_sat {
            let luma = (77 * r as i32 + 150 * g as i32 + 29 * b as i32) >> 8;
            let nr = luma + (((r as i32 - luma) * self.sat_fp) >> 8);
            let ng = luma + (((g as i32 - luma) * self.sat_fp) >> 8);
            let nb = luma + (((b as i32 - luma) * self.sat_fp) >> 8);
            r = nr.clamp(0, 255) as u8;
            g = ng.clamp(0, 255) as u8;
            b = nb.clamp(0, 255) as u8;
        }
        (r, g, b)
    }
}

#[inline(always)]
fn chroma_offsets(u: u8, v: u8) -> (i32, i32, i32) {
    let d = u as i32 - 128;
    let e = v as i32 - 128;
    (409 * e + 128, -100 * d - 208 * e + 128, 516 * d + 128)
}

#[inline(always)]
fn yuv_with_chroma(y: u8, cr: i32, cg: i32, cb: i32) -> (u8, u8, u8) {
    let c298 = 298 * (y as i32 - 16).max(0);
    let r = ((c298 + cr) >> 8).clamp(0, 255) as u8;
    let g = ((c298 + cg) >> 8).clamp(0, 255) as u8;
    let b = ((c298 + cb) >> 8).clamp(0, 255) as u8;
    (r, g, b)
}

#[inline(always)]
fn yuv_to_rgb(y: u8, u: u8, v: u8) -> (u8, u8, u8) {
    let (cr, cg, cb) = chroma_offsets(u, v);
    yuv_with_chroma(y, cr, cg, cb)
}

#[inline(always)]
fn write_rgba(dst: &mut [u8], offset: usize, r: u8, g: u8, b: u8) {
    dst[offset] = r;
    dst[offset + 1] = g;
    dst[offset + 2] = b;
    dst[offset + 3] = 255;
}

fn worker_count(out_h: usize) -> usize {
    if out_h < 256 {
        return 1;
    }
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 6))
        .unwrap_or(4)
}

/// Multi-threaded 1:1 0° NV12 -> bottom-up RGBA strip converter.
fn convert_1to1_rot0_strip(
    data: &[u8],
    stride: usize,
    uv_base: usize,
    out_w: usize,
    out_h: usize,
    bot_y0: usize,
    chunk: &mut [u8],
) {
    let row_bytes = out_w * 4;
    let rows = chunk.len() / row_bytes;
    for r in 0..rows {
        let dy = out_h - 1 - (bot_y0 + r);
        let dst_row = &mut chunk[r * row_bytes..(r + 1) * row_bytes];
        let y_row = &data[dy * stride..dy * stride + out_w];
        let uv_row = &data[uv_base + (dy >> 1) * stride..uv_base + (dy >> 1) * stride + out_w];
        let mut x = 0;
        while x + 1 < out_w {
            let (cr, cg, cb) = chroma_offsets(uv_row[x], uv_row[x + 1]);
            let (r0, g0, b0) = yuv_with_chroma(y_row[x], cr, cg, cb);
            let (r1, g1, b1) = yuv_with_chroma(y_row[x + 1], cr, cg, cb);
            let o = x * 4;
            write_rgba(dst_row, o, r0, g0, b0);
            write_rgba(dst_row, o + 4, r1, g1, b1);
            x += 2;
        }
    }
}

/// Multi-threaded 1:1 90°/270° cache-tiled 2x2-chroma NV12 -> bottom-up RGBA converter.
/// Shares each (U, V) load and chroma math across all 4 pixels in each 2x2 block inside 16x16 L1 tiles!
fn convert_1to1_rot90_270_strip(
    data: &[u8],
    raw_w: usize,
    raw_h: usize,
    stride: usize,
    uv_base: usize,
    out_w: usize,
    out_h: usize,
    rot90: bool,
    bot_y0: usize,
    chunk: &mut [u8],
) {
    const TILE: usize = 16;
    let row_bytes = out_w * 4;
    let rows = chunk.len() / row_bytes; // Always even (strip_rows & out_h are even)

    let mut tr = 0;
    while tr < rows {
        let tr_end = (tr + TILE).min(rows);
        let mut tx = 0;
        while tx < out_w {
            let tx_end = (tx + TILE).min(out_w);
            let mut r = tr;
            while r + 1 < tr_end {
                let bot0 = bot_y0 + r;
                // bot0 is even -> dy_hi is odd; bot0+1 is odd -> dy_lo = dy_hi - 1 is even
                let dy_hi = out_h - 1 - bot0;
                let dy_lo = dy_hi - 1;

                let (row_hi, row_lo) = {
                    let two_rows = &mut chunk[r * row_bytes..(r + 2) * row_bytes];
                    two_rows.split_at_mut(row_bytes)
                };

                if rot90 {
                    // 90° CW: sx_lo = dy_lo (even), sx_hi = dy_hi (odd); sy0 = raw_h-1-dx (odd), sy1 = sy0-1 (even)
                    let sx_lo = dy_lo;
                    let sx_hi = dy_hi;
                    let mut dx = tx;
                    while dx + 1 < tx_end {
                        let sy0 = raw_h - 1 - dx;
                        let sy1 = sy0 - 1;
                        let uv_idx = uv_base + (sy1 >> 1) * stride + sx_lo;
                        let (cr, cg, cb) = chroma_offsets(data[uv_idx], data[uv_idx + 1]);

                        let y_off0 = sy0 * stride;
                        let y_off1 = sy1 * stride;
                        let (r00, g00, b00) = yuv_with_chroma(data[y_off0 + sx_lo], cr, cg, cb);
                        let (r01, g01, b01) = yuv_with_chroma(data[y_off0 + sx_hi], cr, cg, cb);
                        let (r10, g10, b10) = yuv_with_chroma(data[y_off1 + sx_lo], cr, cg, cb);
                        let (r11, g11, b11) = yuv_with_chroma(data[y_off1 + sx_hi], cr, cg, cb);

                        let o0 = dx * 4;
                        let o1 = o0 + 4;
                        write_rgba(row_lo, o0, r00, g00, b00);
                        write_rgba(row_hi, o0, r01, g01, b01);
                        write_rgba(row_lo, o1, r10, g10, b10);
                        write_rgba(row_hi, o1, r11, g11, b11);
                        dx += 2;
                    }
                } else {
                    // 270° CW: sx_hi = raw_w-1-dy_lo (odd), sx_lo = sx_hi-1 (even); sy0 = dx (even), sy1 = dx+1 (odd)
                    let sx_hi = raw_w - 1 - dy_lo;
                    let sx_lo = sx_hi - 1;
                    let mut dx = tx;
                    while dx + 1 < tx_end {
                        let sy0 = dx;
                        let sy1 = dx + 1;
                        let uv_idx = uv_base + (sy0 >> 1) * stride + sx_lo;
                        let (cr, cg, cb) = chroma_offsets(data[uv_idx], data[uv_idx + 1]);

                        let y_off0 = sy0 * stride;
                        let y_off1 = sy1 * stride;
                        let (r00, g00, b00) = yuv_with_chroma(data[y_off0 + sx_lo], cr, cg, cb);
                        let (r01, g01, b01) = yuv_with_chroma(data[y_off0 + sx_hi], cr, cg, cb);
                        let (r10, g10, b10) = yuv_with_chroma(data[y_off1 + sx_lo], cr, cg, cb);
                        let (r11, g11, b11) = yuv_with_chroma(data[y_off1 + sx_hi], cr, cg, cb);

                        let o0 = dx * 4;
                        let o1 = o0 + 4;
                        write_rgba(row_hi, o0, r00, g00, b00);
                        write_rgba(row_lo, o0, r01, g01, b01);
                        write_rgba(row_hi, o1, r10, g10, b10);
                        write_rgba(row_lo, o1, r11, g11, b11);
                        dx += 2;
                    }
                }
                r += 2;
            }
            tx += TILE;
        }
        tr += TILE;
    }
}

/// Transform NV12 frame straight into UnityCapture bottom-up RGBA buffer `(out_width * out_height * 4)`.
/// Multi-threaded single-pass: handles rotation (0/90/180/270), mirror, cover/contain, digital zoom+pan, and color LUT.
pub fn process_nv12_to_rgba_bottom_up(frame: &Nv12Frame, settings: &Settings, out: &mut Vec<u8>) {
    let out_w = settings.out_width as usize;
    let out_h = settings.out_height as usize;
    let total = out_w * out_h * 4;
    if out.len() != total {
        out.resize(total, 255);
    }

    let raw_w = frame.width as usize;
    let raw_h = frame.height as usize;
    let stride = frame.stride as usize;
    let uv_base = stride * frame.y_rows as usize;
    if raw_w == 0 || raw_h == 0 || stride < raw_w || uv_base + stride * (raw_h / 2) > frame.data.len()
    {
        out.fill(0);
        return;
    }

    let rot = settings.rotation.rem_euclid(360);
    let (eff_w, eff_h) = if rot == 90 || rot == 270 {
        (raw_h, raw_w)
    } else {
        (raw_w, raw_h)
    };

    let color = ColorAdjust::from_settings(settings);
    let has_color = color.use_lut || color.use_sat;
    let data = &frame.data;
    let n_workers = worker_count(out_h);

    // Fast path 1: 1:1 0° rotation, no mirror, 1.0x zoom, exact same dimensions, no color edits
    if rot == 0
        && !settings.mirror_h
        && !settings.mirror_v
        && settings.zoom <= 1.001
        && raw_w == out_w
        && raw_h == out_h
        && !has_color
    {
        if n_workers == 1 {
            convert_1to1_rot0_strip(data, stride, uv_base, out_w, out_h, 0, out);
        } else {
            let strip_rows = (out_h + n_workers - 1) / n_workers;
            let row_bytes = out_w * 4;
            std::thread::scope(|s| {
                for (idx, chunk) in out.chunks_mut(strip_rows * row_bytes).enumerate() {
                    let bot_y0 = idx * strip_rows;
                    s.spawn(move || {
                        convert_1to1_rot0_strip(data, stride, uv_base, out_w, out_h, bot_y0, chunk);
                    });
                }
            });
        }
        return;
    }

    // Fast path 2: 1:1 90°/270° rotation, no mirror, 1.0x zoom, exact same dimensions, no color edits
    // (Primary iPhone/Android portrait-sensor -> landscape 1080p60/4K60 path!)
    if (rot == 90 || rot == 270)
        && !settings.mirror_h
        && !settings.mirror_v
        && settings.zoom <= 1.001
        && eff_w == out_w
        && eff_h == out_h
        && (raw_w & 1) == 0
        && (raw_h & 1) == 0
        && !has_color
    {
        let rot90 = rot == 90;
        if n_workers == 1 {
            convert_1to1_rot90_270_strip(
                data, raw_w, raw_h, stride, uv_base, out_w, out_h, rot90, 0, out,
            );
        } else {
            // Even strip_rows keeps every 2x2 chroma block inside one thread's slice!
            let strip_rows = (((out_h + n_workers - 1) / n_workers) + 1) & !1;
            let row_bytes = out_w * 4;
            std::thread::scope(|s| {
                for (idx, chunk) in out.chunks_mut(strip_rows * row_bytes).enumerate() {
                    let bot_y0 = idx * strip_rows;
                    s.spawn(move || {
                        convert_1to1_rot90_270_strip(
                            data, raw_w, raw_h, stride, uv_base, out_w, out_h, rot90, bot_y0, chunk,
                        );
                    });
                }
            });
        }
        return;
    }

    // General path: handles arbitrary scale, zoom/pan, contain bars, mirror, 0/90/180/270, and color LUT
    let target_ratio = out_w as f32 / out_h as f32;
    let src_ratio = eff_w as f32 / eff_h as f32;

    let (dst_x0, dst_y0, dst_w, dst_h, crop_x0, crop_y0, crop_w, crop_h) =
        if settings.fit_mode == "contain" && settings.zoom <= 1.001 {
            for px in out.chunks_exact_mut(4) {
                px[0] = 14;
                px[1] = 14;
                px[2] = 14;
                px[3] = 255;
            }
            let (fw, fh) = if src_ratio > target_ratio {
                (out_w, ((out_w as f32 / src_ratio).round() as usize).clamp(2, out_h))
            } else {
                (((out_h as f32 * src_ratio).round() as usize).clamp(2, out_w), out_h)
            };
            let x0 = (out_w - fw) / 2;
            let y0 = (out_h - fh) / 2;
            (x0, y0, fw, fh, 0.0f32, 0.0f32, eff_w as f32, eff_h as f32)
        } else {
            let (base_w, base_h) = if src_ratio > target_ratio {
                (eff_h as f32 * target_ratio, eff_h as f32)
            } else {
                (eff_w as f32, eff_w as f32 / target_ratio)
            };
            let zoom = settings.zoom.max(1.0);
            let cw = (base_w / zoom).clamp(16.0, eff_w as f32);
            let ch = (base_h / zoom).clamp(16.0, eff_h as f32);
            let max_dx = (eff_w as f32 - cw).max(0.0);
            let max_dy = (eff_h as f32 - ch).max(0.0);
            let cx0 =
                ((eff_w as f32 - cw) * 0.5 + settings.pan_x * max_dx * 0.5).clamp(0.0, max_dx);
            let cy0 =
                ((eff_h as f32 - ch) * 0.5 + settings.pan_y * max_dy * 0.5).clamp(0.0, max_dy);
            (0, 0, out_w, out_h, cx0, cy0, cw, ch)
        };

    // Precompute X & Y mapping tables
    let mut map_ex = Vec::with_capacity(dst_w);
    let mut map_ey = Vec::with_capacity(dst_h);
    let scale_x = crop_w / dst_w as f32;
    let scale_y = crop_h / dst_h as f32;
    for dx in 0..dst_w {
        let mut ex = (crop_x0 + (dx as f32 + 0.5) * scale_x) as usize;
        if ex >= eff_w {
            ex = eff_w - 1;
        }
        if settings.mirror_h {
            ex = eff_w - 1 - ex;
        }
        map_ex.push(ex);
    }
    for dy_rel in 0..dst_h {
        let mut ey = (crop_y0 + (dy_rel as f32 + 0.5) * scale_y) as usize;
        if ey >= eff_h {
            ey = eff_h - 1;
        }
        if settings.mirror_v {
            ey = eff_h - 1 - ey;
        }
        map_ey.push(ey);
    }

    let color_ref = &color;
    let map_ex_ref = &map_ex;
    let map_ey_ref = &map_ey;
    let row_bytes = out_w * 4;

    let process_strip = move |bot_y0: usize, chunk: &mut [u8]| {
        let chunk_rows = chunk.len() / row_bytes;
        if rot == 90 || rot == 270 {
            const TILE: usize = 16;
            let rot90 = rot == 90;
            let mut tr = 0;
            while tr < chunk_rows {
                let tr_end = (tr + TILE).min(chunk_rows);
                let mut tx = 0;
                while tx < dst_w {
                    let tx_end = (tx + TILE).min(dst_w);
                    for r in tr..tr_end {
                        let dy = out_h - 1 - (bot_y0 + r);
                        if dy < dst_y0 || dy >= dst_y0 + dst_h {
                            continue;
                        }
                        let ey = map_ey_ref[dy - dst_y0];
                        let sx = if rot90 { ey } else { raw_w - 1 - ey };
                        let sx_even = sx & !1;
                        let dst_row = &mut chunk[r * row_bytes + dst_x0 * 4..r * row_bytes + (dst_x0 + dst_w) * 4];
                        if has_color {
                            for dx_rel in tx..tx_end {
                                let ex = map_ex_ref[dx_rel];
                                let sy = if rot90 { raw_h - 1 - ex } else { ex };
                                let uv_idx = uv_base + (sy >> 1) * stride + sx_even;
                                let (r0, g0, b0) = yuv_to_rgb(data[sy * stride + sx], data[uv_idx], data[uv_idx + 1]);
                                let (r0, g0, b0) = color_ref.apply(r0, g0, b0);
                                write_rgba(dst_row, dx_rel * 4, r0, g0, b0);
                            }
                        } else {
                            for dx_rel in tx..tx_end {
                                let ex = map_ex_ref[dx_rel];
                                let sy = if rot90 { raw_h - 1 - ex } else { ex };
                                let uv_idx = uv_base + (sy >> 1) * stride + sx_even;
                                let (r0, g0, b0) = yuv_to_rgb(data[sy * stride + sx], data[uv_idx], data[uv_idx + 1]);
                                write_rgba(dst_row, dx_rel * 4, r0, g0, b0);
                            }
                        }
                    }
                    tx += TILE;
                }
                tr += TILE;
            }
            return;
        }

        for r in 0..chunk_rows {
            let dy = out_h - 1 - (bot_y0 + r);
            if dy < dst_y0 || dy >= dst_y0 + dst_h {
                continue;
            }
            let ey = map_ey_ref[dy - dst_y0];
            let dst_row = &mut chunk[r * row_bytes + dst_x0 * 4..r * row_bytes + (dst_x0 + dst_w) * 4];
            match rot {
                0 => {
                    let y_off = ey * stride;
                    let uv_off = uv_base + (ey >> 1) * stride;
                    if has_color {
                        for (dx_rel, &ex) in map_ex_ref.iter().enumerate() {
                            let uv_idx = uv_off + (ex & !1);
                            let (r0, g0, b0) = yuv_to_rgb(data[y_off + ex], data[uv_idx], data[uv_idx + 1]);
                            let (r0, g0, b0) = color_ref.apply(r0, g0, b0);
                            write_rgba(dst_row, dx_rel * 4, r0, g0, b0);
                        }
                    } else {
                        for (dx_rel, &ex) in map_ex_ref.iter().enumerate() {
                            let uv_idx = uv_off + (ex & !1);
                            let (r0, g0, b0) = yuv_to_rgb(data[y_off + ex], data[uv_idx], data[uv_idx + 1]);
                            write_rgba(dst_row, dx_rel * 4, r0, g0, b0);
                        }
                    }
                }
                180 => {
                    let sy = raw_h - 1 - ey;
                    let y_off = sy * stride;
                    let uv_off = uv_base + (sy >> 1) * stride;
                    if has_color {
                        for (dx_rel, &ex) in map_ex_ref.iter().enumerate() {
                            let sx = raw_w - 1 - ex;
                            let uv_idx = uv_off + (sx & !1);
                            let (r0, g0, b0) = yuv_to_rgb(data[y_off + sx], data[uv_idx], data[uv_idx + 1]);
                            let (r0, g0, b0) = color_ref.apply(r0, g0, b0);
                            write_rgba(dst_row, dx_rel * 4, r0, g0, b0);
                        }
                    } else {
                        for (dx_rel, &ex) in map_ex_ref.iter().enumerate() {
                            let sx = raw_w - 1 - ex;
                            let uv_idx = uv_off + (sx & !1);
                            let (r0, g0, b0) = yuv_to_rgb(data[y_off + sx], data[uv_idx], data[uv_idx + 1]);
                            write_rgba(dst_row, dx_rel * 4, r0, g0, b0);
                        }
                    }
                }
                _ => {}
            }
        }
    };

    if n_workers == 1 {
        process_strip(0, out);
    } else {
        let strip_rows = (out_h + n_workers - 1) / n_workers;
        std::thread::scope(|s| {
            for (idx, chunk) in out.chunks_mut(strip_rows * row_bytes).enumerate() {
                let bot_y0 = idx * strip_rows;
                let f = &process_strip;
                s.spawn(move || f(bot_y0, chunk));
            }
        });
    }
}

/// Downscale a bottom-up RGBA frame to top-down RGB24 JPEG for the dashboard live preview.
pub fn encode_preview_jpeg_from_bottom_up_rgba(
    rgba_bottom_up: &[u8],
    width: u32,
    height: u32,
    max_width: u32,
    quality: u8,
) -> Option<Vec<u8>> {
    let w = width as usize;
    let h = height as usize;
    if rgba_bottom_up.len() < w * h * 4 || w == 0 || h == 0 {
        return None;
    }

    let dst_w = (width.min(max_width) as usize).max(2);
    let dst_h = (((height as f32) * (dst_w as f32 / width as f32)).round() as usize).max(2);

    let mut rgb = vec![0u8; dst_w * dst_h * 3];
    let sx_step = w as f32 / dst_w as f32;
    let sy_step = h as f32 / dst_h as f32;

    for dy in 0..dst_h {
        let sy_top = ((dy as f32 + 0.5) * sy_step) as usize;
        let sy_bot = h - 1 - sy_top.min(h - 1);
        let src_row = &rgba_bottom_up[sy_bot * w * 4..(sy_bot + 1) * w * 4];
        let dst_row = &mut rgb[dy * dst_w * 3..(dy + 1) * dst_w * 3];
        for dx in 0..dst_w {
            let sx = (((dx as f32 + 0.5) * sx_step) as usize).min(w - 1);
            let si = sx * 4;
            let di = dx * 3;
            dst_row[di] = src_row[si];
            dst_row[di + 1] = src_row[si + 1];
            dst_row[di + 2] = src_row[si + 2];
        }
    }

    let mut out = Vec::with_capacity(48 * 1024);
    let mut enc = JpegEncoder::new_with_quality(Cursor::new(&mut out), quality);
    enc.encode(&rgb, dst_w as u32, dst_h as u32, ColorType::Rgb8.into())
        .ok()?;
    Some(out)
}

/// Render a clean dark geometric standby/pause card as bottom-up RGBA (no system font deps needed).
pub fn render_status_card_rgba_bottom_up(width: u32, height: u32, accent: [u8; 3]) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut buf = vec![0u8; w * h * 4];

    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    let r = (w.min(h) as f32 * 0.085).max(36.0);
    let r_outer = r + 20.0;
    let r_inner = r * 0.44;
    let r_dot = r * 0.17;

    for y_top in 0..h {
        let y_bot = h - 1 - y_top;
        let dy = y_top as f32 - cy;
        let row = &mut buf[y_bot * w * 4..(y_bot + 1) * w * 4];
        for x in 0..w {
            let dx = x as f32 - cx;
            let dist = (dx * dx + dy * dy).sqrt();

            let (cr, cg, cb) = if dist <= r_dot {
                (accent[0], accent[1], accent[2])
            } else if (dist - r_inner).abs() <= 2.5 {
                (accent[0], accent[1], accent[2])
            } else if (dist - r).abs() <= 2.5 {
                (accent[0], accent[1], accent[2])
            } else if dist < r {
                (22, 30, 46)
            } else if (dist - r_outer).abs() <= 1.8 {
                (34, 46, 68)
            } else {
                // Subtle dark vignette
                let v = (1.0 - (dist / (w.max(h) as f32 * 0.75)).min(1.0)) * 8.0;
                (11 + v as u8, 15 + v as u8, 22 + (v * 1.3) as u8)
            };

            let o = x * 4;
            row[o] = cr;
            row[o + 1] = cg;
            row[o + 2] = cb;
            row[o + 3] = 255;
        }
    }

    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_rot(frame: &Nv12Frame, rot: i32) -> Vec<u8> {
        let raw_w = frame.width as usize;
        let raw_h = frame.height as usize;
        let stride = frame.stride as usize;
        let uv_base = stride * frame.y_rows as usize;
        let (out_w, out_h) = (raw_h, raw_w);
        let mut out = vec![0u8; out_w * out_h * 4];
        for dy in 0..out_h {
            let dst_row_start = (out_h - 1 - dy) * out_w * 4;
            let sx = if rot == 90 { dy } else { raw_w - 1 - dy };
            let sx_even = sx & !1;
            for dx in 0..out_w {
                let sy = if rot == 90 { raw_h - 1 - dx } else { dx };
                let y = frame.data[sy * stride + sx];
                let uv = uv_base + (sy >> 1) * stride + sx_even;
                let (r, g, b) = yuv_to_rgb(y, frame.data[uv], frame.data[uv + 1]);
                let o = dst_row_start + dx * 4;
                out[o] = r;
                out[o + 1] = g;
                out[o + 2] = b;
                out[o + 3] = 255;
            }
        }
        out
    }

    #[test]
    fn fast_2x2_multithreaded_rot90_and_270_matches_reference_pixel_for_pixel() {
        // Non-multiple-of-16 dimensions matching real iPhone aspect ratio (268x380 -> 380x268, >256 rows so multi-threaded!)
        let w = 268u32;
        let h = 380u32;
        let stride = 288u32;
        let mut data = vec![0u8; (stride * h * 3 / 2) as usize];
        for y in 0..h as usize {
            for x in 0..w as usize {
                data[y * stride as usize + x] = ((x * 7 + y * 13 + 16) % 220 + 16) as u8;
            }
        }
        let uv_base = (stride * h) as usize;
        for y in 0..(h / 2) as usize {
            for x in (0..w as usize).step_by(2) {
                data[uv_base + y * stride as usize + x] = ((x * 3 + y * 5 + 40) % 180 + 30) as u8;
                data[uv_base + y * stride as usize + x + 1] = ((x * 11 + y * 2 + 60) % 180 + 30) as u8;
            }
        }
        let frame = Nv12Frame {
            width: w,
            height: h,
            stride,
            y_rows: h,
            data,
        };

        for rot in [90, 270] {
            let mut s = Settings::default();
            s.out_width = h;
            s.out_height = w;
            s.rotation = rot;
            let mut fast_out = Vec::new();
            process_nv12_to_rgba_bottom_up(&frame, &s, &mut fast_out);
            let ref_out = reference_rot(&frame, rot);
            assert_eq!(fast_out, ref_out, "Pixel mismatch on rot={rot}");
        }
    }
}
