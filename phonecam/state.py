"""Shared thread-safe settings, persistence, and live telemetry state."""

from __future__ import annotations

import json
import threading
import time
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import Any


@dataclass
class Settings:
    # Virtual camera output format
    out_width: int = 1920
    out_height: int = 1080
    out_fps: int = 30

    # Framing & geometry
    mirror_h: bool = False
    mirror_v: bool = False
    rotation: int = 0  # manual offset: 0, 90, 180, 270
    auto_rotate: bool = True  # follow phone accelerometer / orientation automatically
    fit_mode: str = "cover"  # "cover" or "contain"
    zoom: float = 1.0  # 1.0 .. 3.0
    pan_x: float = 0.0  # -1.0 .. 1.0
    pan_y: float = 0.0  # -1.0 .. 1.0

    # Color adjustments
    brightness: float = 0.0  # -50 .. +50
    contrast: float = 1.0  # 0.5 .. 1.8
    saturation: float = 1.0  # 0.0 .. 2.0
    warmth: float = 0.0  # -30 .. +30

    # Privacy / state
    paused: bool = False
    frozen: bool = False

    # Selected LAN IP for QR code
    active_ip: str = ""


@dataclass
class PhoneTelemetry:
    connected: bool = False
    device_name: str = ""
    transport: str = ""  # "webrtc" | "webcodecs-usb" | "webcodecs-wifi"
    codec: str = ""
    src_width: int = 0
    src_height: int = 0
    in_fps: float = 0.0
    cameras: list[dict[str, str]] = field(default_factory=list)
    active_camera_id: str = ""
    facing: str = "environment"
    preset: str = "1080p"
    target_fps: int = 30
    bitrate_mbps: int = 18
    dim_mode: bool = False
    torch_supported: bool = False
    torch_on: bool = False
    optical_zoom_supported: bool = False
    optical_zoom: float = 1.0
    optical_zoom_min: float = 1.0
    optical_zoom_max: float = 1.0
    auto_rotation: int = 0  # 0, 90, 180, 270 computed from phone orientation/gravity
    battery: int | None = None
    last_frame_ts: float = 0.0


