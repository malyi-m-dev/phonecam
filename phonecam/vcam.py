"""Virtual camera output worker (UnityCapture / OBS fallback) with smooth pacing & MJPEG preview."""

from __future__ import annotations

import logging
import threading
import time
from typing import Optional

import numpy as np
import pyvirtualcam
from pyvirtualcam import PixelFormat

from phonecam.processing import encode_preview_jpeg, render_status_card
from phonecam.state import AppState

logger = logging.getLogger("phonecam.vcam")


class VirtualCameraWorker:
    """Owns the Windows virtual camera device and feeds processed frames at a steady cadence."""

    def __init__(self, state: AppState) -> None:
        self._state = state
        self._stop_event = threading.Event()
        self._reopen_event = threading.Event()
        self._thread: Optional[threading.Thread] = None

        self._frame_lock = threading.Lock()
        self._latest_live_frame: Optional[np.ndarray] = None
        self._frozen_frame: Optional[np.ndarray] = None
        self._was_frozen: bool = False
        self._last_live_ts: float = 0.0

        # Cached standby & paused cards keyed by (w, h, subtitle)
        self._card_cache: dict[tuple[int, int, str], np.ndarray] = {}

        # Preview JPEG cache (computed lazily only when dashboard clients are watching)
        self._preview_lock = threading.Lock()
        self._preview_cond = threading.Condition(self._preview_lock)
        self._preview_watchers: int = 0
        self._preview_jpeg: Optional[bytes] = None
        self._preview_seq: int = 0
        self._last_preview_encode: float = 0.0

    def start(self) -> None:
        if self._thread and self._thread.is_alive():
            return
        self._stop_event.clear()
        self._thread = threading.Thread(target=self._run_loop, name="vcam-worker", daemon=True)
        self._thread.start()

    def stop(self) -> None:
        self._stop_event.set()
        self._reopen_event.set()
        with self._preview_cond:
            self._preview_cond.notify_all()
        if self._thread:
            self._thread.join(timeout=3.0)

    def request_reopen(self) -> None:
        """Re-initialize virtual camera (e.g. after resolution change or driver installation)."""
        self._reopen_event.set()

    def submit_frame(self, rgb: np.ndarray) -> None:
        """Called by WebRTC receiver whenever a newly processed RGB24 frame is ready."""
        now = time.monotonic()
        with self._frame_lock:
            self._latest_live_frame = rgb
            self._last_live_ts = now

    def clear_live_frame(self) -> None:
        with self._frame_lock:
            self._latest_live_frame = None
            self._frozen_frame = None
            self._was_frozen = False

    def register_preview_watcher(self) -> None:
        with self._preview_lock:
            self._preview_watchers += 1

    def unregister_preview_watcher(self) -> None:
        with self._preview_lock:
            self._preview_watchers = max(0, self._preview_watchers - 1)

    def wake_preview_watchers(self) -> None:
        with self._preview_cond:
            self._preview_cond.notify_all()

    def wait_next_preview_jpeg(self, last_seq: int, timeout: float = 1.0) -> tuple[Optional[bytes], int]:
        with self._preview_cond:
            if self._preview_seq == last_seq:
                self._preview_cond.wait(timeout=timeout)
            return self._preview_jpeg, self._preview_seq

    def _get_card(self, w: int, h: int, kind: str) -> np.ndarray:
        info = self._state.to_status_dict()["network"]
        url = info.get("phone_url", "")
        if kind == "paused":
            key = (w, h, "paused")
            if key not in self._card_cache:
                self._card_cache[key] = render_status_card(
                    w, h, "PhoneCam на паузе", "Нажмите «Возобновить» в панели управления", accent=(251, 191, 36)
                )
            return self._card_cache[key]

        sub = f"Отсканируй QR-код  •  {url}" if url else "Открой панель управления PhoneCam"
        key = (w, h, f"standby:{sub}")
        if key not in self._card_cache:
            self._card_cache[key] = render_status_card(
                w, h, "PhoneCam • Ожидание телефона", sub, accent=(56, 189, 248)
            )
        return self._card_cache[key]

    def _open_camera(self, width: int, height: int, fps: int) -> Optional[pyvirtualcam.Camera]:
        errors: list[str] = []
        for backend in ("unitycapture", "obs"):
            try:
                cam = pyvirtualcam.Camera(
                    width=width,
                    height=height,
                    fps=fps,
                    fmt=PixelFormat.RGB,
                    backend=backend,
                )
                self._state.set_vcam_status(
                    status="active",
                    device=cam.device,
                    backend=cam.backend,
                    error="",
                )
                logger.info(
                    "Virtual camera opened: %s (backend=%s, %dx%d @ %dfps)",
                    cam.device,
                    cam.backend,
                    width,
                    height,
                    fps,
                )
                return cam
            except Exception as exc:
                errors.append(f"{backend}: {exc}")

        msg = " | ".join(errors)
        self._state.set_vcam_status(
            status="driver_missing",
            device="",
            backend="",
            error=msg,
        )
        logger.warning("No virtual camera driver available yet (%s)", msg)
        return None

    def _pick_output_frame(self, width: int, height: int) -> np.ndarray:
        settings = self._state.get_settings_snapshot()

        if settings.paused:
            return self._get_card(width, height, "paused")

        with self._frame_lock:
            live = self._latest_live_frame
            fresh = live is not None and (time.monotonic() - self._last_live_ts) < 3.5

            if settings.frozen:
                if not self._was_frozen:
                    self._frozen_frame = live.copy() if live is not None else None
                    self._was_frozen = True
                if self._frozen_frame is not None and self._frozen_frame.shape[:2] == (height, width):
                    return self._frozen_frame
            else:
                self._was_frozen = False
                self._frozen_frame = None

            if fresh and live is not None and live.shape[:2] == (height, width):
                return live

        return self._get_card(width, height, "standby")

    def _maybe_update_preview(self, frame: np.ndarray) -> None:
        now = time.monotonic()
        with self._preview_lock:
            if self._preview_watchers <= 0:
                return
            if (now - self._last_preview_encode) < 0.05:  # ~20 fps max for preview
                return
            self._last_preview_encode = now

        try:
            jpeg = encode_preview_jpeg(frame, max_width=720, quality=76)
        except Exception:
            return

        with self._preview_cond:
            self._preview_jpeg = jpeg
            self._preview_seq += 1
            self._preview_cond.notify_all()

    def _run_loop(self) -> None:
        while not self._stop_event.is_set():
            self._reopen_event.clear()
            s = self._state.get_settings_snapshot()
            width, height, fps = s.out_width, s.out_height, s.out_fps
            cam = self._open_camera(width, height, fps)

            frame_interval = 1.0 / max(1, fps)
            fps_counter = 0
            fps_window_start = time.monotonic()

            try:
                while not self._stop_event.is_set() and not self._reopen_event.is_set():
                    t0 = time.monotonic()
                    frame = self._pick_output_frame(width, height)

                    if cam is not None:
                        try:
                            cam.send(frame)
                        except Exception as exc:
                            logger.error("Virtual camera send failed: %s", exc)
                            self._state.set_vcam_status("error", error=str(exc))
                            break

                    self._maybe_update_preview(frame)

                    fps_counter += 1
                    elapsed_win = time.monotonic() - fps_window_start
                    if elapsed_win >= 1.0:
                        self._state.vcam_fps = fps_counter / elapsed_win
                        fps_counter = 0
                        fps_window_start = time.monotonic()

                    if cam is not None:
                        cam.sleep_until_next_frame()
                    else:
                        dt = time.monotonic() - t0
                        sleep_for = max(0.005, frame_interval - dt)
                        self._reopen_event.wait(timeout=sleep_for)
            finally:
                if cam is not None:
                    try:
                        cam.close()
                    except Exception:
                        pass
                self._state.vcam_fps = 0.0
