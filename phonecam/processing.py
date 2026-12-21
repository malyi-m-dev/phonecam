"""Ultra-fast I420/RGB24 frame processor (zero-copy YUV420P fast path + PIL C color matrix/LUT)."""

from __future__ import annotations

import io
from functools import lru_cache

import av
import numpy as np
from PIL import Image, ImageDraw, ImageFont

from phonecam.state import Settings


@lru_cache(maxsize=64)
def _build_pil_lut768(brightness: float, contrast: float, warmth: float) -> list[int]:
    """Build 768-entry RGB LUT for Pillow's C-level Image.point()."""
    x = np.arange(256, dtype=np.float32)
    base = (x - 128.0) * contrast + 128.0 + brightness
    r = np.clip(base + warmth, 0, 255).astype(np.uint8).tolist()
    g = np.clip(base + warmth * 0.15, 0, 255).astype(np.uint8).tolist()
    b = np.clip(base - warmth, 0, 255).astype(np.uint8).tolist()
    return r + g + b


@lru_cache(maxsize=64)
def _build_color_matrix12(
    brightness: float,
    contrast: float,
    saturation: float,
    warmth: float,
) -> tuple[float, ...]:
    """Combined 3x4 RGB color matrix (contrast + brightness + saturation + warmth) for PIL.convert()."""
    c = contrast
    s = saturation
    inv_s = 1.0 - s

    rw, gw, bw = 0.299 * inv_s, 0.587 * inv_s, 0.114 * inv_s

    off_base = 128.0 * (1.0 - c) + brightness
    off_r = off_base + warmth
    off_g = off_base + warmth * 0.15
    off_b = off_base - warmth

    m00, m01, m02 = (rw + s) * c, gw * c, bw * c
    m10, m11, m12 = rw * c, (gw + s) * c, bw * c
    m20, m21, m22 = rw * c, gw * c, (bw + s) * c

    t0 = (rw + s) * off_r + gw * off_g + bw * off_b
    t1 = rw * off_r + (gw + s) * off_g + bw * off_b
    t2 = rw * off_r + gw * off_g + (bw + s) * off_b

    return (m00, m01, m02, t0, m10, m11, m12, t1, m20, m21, m22, t2)


def _needs_rgb_processing(src_w: int, src_h: int, settings: Settings) -> bool:
    if (
        settings.zoom > 1.001
        or abs(settings.brightness) > 0.05
        or abs(settings.contrast - 1.0) > 0.005
        or abs(settings.warmth) > 0.05
        or abs(settings.saturation - 1.0) > 0.01
    ):
        return True

    # Account for 90/270 rotation when checking whether output aspect ratio matches
    eff_w, eff_h = (src_h, src_w) if settings.rotation in (90, 270) else (src_w, src_h)
    src_ratio = eff_w / max(1, eff_h)
    dst_ratio = settings.out_width / max(1, settings.out_height)
    if abs(src_ratio - dst_ratio) > 0.02:
        return True

    return False


