"""Windows helpers: single-instance mutex, driver install/uninstall runner, and autostart registry."""

from __future__ import annotations

import ctypes
import subprocess
import sys
import winreg
from pathlib import Path

from phonecam.paths import ensure_permanent_driver_files, is_frozen

_RUN_KEY = r"Software\Microsoft\Windows\CurrentVersion\Run"
_RUN_NAME = "PhoneCam"


class SingleInstanceLock:
    """Prevents duplicate PhoneCam instances on Windows using a named mutex."""

    def __init__(self, name: str = "Local\\PhoneCam_SingleInstance_v1") -> None:
        self._name = name
        self._handle = None
        self.already_running = False

    def acquire(self) -> bool:
        kernel32 = ctypes.windll.kernel32
        kernel32.CreateMutexW.argtypes = [ctypes.c_void_p, ctypes.c_bool, ctypes.c_wchar_p]
        kernel32.CreateMutexW.restype = ctypes.c_void_p
        kernel32.GetLastError.restype = ctypes.c_uint32

        handle = kernel32.CreateMutexW(None, False, self._name)
        err = kernel32.GetLastError()
        self._handle = handle
        # ERROR_ALREADY_EXISTS = 183
        if err == 183:
            self.already_running = True
            return False
        return True

    def release(self) -> None:
        if self._handle:
            try:
                ctypes.windll.kernel32.CloseHandle(self._handle)
            except Exception:
                pass
            self._handle = None


def _run_powershell_script(script_path: Path, extra_args: list[str] | None = None) -> int:
    args = ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(script_path)]
    if extra_args:
        args.extend(extra_args)

    for shell in ("pwsh", "powershell"):
        try:
            proc = subprocess.run(
                [shell, *args],
                timeout=120,
                creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
            )
            return proc.returncode
        except FileNotFoundError:
            continue
    return 1


def install_driver(camera_name: str = "PhoneCam", https_port: int = 8443) -> int:
    driver_dir = ensure_permanent_driver_files()
    script = driver_dir / "install-driver.ps1"
    if not script.exists():
        return 1
    return _run_powershell_script(
        script,
        [
            "-CameraName",
            camera_name,
            "-HttpsPort",
            str(https_port),
            "-AppExe",
            sys.executable,
        ],
    )


def uninstall_driver() -> int:
    driver_dir = ensure_permanent_driver_files()
    script = driver_dir / "uninstall-driver.ps1"
    if not script.exists():
        return 1
    return _run_powershell_script(script)


def is_autostart_enabled() -> bool:
    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, _RUN_KEY, 0, winreg.KEY_READ) as key:
            val, _ = winreg.QueryValueEx(key, _RUN_NAME)
            return bool(val)
    except FileNotFoundError:
        return False
    except OSError:
        return False


def set_autostart(enabled: bool) -> bool:
    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, _RUN_KEY, 0, winreg.KEY_SET_VALUE) as key:
            if enabled:
                if is_frozen():
                    cmd = f'"{sys.executable}" --no-browser'
                else:
                    pythonw = Path(sys.executable).with_name("pythonw.exe")
                    exe = str(pythonw if pythonw.exists() else sys.executable)
                    cmd = f'"{exe}" -m phonecam --no-browser'
                winreg.SetValueEx(key, _RUN_NAME, 0, winreg.REG_SZ, cmd)
            else:
                try:
                    winreg.DeleteValue(key, _RUN_NAME)
                except FileNotFoundError:
                    pass
        return True
    except OSError:
        return False
