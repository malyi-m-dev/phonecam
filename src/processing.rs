//! High-speed native Rust NV12 -> bottom-up RGBA frame processor, color LUT, standby cards, and JPEG preview.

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
fn yuv_to_rgb(y: u8, u: u8, v: u8) -> (u8, u8, u8) {
    // Fast BT.601 studio-swing integer conversion
    let c = (y as i32 - 16).max(0);
    let d = u as i32 - 128;
    let e = v as i32 - 128;
    let c298 = 298 * c + 128;
    let r = ((c298 + 409 * e) >> 8).clamp(0, 255) as u8;
    let g = ((c298 - 100 * d - 208 * e) >> 8).clamp(0, 255) as u8;
    let b = ((c298 + 516 * d) >> 8).clamp(0, 255) as u8;
    (r, g, b)
}

/// Transform NV12 frame straight into UnityCapture bottom-up RGBA buffer `(out_width * out_height * 4)`.
/// Single-pass: handles rotation (0/90/180/270), mirror, cover/contain, digital zoom+pan, and color LUT.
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
    if raw_w == 0 || raw_h == 0 || uv_base + stride * (raw_h / 2) > frame.data.len() {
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

    // Ultra-fast 1:1 path: 0° rotation, no mirror, 1.0x zoom, exact same dimensions, no color edits!
    if rot == 0
        && !settings.mirror_h
        && !settings.mirror_v
        && settings.zoom <= 1.001
        && raw_w == out_w
        && raw_h == out_h
        && !has_color
    {
        for dy in 0..out_h {
            // UnityCapture expects bottom-up rows (dy=0 in top-down -> row out_h-1 in buffer)
            let dst_row = &mut out[(out_h - 1 - dy) * out_w * 4..(out_h - dy) * out_w * 4];
            let y_row = &data[dy * stride..dy * stride + raw_w];
            let uv_row = &data[uv_base + (dy >> 1) * stride..uv_base + (dy >> 1) * stride + raw_w];
            let mut x = 0;
            while x + 1 < out_w {
                let u = uv_row[x];
                let v = uv_row[x + 1];
                let (r0, g0, b0) = yuv_to_rgb(y_row[x], u, v);
                let (r1, g1, b1) = yuv_to_rgb(y_row[x + 1], u, v);
                let o = x * 4;
                dst_row[o] = r0;
                dst_row[o + 1] = g0;
                dst_row[o + 2] = b0;
                dst_row[o + 3] = 255;
                dst_row[o + 4] = r1;
                dst_row[o + 5] = g1;
                dst_row[o + 6] = b1;
                dst_row[o + 7] = 255;
                x += 2;
            }
        }
        return;
    }

    // Compute destination active region & source crop rectangle in rotated-image coordinates (eff_w x eff_h)
    let target_ratio = out_w as f32 / out_h as f32;
    let src_ratio = eff_w as f32 / eff_h as f32;

    let (dst_x0, dst_y0, dst_w, dst_h, crop_x0, crop_y0, crop_w, crop_h) =
        if settings.fit_mode == "contain" && settings.zoom <= 1.001 {
            // Fill dark bars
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
            let cx0 = ((eff_w as f32 - cw) * 0.5 + settings.pan_x * max_dx * 0.5).clamp(0.0, max_dx);
            let cy0 = ((eff_h as f32 - ch) * 0.5 + settings.pan_y * max_dy * 0.5).clamp(0.0, max_dy);
            (0, 0, out_w, out_h, cx0, cy0, cw, ch)
        };

    // Precompute X & Y mapping tables to avoid per-pixel float math and enable cache-tiled rotation!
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

    if rot == 90 || rot == 270 {
        // 16x16 cache-tiled transpose: keeps both NV12 source cache lines and RGBA dest rows hot in L1!
        const TILE: usize = 16;
        let rot90 = rot == 90;
        let mut ty = 0;
        while ty < dst_h {
            let ty_end = (ty + TILE).min(dst_h);
            let mut tx = 0;
            while tx < dst_w {
                let tx_end = (tx + TILE).min(dst_w);
                for dy_rel in ty..ty_end {
                    let ey = map_ey[dy_rel];
                    let sx = if rot90 { ey } else { raw_w - 1 - ey };
                    let sx_even = sx & !1;
                    let dy = dst_y0 + dy_rel;
                    let dst_row_start = (out_h - 1 - dy) * out_w * 4 + dst_x0 * 4;
                    for dx_rel in tx..tx_end {
                        let ex = map_ex[dx_rel];
                        let sy = if rot90 { raw_h - 1 - ex } else { ex };
                        let yv = data[sy * stride + sx];
                        let uv_idx = uv_base + (sy >> 1) * stride + sx_even;
                        let (mut r, mut g, mut b) = yuv_to_rgb(yv, data[uv_idx], data[uv_idx + 1]);
                        if has_color {
                            (r, g, b) = color.apply(r, g, b);
                        }
                        let o = dst_row_start + dx_rel * 4;
                        out[o] = r;
                        out[o + 1] = g;
                        out[o + 2] = b;
                        out[o + 3] = 255;
                    }
                }
                tx += TILE;
            }
            ty += TILE;
        }
        return;
    }

    for dy_rel in 0..dst_h {
        let dy = dst_y0 + dy_rel;
        let ey = map_ey[dy_rel];

        let dst_row_start = (out_h - 1 - dy) * out_w * 4 + dst_x0 * 4;
        let dst_row = &mut out[dst_row_start..dst_row_start + dst_w * 4];

        match rot {
            0 => {
                let y_off = ey * stride;
                let uv_off = uv_base + (ey >> 1) * stride;
                for (dx_rel, &ex) in map_ex.iter().enumerate() {
                    let yv = data[y_off + ex];
                    let uv_idx = uv_off + (ex & !1);
                    let (mut r, mut g, mut b) = yuv_to_rgb(yv, data[uv_idx], data[uv_idx + 1]);
                    if has_color {
                        (r, g, b) = color.apply(r, g, b);
                    }
                    let o = dx_rel * 4;
                    dst_row[o] = r;
                    dst_row[o + 1] = g;
                    dst_row[o + 2] = b;
                    dst_row[o + 3] = 255;
                }
            }
            180 => {
                let sy = raw_h - 1 - ey;
                let y_off = sy * stride;
                let uv_off = uv_base + (sy >> 1) * stride;
                for (dx_rel, &ex) in map_ex.iter().enumerate() {
                    let sx = raw_w - 1 - ex;
                    let yv = data[y_off + sx];
                    let uv_idx = uv_off + (sx & !1);
                    let (mut r, mut g, mut b) = yuv_to_rgb(yv, data[uv_idx], data[uv_idx + 1]);
                    if has_color {
                        (r, g, b) = color.apply(r, g, b);
                    }
                    let o = dx_rel * 4;
                    dst_row[o] = r;
                    dst_row[o + 1] = g;
                    dst_row[o + 2] = b;
                    dst_row[o + 3] = 255;
                }
            }
            _ => {}
        }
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

    #[test]
    fn tiled_rotation_90_and_270_maps_corners_correctly() {
        // 32x20 source NV12: top-left pixel (0,0) bright white (Y=235), rest dark (Y=16), neutral UV=128
        let w = 32u32;
        let h = 20u32;
        let mut data = vec![16u8; (w * h) as usize];
        data[0] = 235; // (sx=0, sy=0) is bright!
        data.resize((w * h + w * (h / 2)) as usize, 128);
        let frame = Nv12Frame {
            width: w,
            height: h,
            stride: w,
            y_rows: h,
            data,
        };

        // 90° CW -> output 20x32: (sx=0, sy=0) moves to top-right (dx=19, dy_top=0 => dy_bot=31)
        let mut s90 = Settings::default();
        s90.out_width = h;
        s90.out_height = w;
        s90.rotation = 90;
        let mut out90 = Vec::new();
        process_nv12_to_rgba_bottom_up(&frame, &s90, &mut out90);
        let idx90 = ((w as usize - 1) * h as usize + (h as usize - 1)) * 4;
        assert!(out90[idx90] > 240, "90° CW top-right pixel should be bright, got {}", out90[idx90]);
        assert!(out90[0] < 20, "90° CW bottom-left pixel should be dark");

        // 270° CW -> output 20x32: (sx=0, sy=0) moves to bottom-left (dx=0, dy_top=31 => dy_bot=0)
        let mut s270 = s90.clone();
        s270.rotation = 270;
        let mut out270 = Vec::new();
        process_nv12_to_rgba_bottom_up(&frame, &s270, &mut out270);
        assert!(out270[0] > 240, "270° CW bottom-left pixel should be bright, got {}", out270[0]);
        assert!(out270[idx90] < 20, "270° CW top-right pixel should be dark");
    }
}