def _transform_i420_planes(
    frame: av.VideoFrame,
    rotation: int,
    mirror_h: bool,
    mirror_v: bool,
) -> tuple[np.ndarray, int, int]:
    """Zero-RGB rotation & mirror directly on Y/U/V planes (~2.7ms for 1080p)."""
    if frame.format.name not in ("yuv420p", "yuvj420p"):
        frame = frame.reformat(format="yuv420p")

    w, h = frame.width, frame.height
    p0 = np.frombuffer(frame.planes[0], dtype=np.uint8).reshape(h, frame.planes[0].line_size)[:, :w]
    p1 = np.frombuffer(frame.planes[1], dtype=np.uint8).reshape(h // 2, frame.planes[1].line_size)[:, : w // 2]
    p2 = np.frombuffer(frame.planes[2], dtype=np.uint8).reshape(h // 2, frame.planes[2].line_size)[:, : w // 2]

    def _xform(plane: np.ndarray) -> np.ndarray:
        arr = plane
        if rotation == 90:
            arr = np.rot90(arr, k=-1)
        elif rotation == 180:
            arr = np.rot90(arr, k=2)
        elif rotation == 270:
            arr = np.rot90(arr, k=1)
        if mirror_h:
            arr = arr[:, ::-1]
        if mirror_v:
            arr = arr[::-1, :]
        return arr

    yr, ur, vr = _xform(p0), _xform(p1), _xform(p2)
    rh, rw = yr.shape
    out = np.empty((rh * 3 // 2, rw), dtype=np.uint8)
    out[:rh, :] = yr
    out_uv = out[rh:, :].reshape(2, rh // 2, rw // 2)
    out_uv[0] = ur
    out_uv[1] = vr
    return out, rw, rh


def rgb_to_i420(rgb: np.ndarray) -> np.ndarray:
    """Convert contiguous RGB24 (H, W, 3) to contiguous I420/YUV420P (H*3//2, W) via C SIMD libswscale."""
    f = av.VideoFrame.from_ndarray(np.ascontiguousarray(rgb), format="rgb24")
    return np.ascontiguousarray(f.reformat(format="yuv420p").to_ndarray(format="yuv420p"))


def _resize_rgb(img: np.ndarray, dst_w: int, dst_h: int) -> np.ndarray:
    h, w = img.shape[:2]
    if w == dst_w and h == dst_h:
        return np.ascontiguousarray(img)
    av_frame = av.VideoFrame.from_ndarray(np.ascontiguousarray(img), format="rgb24")
    resized = av_frame.reformat(width=dst_w, height=dst_h, format="rgb24", interpolation="BILINEAR")
    return resized.to_ndarray(format="rgb24")


def _apply_color(img: np.ndarray, settings: Settings) -> np.ndarray:
    need_lut = (
        abs(settings.brightness) > 0.05
        or abs(settings.contrast - 1.0) > 0.005
        or abs(settings.warmth) > 0.05
    )
    need_sat = abs(settings.saturation - 1.0) > 0.01

    if not need_lut and not need_sat:
        return img

    pil_img = Image.fromarray(np.ascontiguousarray(img), mode="RGB")
    if need_sat:
        mat = _build_color_matrix12(
            round(settings.brightness, 1),
            round(settings.contrast, 2),
            round(settings.saturation, 2),
            round(settings.warmth, 1),
        )
        return np.asarray(pil_img.convert("RGB", mat), dtype=np.uint8)

    lut = _build_pil_lut768(
        round(settings.brightness, 1),
        round(settings.contrast, 2),
        round(settings.warmth, 1),
    )
    return np.asarray(pil_img.point(lut), dtype=np.uint8)


def process_av_frame_to_i420(frame: av.VideoFrame, settings: Settings) -> np.ndarray:
    """Fastest path: handle neutral, rotate, mirror, and resize in pure I420 (~0.8-2.7ms at 1080p)."""
    out_w = settings.out_width
    out_h = settings.out_height

    # Zero-RGB fast path when aspect matches & no zoom/color edits are active!
    if not _needs_rgb_processing(frame.width, frame.height, settings):
        has_geom = settings.rotation != 0 or settings.mirror_h or settings.mirror_v
        if not has_geom:
            if frame.width == out_w and frame.height == out_h and frame.format.name in ("yuv420p", "yuvj420p"):
                return np.ascontiguousarray(frame.to_ndarray(format="yuv420p"))
            reformatted = frame.reformat(width=out_w, height=out_h, format="yuv420p", interpolation="BILINEAR")
            return np.ascontiguousarray(reformatted.to_ndarray(format="yuv420p"))

        i420, rw, rh = _transform_i420_planes(frame, settings.rotation, settings.mirror_h, settings.mirror_v)
        if rw == out_w and rh == out_h:
            return i420
        resized = av.VideoFrame.from_ndarray(i420, format="yuv420p").reformat(
            width=out_w, height=out_h, format="yuv420p", interpolation="BILINEAR"
        )
        return np.ascontiguousarray(resized.to_ndarray(format="yuv420p"))

    # Transform/color path in RGB24 -> I420
    rgb = frame.to_ndarray(format="rgb24")
    processed_rgb = process_frame(rgb, settings)
    return rgb_to_i420(processed_rgb)


def process_frame(rgb: np.ndarray, settings: Settings) -> np.ndarray:
    """Transform an incoming RGB24 frame into exact (out_height, out_width, 3) RGB24 output."""
    out_w = settings.out_width
    out_h = settings.out_height

    img = rgb

    rot = settings.rotation
    if rot == 90:
        img = np.rot90(img, k=-1)
    elif rot == 180:
        img = np.rot90(img, k=2)
    elif rot == 270:
        img = np.rot90(img, k=1)

    if settings.mirror_h:
        img = img[:, ::-1, :]
    if settings.mirror_v:
        img = img[::-1, :, :]

    src_h, src_w = img.shape[:2]
    target_ratio = out_w / out_h
    src_ratio = src_w / src_h

    if settings.fit_mode == "contain" and settings.zoom <= 1.001:
        if src_ratio > target_ratio:
            fit_w = out_w
            fit_h = max(2, int(round(out_w / src_ratio)))
        else:
            fit_h = out_h
            fit_w = max(2, int(round(out_h * src_ratio)))

        scaled = _resize_rgb(img, fit_w, fit_h)
        scaled = _apply_color(scaled, settings)
        canvas = np.full((out_h, out_w, 3), 14, dtype=np.uint8)
        y0 = (out_h - fit_h) // 2
        x0 = (out_w - fit_w) // 2
        canvas[y0 : y0 + fit_h, x0 : x0 + fit_w] = scaled
        return np.ascontiguousarray(canvas)

    if src_ratio > target_ratio:
        base_h = src_h
        base_w = int(round(src_h * target_ratio))
    else:
        base_w = src_w
        base_h = int(round(src_w / target_ratio))

    zoom = max(1.0, settings.zoom)
    crop_w = max(16, min(src_w, int(round(base_w / zoom))))
    crop_h = max(16, min(src_h, int(round(base_h / zoom))))

    max_dx = max(0, src_w - crop_w)
    max_dy = max(0, src_h - crop_h)

    cx = (src_w - crop_w) / 2.0 + settings.pan_x * (max_dx / 2.0)
    cy = (src_h - crop_h) / 2.0 + settings.pan_y * (max_dy / 2.0)
    x0 = max(0, min(max_dx, int(round(cx))))
    y0 = max(0, min(max_dy, int(round(cy))))

    cropped = img[y0 : y0 + crop_h, x0 : x0 + crop_w]

    if crop_w * crop_h < out_w * out_h:
        colored = _apply_color(cropped, settings)
        out = _resize_rgb(colored, out_w, out_h)
    else:
        out = _resize_rgb(cropped, out_w, out_h)
        out = _apply_color(out, settings)

    return np.ascontiguousarray(out)


def encode_preview_jpeg(frame: np.ndarray, width: int, height: int, is_i420: bool = True, max_width: int = 720, quality: int = 76) -> bytes:
    """Scale I420 or RGB24 frame and encode to JPEG for lightweight desktop dashboard preview."""
    dst_w = min(width, max_width)
    dst_h = max(2, int(round(height * (dst_w / width))))

    if is_i420:
        av_f = av.VideoFrame.from_ndarray(frame, format="yuv420p")
        small = av_f.reformat(width=dst_w, height=dst_h, format="rgb24", interpolation="BILINEAR").to_ndarray(format="rgb24")
    else:
        small = _resize_rgb(frame, dst_w, dst_h) if width > max_width else frame

    buf = io.BytesIO()
    Image.fromarray(small, mode="RGB").save(buf, format="JPEG", quality=quality, optimize=False)
    return buf.getvalue()


def _load_font(size: int) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    candidates = [
        "C:/Windows/Fonts/seguisb.ttf",
        "C:/Windows/Fonts/segoeui.ttf",
        "C:/Windows/Fonts/arial.ttf",
    ]
    for path in candidates:
        try:
            return ImageFont.truetype(path, size=size)
        except OSError:
            continue
    return ImageFont.load_default()


def render_status_card_i420(
    width: int,
    height: int,
    title: str,
    subtitle: str,
    accent: tuple[int, int, int] = (56, 189, 248),
) -> np.ndarray:
    """Render a clean dark standby / pause card directly as I420 (YUV420P)."""
    img = Image.new("RGB", (width, height), (13, 17, 23))
    draw = ImageDraw.Draw(img)

    cx, cy = width // 2, height // 2 - int(height * 0.05)
    r = max(36, int(min(width, height) * 0.065))
    draw.ellipse((cx - r - 18, cy - r - 18, cx + r + 18, cy + r + 18), outline=(30, 41, 59), width=3)
    draw.ellipse((cx - r, cy - r, cx + r, cy + r), fill=(22, 30, 46), outline=accent, width=4)

    ir = int(r * 0.42)
    draw.ellipse((cx - ir, cy - ir, cx + ir, cy + ir), outline=accent, width=4)
    dr = int(r * 0.16)
    draw.ellipse((cx - dr, cy - dr, cx + dr, cy + dr), fill=accent)

    font_title = _load_font(max(24, int(height * 0.046)))
    font_sub = _load_font(max(16, int(height * 0.024)))

    tb = draw.textbbox((0, 0), title, font=font_title)
    tw = tb[2] - tb[0]
    draw.text((cx - tw // 2, cy + r + int(height * 0.055)), title, fill=(241, 245, 249), font=font_title)

    sb = draw.textbbox((0, 0), subtitle, font=font_sub)
    sw = sb[2] - sb[0]
    draw.text((cx - sw // 2, cy + r + int(height * 0.125)), subtitle, fill=(148, 163, 184), font=font_sub)

    return rgb_to_i420(np.asarray(img, dtype=np.uint8))
