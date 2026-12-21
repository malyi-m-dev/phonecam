"""PhoneCam desktop launcher with Windows System Tray icon and background asyncio servers."""

from __future__ import annotations

import argparse
import asyncio
import ctypes
import logging
import os
import signal
import sys
import threading
import time
import webbrowser
from logging.handlers import RotatingFileHandler
from pathlib import Path
from typing import Optional

from PIL import Image, ImageDraw

from phonecam.paths import get_data_dir, is_frozen
from phonecam.server import PhoneCamServer
from phonecam.state import AppState
from phonecam.vcam import VirtualCameraWorker
from phonecam.winutil import (
    SingleInstanceLock,
    install_driver,
    is_autostart_enabled,
    set_autostart,
    uninstall_driver,
)

logger = logging.getLogger("phonecam")


def make_app_icon_image(state_color: str = "waiting", size: int = 64) -> Image.Image:
    palette = {
        "live": (16, 185, 129),      # emerald green
        "paused": (245, 158, 11),    # amber
        "waiting": (56, 189, 248),   # sky blue
        "error": (239, 68, 68),      # red
    }
    accent = palette.get(state_color, (56, 189, 248))

    img = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    draw = ImageDraw.Draw(img)

    pad = max(2, int(size * 0.06))
    rad = max(6, int(size * 0.25))
    w_outer = max(2, int(size * 0.065))

    draw.rounded_rectangle(
        (pad, pad, size - pad, size - pad),
        radius=rad,
        fill=(15, 23, 42, 255),
        outline=accent + (255,),
        width=w_outer,
    )
    ring_pad = int(size * 0.25)
    draw.ellipse(
        (ring_pad, ring_pad, size - ring_pad, size - ring_pad),
        outline=(226, 232, 240, 255),
        width=w_outer,
    )
    dot_pad = int(size * 0.39)
    draw.ellipse(
        (dot_pad, dot_pad, size - dot_pad, size - dot_pad),
        fill=accent + (255,),
    )
    return img


class PhoneCamRuntime:
    def __init__(self, data_dir: Path, http_port: int, https_port: int) -> None:
        self.data_dir = data_dir
        self.http_port = http_port
        self.https_port = https_port

        self.state = AppState(data_dir / "config.json")
        self.vcam = VirtualCameraWorker(self.state)
        self.server = PhoneCamServer(data_dir, self.state, self.vcam, http_port, https_port)

        self._loop: Optional[asyncio.AbstractEventLoop] = None
        self._thread: Optional[threading.Thread] = None
        self._ready = threading.Event()
        self._start_error: Optional[BaseException] = None

    def start(self) -> None:
        self.vcam.start()
        self._thread = threading.Thread(target=self._run_async, name="phonecam-async", daemon=True)
        self._thread.start()
        self._ready.wait(timeout=15.0)
        if self._start_error:
            raise self._start_error

    def _run_async(self) -> None:
        self._loop = asyncio.new_event_loop()
        asyncio.set_event_loop(self._loop)
        try:
            self._loop.run_until_complete(self.server.start())
        except BaseException as exc:
            self._start_error = exc
            self._ready.set()
            return
        self._ready.set()
        try:
            self._loop.run_forever()
        finally:
            try:
                self._loop.run_until_complete(self.server.stop())
            except Exception:
                pass
            self._loop.close()

    def stop(self) -> None:
        if self._loop and self._loop.is_running():
            self._loop.call_soon_threadsafe(self._loop.stop)
        if self._thread:
            self._thread.join(timeout=4.0)
        self.vcam.stop()

    @property
    def dashboard_url(self) -> str:
        return f"http://127.0.0.1:{self.http_port}"


def _setup_logging(data_dir: Path, debug: bool) -> None:
    level = logging.DEBUG if debug else logging.INFO
    handlers: list[logging.Handler] = []

    if sys.stdout is not None and not is_frozen():
        handlers.append(logging.StreamHandler(sys.stdout))

    try:
        log_path = data_dir / "phonecam.log"
        handlers.append(
            RotatingFileHandler(
                str(log_path),
                maxBytes=2 * 1024 * 1024,
                backupCount=2,
                encoding="utf-8",
            )
        )
    except OSError:
        pass

    logging.basicConfig(
        level=level,
        format="%(asctime)s [%(levelname)s] %(name)s: %(message)s",
        datefmt="%H:%M:%S",
        handlers=handlers or None,
    )
    if not debug:
        logging.getLogger("aioice").setLevel(logging.WARNING)
        logging.getLogger("aiortc").setLevel(logging.WARNING)