class AppState:
    def __init__(self, config_path: Path) -> None:
        self._lock = threading.RLock()
        self._config_path = config_path
        self.settings = Settings()
        self.phone = PhoneTelemetry()
        self.vcam_status: str = "initializing"  # active | driver_missing | error
        self.vcam_device: str = ""
        self.vcam_backend: str = ""
        self.vcam_error: str = ""
        self.vcam_fps: float = 0.0
        self.http_port: int = 8080
        self.https_port: int = 8443
        self.interfaces: list[dict[str, str]] = []
        self._load_config()

    def _load_config(self) -> None:
        if not self._config_path.exists():
            return
        try:
            data = json.loads(self._config_path.read_text(encoding="utf-8"))
            valid_fields = set(Settings.__dataclass_fields__.keys())
            for k, v in data.items():
                if k in valid_fields:
                    setattr(self.settings, k, v)
            # Always start unpaused / unfrozen on fresh app launch
            self.settings.paused = False
            self.settings.frozen = False
        except Exception:
            pass

    def _save_config_unlocked(self) -> None:
        try:
            data = asdict(self.settings)
            data["paused"] = False
            data["frozen"] = False
            self._config_path.write_text(json.dumps(data, indent=2), encoding="utf-8")
        except Exception:
            pass

    def get_settings_snapshot(self) -> Settings:
        with self._lock:
            return Settings(**asdict(self.settings))

    def update_settings(self, patch: dict[str, Any]) -> tuple[Settings, bool]:
        """Apply validated patch; returns (updated_settings, output_format_changed)."""
        with self._lock:
            prev_fmt = (self.settings.out_width, self.settings.out_height, self.settings.out_fps)

            if "out_width" in patch:
                self.settings.out_width = max(320, min(3840, int(patch["out_width"])))
            if "out_height" in patch:
                self.settings.out_height = max(240, min(2160, int(patch["out_height"])))
            if "out_fps" in patch:
                self.settings.out_fps = 60 if int(patch["out_fps"]) >= 50 else 30

            if "mirror_h" in patch:
                self.settings.mirror_h = bool(patch["mirror_h"])
            if "mirror_v" in patch:
                self.settings.mirror_v = bool(patch["mirror_v"])
            if "rotation" in patch:
                rot = int(patch["rotation"]) % 360
                if rot in (0, 90, 180, 270):
                    self.settings.rotation = rot
            if "auto_rotate" in patch:
                self.settings.auto_rotate = bool(patch["auto_rotate"])
            if "fit_mode" in patch and patch["fit_mode"] in ("cover", "contain"):
                self.settings.fit_mode = str(patch["fit_mode"])

            if "zoom" in patch:
                self.settings.zoom = round(max(1.0, min(3.0, float(patch["zoom"]))), 2)
            if "pan_x" in patch:
                self.settings.pan_x = round(max(-1.0, min(1.0, float(patch["pan_x"]))), 2)
            if "pan_y" in patch:
                self.settings.pan_y = round(max(-1.0, min(1.0, float(patch["pan_y"]))), 2)

            if "brightness" in patch:
                self.settings.brightness = round(max(-50.0, min(50.0, float(patch["brightness"]))), 1)
            if "contrast" in patch:
                self.settings.contrast = round(max(0.5, min(1.8, float(patch["contrast"]))), 2)
            if "saturation" in patch:
                self.settings.saturation = round(max(0.0, min(2.0, float(patch["saturation"]))), 2)
            if "warmth" in patch:
                self.settings.warmth = round(max(-30.0, min(30.0, float(patch["warmth"]))), 1)

            if "paused" in patch:
                self.settings.paused = bool(patch["paused"])
            if "frozen" in patch:
                self.settings.frozen = bool(patch["frozen"])
            if "active_ip" in patch and isinstance(patch["active_ip"], str):
                self.settings.active_ip = patch["active_ip"].strip()

            new_fmt = (self.settings.out_width, self.settings.out_height, self.settings.out_fps)
            self._save_config_unlocked()
            return Settings(**asdict(self.settings)), (new_fmt != prev_fmt)

    def reset_adjustments(self) -> Settings:
        with self._lock:
            self.settings.mirror_h = False
            self.settings.mirror_v = False
            self.settings.rotation = 0
            self.settings.fit_mode = "cover"
            self.settings.zoom = 1.0
            self.settings.pan_x = 0.0
            self.settings.pan_y = 0.0
            self.settings.brightness = 0.0
            self.settings.contrast = 1.0
            self.settings.saturation = 1.0
            self.settings.warmth = 0.0
            self._save_config_unlocked()
            return Settings(**asdict(self.settings))

    def set_phone_connected(self, connected: bool, device_name: str = "", transport: str = "") -> None:
        with self._lock:
            self.phone.connected = connected
            if connected:
                if device_name:
                    self.phone.device_name = device_name
                if transport:
                    self.phone.transport = transport
            else:
                self.phone.transport = ""
                self.phone.codec = ""
                self.phone.src_width = 0
                self.phone.src_height = 0
                self.phone.in_fps = 0.0
                self.phone.cameras = []
                self.phone.torch_on = False
                self.phone.dim_mode = False
                self.phone.auto_rotation = 0

    def update_phone_telemetry(self, payload: dict[str, Any]) -> None:
        with self._lock:
            for key in (
                "device_name",
                "transport",
                "codec",
                "cameras",
                "active_camera_id",
                "facing",
                "preset",
                "target_fps",
                "bitrate_mbps",
                "dim_mode",
                "torch_supported",
                "torch_on",
                "optical_zoom_supported",
                "optical_zoom",
                "optical_zoom_min",
                "optical_zoom_max",
                "auto_rotation",
                "battery",
            ):
                if key in payload:
                    val = payload[key]
                    if key == "auto_rotation":
                        val = int(val) % 360
                        if val not in (0, 90, 180, 270):
                            val = 0
                    setattr(self.phone, key, val)

    def get_effective_settings_snapshot(self) -> Settings:
        """Return Settings snapshot with phone's auto_rotation folded into rotation."""
        with self._lock:
            snap = Settings(**asdict(self.settings))
            if snap.auto_rotate and self.phone.connected:
                snap.rotation = (snap.rotation + self.phone.auto_rotation) % 360
            return snap

    def record_incoming_frame(self, width: int, height: int, fps: float) -> None:
        with self._lock:
            self.phone.src_width = width
            self.phone.src_height = height
            self.phone.in_fps = round(fps, 1)
            self.phone.last_frame_ts = time.monotonic()

    def set_vcam_status(
        self,
        status: str,
        device: str = "",
        backend: str = "",
        error: str = "",
    ) -> None:
        with self._lock:
            self.vcam_status = status
            self.vcam_device = device
            self.vcam_backend = backend
            self.vcam_error = error

    def to_status_dict(self) -> dict[str, Any]:
        with self._lock:
            active_ip = self.settings.active_ip
            if not active_ip and self.interfaces:
                active_ip = self.interfaces[0]["ip"]
            phone_url = f"https://{active_ip}:{self.https_port}/cam" if active_ip else ""
            ca_url = f"https://{active_ip}:{self.https_port}/ca.crt" if active_ip else ""
            return {
                "settings": asdict(self.settings),
                "phone": asdict(self.phone),
                "vcam": {
                    "status": self.vcam_status,
                    "device": self.vcam_device,
                    "backend": self.vcam_backend,
                    "error": self.vcam_error,
                    "fps": round(self.vcam_fps, 1),
                },
                "network": {
                    "active_ip": active_ip,
                    "interfaces": self.interfaces,
                    "http_port": self.http_port,
                    "https_port": self.https_port,
                    "phone_url": phone_url,
                    "ca_url": ca_url,
                },
            }
