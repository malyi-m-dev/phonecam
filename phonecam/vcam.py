"""Zero-jitter I420 Virtual Camera output worker with decoupled background MJPEG preview encoder."""

from __future__ import annotations

import logging
import threading
import time
from typing import Optional

import numpy as np
import pyvirtualcam
from pyvirtualcam import PixelFormat

from phonecam.processing import encode_preview_jpeg, render_status_card_i420
from phonecam.state import AppState

logger = logging.getLogger("phonecam.vcam")


class VirtualCameraWorker:
    """Owns the Windows virtual camera device and pushes I420 frames immediately on arrival."""

    def __init__(self, state: AppState) -> None:
        self._state = state
        self._stop_event = threading.Event()
        self._reopen_event = threading.Event()
        self._thread: Optional[threading.Thread] = None
        self._preview_thread: Optional[threading.Thread] = None

        self._frame_lock = threading.Lock()
        self._frame_cond = threading.Condition(self._frame_lock)
        self._latest_live_frame: Optional[np.ndarray] = None
        self._live_seq: int = 0
        self._frozen_frame: Optional[np.ndarray] = None
        self._was_frozen: bool = False
        self._last_live_ts: float = 0.0

        self._card_cache: dict[tuple[int, int, str], np.ndarray] = {}

        # Decoupled preview pipeline (never blocks vcam-worker)
        self._preview_src_lock = threading.Lock()
        self._preview_src_cond = threading.Condition(self._preview_src_lock)
        self._preview_src_frame: Optional[tuple[np.ndarray, int, int]] = None
        self._preview_src_seq: int = 0

        self._preview_lock = threading.Lock()
        self._preview_cond = threading.Condition(self._preview_lock)
        self._preview_watchers: int = 0
        self._preview_jpeg: Optional[bytes] = None
        self._preview_seq: int = 0

    def start(self) -> None:
        if self._thread and self._thread.is_alive():
            return
        self._stop_event.clear()
        self._thread = threading.Thread(target=self._run_loop, name="vcam-worker", daemon=True)
        self._thread.start()
        self._preview_thread = threading.Thread(target=self._preview_loop, name="preview-encoder", daemon=True)
        self._preview_thread.start()

    def stop(self) -> None:
        self._stop_event.set()
        self._reopen_event.set()
        with self._frame_cond:
            self._frame_cond.notify_all()
        with self._preview_src_cond:
            self._preview_src_cond.notify_all()
        with self._preview_cond:
            self._preview_cond.notify_all()
        if self._thread:
            self._thread.join(timeout=3.0)
        if self._preview_thread:
            self._preview_thread.join(timeout=2.0)

    def request_reopen(self) -> None:
        self._reopen_event.set()
        with self._frame_cond:
            self._frame_cond.notify_all()

    def submit_frame(self, i420: np.ndarray) -> None:
        """Called immediately when a decoded frame is ready — wakes vcam thread with <0.1ms latency."""
        now = time.monotonic()
        with self._frame_cond:
            self._latest_live_frame = i420
            self._last_live_ts = now
            self._live_seq += 1
            self._frame_cond.notify()

    def clear_live_frame(self) -> None:
        with self._frame_cond:
            self._latest_live_frame = None
            self._frozen_frame = None
            self._was_frozen = False
            self._frame_cond.notify()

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
                self._card_cache[key] = render_status_card_i420(
                    w, h, "PhoneCam на паузе", "Нажмите «Возобновить» в панели управления", accent=(251, 191, 36)
                )
            return self._card_cache[key]

        sub = f"Отсканируй QR-код  •  {url}" if url else "Открой панель управления PhoneCam"
        key = (w, h, f"standby:{sub}")
        if key not in self._card_cache:
            self._card_cache[key] = render_status_card_i420(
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
                    fmt=PixelFormat.I420,
                    backend=backend,
                )
                self._state.set_vcam_status(
                    status="active",
                    device=cam.device,
                    backend=cam.backend,
                    error="",
                )
                logger.info(
                    "Virtual camera opened: %s (backend=%s, I420 %dx%d @ %dfps)",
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

    def _pick_output_frame(self, width: int, height: int, last_seq: int, timeout: float) -> tuple[np.ndarray, int]:
        expected_size = width * height * 3 // 2
        settings = self._state.get_settings_snapshot()

        with self._frame_cond:
            if self._live_seq == last_seq and not self._stop_event.is_set() and not self._reopen_event.is_set():
                self._frame_cond.wait(timeout=timeout)
            cur_seq = self._live_seq
            live = self._latest_live_frame
            fresh = live is not None and (time.monotonic() - self._last_live_ts) < 3.5

            if settings.paused:
                return self._get_card(width, height, "paused"), cur_seq

            if settings.frozen:
                if not self._was_frozen:
                    self._frozen_frame = live.copy() if live is not None else None
                    self._was_frozen = True
                if self._frozen_frame is not None and self._frozen_frame.size == expected_size:
                    return self._frozen_frame, cur_seq
            else:
                self._was_frozen = False
                self._frozen_frame = None

            if fresh and live is not None and live.size == expected_size:
                return live, cur_seq

        return self._get_card(width, height, "standby"), cur_seq

    def _enqueue_preview_frame(self, frame_i420: np.ndarray, width: int, height: int) -> None:
        """Non-blocking handoff to background preview encoder thread (zero stall on vcam)."""
        if self._preview_watchers <= 0:
            return
        with self._preview_src_cond:
            self._preview_src_frame = (frame_i420, width, height)
            self._preview_src_seq += 1
            self._preview_src_cond.notify()

    def _preview_loop(self) -> None:
        last_src_seq = -1
        last_encode = 0.0
        while not self._stop_event.is_set():
            with self._preview_src_cond:
                if self._preview_src_seq == last_src_seq:
                    self._preview_src_cond.wait(timeout=0.5)
                if self._stop_event.is_set():
                    break
                if self._preview_src_seq == last_src_seq or self._preview_src_frame is None:
                    continue
                item = self._preview_src_frame
                last_src_seq = self._preview_src_seq

            if self._preview_watchers <= 0:
                continue

            now = time.monotonic()
            if (now - last_encode) < 0.038:  # ~25 fps crisp dashboard preview
                continue
            last_encode = now

            frame_i420, width, height = item
            try:
                jpeg = encode_preview_jpeg(frame_i420, width=width, height=height, is_i420=True, max_width=960, quality=82)
            except Exception:
                continue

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

            idle_interval = 1.0 / max(1, min(fps, 30))
            fps_counter = 0
            fps_window_start = time.monotonic()
            last_seq = -1

            try:
                while not self._stop_event.is_set() and not self._reopen_event.is_set():
                    frame, last_seq = self._pick_output_frame(width, height, last_seq, timeout=idle_interval)
                    if self._stop_event.is_set() or self._reopen_event.is_set():
                        break

                    if cam is not None:
                        try:
                            cam.send(frame)
                        except Exception as exc:
                            logger.error("Virtual camera send failed: %s", exc)
                            self._state.set_vcam_status("error", error=str(exc))
                            break

                    self._enqueue_preview_frame(frame, width, height)

                    fps_counter += 1
                    elapsed_win = time.monotonic() - fps_window_start
                    if elapsed_win >= 1.0:
                        self._state.vcam_fps = fps_counter / elapsed_win
                        fps_counter = 0
                        fps_window_start = time.monotonic()
            finally:
                if cam is not None:
                    try:
                        cam.close()
                    except Exception:
                        pass
                self._state.vcam_fps = 0.0