def _run_with_tray(runtime: PhoneCamRuntime, open_browser: bool) -> None:
    import pystray

    stop_monitor = threading.Event()

    def open_dashboard(icon: pystray.Icon, item: object = None) -> None:
        webbrowser.open(runtime.dashboard_url)

    def toggle_pause(icon: pystray.Icon, item: object = None) -> None:
        paused = runtime.state.get_settings_snapshot().paused
        runtime.state.update_settings({"paused": not paused})

    def run_install_driver(icon: pystray.Icon, item: object = None) -> None:
        def _worker() -> None:
            code = install_driver("PhoneCam", runtime.https_port)
            if code == 0:
                runtime.vcam.request_reopen()
        threading.Thread(target=_worker, daemon=True).start()

    def toggle_autostart(icon: pystray.Icon, item: object = None) -> None:
        set_autostart(not is_autostart_enabled())

    def open_data_folder(icon: pystray.Icon, item: object = None) -> None:
        try:
            os.startfile(str(runtime.data_dir))  # type: ignore[attr-defined]
        except Exception:
            pass

    def quit_app(icon: pystray.Icon, item: object = None) -> None:
        stop_monitor.set()
        icon.stop()

    def pause_label(item: object) -> str:
        return "Возобновить камеру" if runtime.state.get_settings_snapshot().paused else "Пауза (скрыть видео)"

    def status_label(item: object) -> str:
        info = runtime.state.to_status_dict()
        phone = info["phone"]
        vcam = info["vcam"]
        if phone["connected"]:
            return f"● В эфире: {phone['src_width']}×{phone['src_height']} @ {phone['in_fps']}fps"
        if vcam["status"] != "active":
            return "⚠ Драйвер камеры не установлен"
        return "○ Ожидание телефона..."

    menu = pystray.Menu(
        pystray.MenuItem(status_label, None, enabled=False),
        pystray.Menu.SEPARATOR,
        pystray.MenuItem("Открыть панель управления", open_dashboard, default=True),
        pystray.MenuItem(pause_label, toggle_pause),
        pystray.Menu.SEPARATOR,
        pystray.MenuItem("Установить / починить драйвер (UAC)", run_install_driver),
        pystray.MenuItem(
            "Автозапуск с Windows",
            toggle_autostart,
            checked=lambda item: is_autostart_enabled(),
        ),
        pystray.MenuItem("Открыть папку настроек и логов", open_data_folder),
        pystray.Menu.SEPARATOR,
        pystray.MenuItem("Выход", quit_app),
    )

    icon = pystray.Icon("PhoneCam", make_app_icon_image("waiting"), "PhoneCam", menu)

    def monitor_loop() -> None:
        last_key = ""
        if open_browser:
            time.sleep(0.4)
            webbrowser.open(runtime.dashboard_url)

        while not stop_monitor.is_set():
            info = runtime.state.to_status_dict()
            if info["settings"]["paused"]:
                key = "paused"
                tip = "PhoneCam — Пауза"
            elif info["phone"]["connected"]:
                key = "live"
                tip = f"PhoneCam — {info['phone']['src_width']}×{info['phone']['src_height']} @ {info['phone']['in_fps']}fps"
            elif info["vcam"]["status"] != "active":
                key = "error"
                tip = "PhoneCam — Нужна установка драйвера"
            else:
                key = "waiting"
                tip = f"PhoneCam — Ожидание ({info['network']['phone_url']})"

            if key != last_key:
                icon.icon = make_app_icon_image(key)
                last_key = key
            icon.title = tip[:120]
            try:
                icon.update_menu()
            except Exception:
                pass
            stop_monitor.wait(1.0)

    threading.Thread(target=monitor_loop, name="tray-monitor", daemon=True).start()

    try:
        icon.run()
    finally:
        stop_monitor.set()
        runtime.stop()


def main(argv: Optional[list[str]] = None) -> None:
    parser = argparse.ArgumentParser(description="PhoneCam — Phone as Windows Webcam (iOS & Android)")
    parser.add_argument("--http-port", type=int, default=8080, help="Local desktop dashboard HTTP port")
    parser.add_argument("--https-port", type=int, default=8443, help="LAN phone PWA HTTPS port")
    parser.add_argument("--no-tray", action="store_true", help="Run in console mode without system tray")
    parser.add_argument("--no-browser", action="store_true", help="Do not open dashboard automatically")
    parser.add_argument("--install-driver", action="store_true", help="Install virtual camera driver & firewall rules")
    parser.add_argument("--uninstall-driver", action="store_true", help="Uninstall virtual camera driver & firewall rules")
    parser.add_argument("--debug", action="store_true", help="Enable verbose logging")
    args = parser.parse_args(argv)

    data_dir = get_data_dir()
    _setup_logging(data_dir, args.debug)

    if args.install_driver:
        sys.exit(install_driver("PhoneCam", args.https_port))
    if args.uninstall_driver:
        sys.exit(uninstall_driver())

    # Single-instance guard (only on default port so custom-port tests can still run)
    instance_lock: Optional[SingleInstanceLock] = None
    if args.http_port == 8080:
        instance_lock = SingleInstanceLock()
        if not instance_lock.acquire():
            logger.info("PhoneCam is already running — opening dashboard.")
            if not args.no_browser:
                webbrowser.open(f"http://127.0.0.1:{args.http_port}")
            return

    timer_boosted = False
    try:
        ctypes.windll.winmm.timeBeginPeriod(1)
        timer_boosted = True
    except Exception:
        pass

    try:
        runtime = PhoneCamRuntime(data_dir, args.http_port, args.https_port)
        runtime.start()

        info = runtime.state.to_status_dict()
        logger.info("==================================================")
        logger.info("PhoneCam запущен! (frozen=%s, data=%s)", is_frozen(), data_dir)
        logger.info("Панель ПК : %s", runtime.dashboard_url)
        logger.info("Телефон   : %s", info["network"]["phone_url"])
        logger.info("Камера    : %s (%s)", info["vcam"]["device"] or "не найдена", info["vcam"]["status"])
        logger.info("==================================================")

        if args.no_tray:
            if not args.no_browser:
                webbrowser.open(runtime.dashboard_url)
            stop_ev = threading.Event()
            signal.signal(signal.SIGINT, lambda *_: stop_ev.set())
            signal.signal(signal.SIGTERM, lambda *_: stop_ev.set())
            try:
                while not stop_ev.is_set():
                    stop_ev.wait(0.5)
            finally:
                runtime.stop()
        else:
            _run_with_tray(runtime, open_browser=not args.no_browser)
    finally:
        if timer_boosted:
            try:
                ctypes.windll.winmm.timeEndPeriod(1)
            except Exception:
                pass
        if instance_lock is not None:
            instance_lock.release()


if __name__ == "__main__":
    main()
