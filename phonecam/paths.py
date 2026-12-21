"""Path helpers supporting both dev mode and PyInstaller --onefile frozen exe."""

from __future__ import annotations

import os
import shutil
import sys
from pathlib import Path


def is_frozen() -> bool:
    return bool(getattr(sys, "frozen", False))


def get_bundle_dir() -> Path:
    """Read-only bundled resources root (repo root in dev, sys._MEIPASS in frozen exe)."""
    if is_frozen():
        return Path(sys._MEIPASS)  # type: ignore[attr-defined]
    return Path(__file__).resolve().parent.parent


def get_static_dir() -> Path:
    if is_frozen():
        return get_bundle_dir() / "phonecam" / "static"
    return Path(__file__).resolve().parent / "static"


def get_data_dir() -> Path:
    """Permanent writable directory for config, TLS certs, logs, and registered driver DLLs."""
    if is_frozen():
        base = Path(os.environ.get("LOCALAPPDATA") or Path.home() / "AppData" / "Local")
        d = base / "PhoneCam"
        d.mkdir(parents=True, exist_ok=True)
        return d
    return Path(__file__).resolve().parent.parent


def ensure_permanent_driver_files() -> Path:
    """Ensure UnityCapture DLLs and PowerShell scripts exist in a permanent location (safe for regsvr32)."""
    src_dir = get_bundle_dir() / "driver"
    dst_dir = get_data_dir() / "driver"
    dst_dir.mkdir(parents=True, exist_ok=True)

    if src_dir.resolve() != dst_dir.resolve():
        for name in (
            "UnityCaptureFilter64.dll",
            "UnityCaptureFilter32.dll",
            "install-driver.ps1",
            "uninstall-driver.ps1",
        ):
            src = src_dir / name
            dst = dst_dir / name
            if src.exists():
                if not dst.exists() or src.stat().st_size != dst.stat().st_size or name.endswith(".ps1"):
                    try:
                        shutil.copy2(src, dst)
                    except PermissionError:
                        # DLL may already be loaded by another app; keep existing copy
                        pass

    return dst_dir
