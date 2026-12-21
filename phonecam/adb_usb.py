"""Android USB mode helper via adb reverse (zero Wi-Fi latency, zero HTTPS warning)."""

from __future__ import annotations

import os
import shutil
import subprocess
from dataclasses import dataclass
from pathlib import Path
from typing import Optional


@dataclass(frozen=True)
class AdbDevice:
    serial: str
    state: str
    model: str


def find_adb() -> Optional[str]:
    """Locate adb.exe on PATH or standard Android SDK platform-tools locations."""
    found = shutil.which("adb")
    if found:
        return found

    local = Path(os.environ.get("LOCALAPPDATA") or Path.home() / "AppData" / "Local")
    candidates = [
        local / "Android" / "Sdk" / "platform-tools" / "adb.exe",
        Path("C:/Android/platform-tools/adb.exe"),
        Path("C:/platform-tools/adb.exe"),
    ]
    for p in candidates:
        if p.exists():
            return str(p)
    return None


def _run_adb(adb_path: str, args: list[str], timeout: float = 5.0) -> tuple[int, str, str]:
    try:
        proc = subprocess.run(
            [adb_path, *args],
            capture_output=True,
            text=True,
            timeout=timeout,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        )
        return proc.returncode, proc.stdout.strip(), proc.stderr.strip()
    except Exception as exc:
        return 1, "", str(exc)


def list_adb_devices() -> tuple[Optional[str], list[AdbDevice]]:
    adb = find_adb()
    if not adb:
        return None, []

    code, out, _ = _run_adb(adb, ["devices", "-l"], timeout=4.0)
    if code != 0:
        return adb, []

    devices: list[AdbDevice] = []
    for line in out.splitlines()[1:]:
        line = line.strip()
        if not line:
            continue
        parts = line.split()
        if len(parts) < 2:
            continue
        serial, state = parts[0], parts[1]
        model = serial
        for tok in parts[2:]:
            if tok.startswith("model:"):
                model = tok.split(":", 1)[1].replace("_", " ")
                break
        devices.append(AdbDevice(serial=serial, state=state, model=model))
    return adb, devices


def setup_android_usb(
    http_port: int = 8080,
    https_port: int = 8443,
    serial: Optional[str] = None,
    open_browser: bool = True,
) -> dict[str, object]:
    """Configure adb reverse over USB and optionally open http://localhost:<http_port>/cam on Android."""
    adb, devices = list_adb_devices()
    if not adb:
        return {
            "ok": False,
            "error": "ADB не найден на ПК (установи Android Platform-Tools или добавь adb.exe в PATH).",
        }

    ready = [d for d in devices if d.state == "device"]
    if not ready:
        if any(d.state == "unauthorized" for d in devices):
            return {
                "ok": False,
                "error": "Подтверди запрос «Разрешить отладку по USB» на экране телефона и попробуй снова.",
            }
        return {
            "ok": False,
            "error": "Android-телефон по USB не найден. Подключи кабель и включи «Отладку по USB».",
        }

    target = next((d for d in ready if d.serial == serial), ready[0])
    prefix = ["-s", target.serial]

    # Forward both HTTP (localhost = secure context in Android Chrome, zero TLS warning!) and HTTPS
    code1, _, err1 = _run_adb(adb, [*prefix, "reverse", f"tcp:{http_port}", f"tcp:{http_port}"])
    if code1 != 0:
        return {"ok": False, "error": f"adb reverse tcp:{http_port} не удался: {err1}"}

    _run_adb(adb, [*prefix, "reverse", f"tcp:{https_port}", f"tcp:{https_port}"])

    usb_url = f"http://localhost:{http_port}/cam?usb=1"
    if open_browser:
        _run_adb(
            adb,
            [
                *prefix,
                "shell",
                "am",
                "start",
                "-a",
                "android.intent.action.VIEW",
                "-d",
                usb_url,
            ],
        )

    return {
        "ok": True,
        "device": target.model,
        "serial": target.serial,
        "url": usb_url,
    }
