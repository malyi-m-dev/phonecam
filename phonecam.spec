# -*- mode: python ; coding: utf-8 -*-

from pathlib import Path
from PyInstaller.utils.hooks import collect_all, collect_submodules

root = Path(SPECPATH)

datas = [
    (str(root / "phonecam" / "static" / "dashboard.html"), "phonecam/static"),
    (str(root / "phonecam" / "static" / "phone.html"), "phonecam/static"),
    (str(root / "driver" / "UnityCaptureFilter64.dll"), "driver"),
    (str(root / "driver" / "UnityCaptureFilter32.dll"), "driver"),
    (str(root / "driver" / "install-driver.ps1"), "driver"),
    (str(root / "driver" / "uninstall-driver.ps1"), "driver"),
]

binaries = []
hiddenimports = [
    "pystray._win32",
    "qrcode.image.pil",
    "PIL._tkinter_finder",
    "cffi",
    "_cffi_backend",
    "dns.rdtypes",
    "dns.rdtypes.ANY",
    "dns.rdtypes.IN",
    "ifaddr",
]

for pkg in ("pyvirtualcam", "pylibsrtp", "av", "aiortc", "aioice"):
    d, b, h = collect_all(pkg)
    datas += d
    binaries += b
    hiddenimports += h

# Ensure all cryptography & dns submodules are present for TLS/ICE
hiddenimports += collect_submodules("cryptography")
hiddenimports += collect_submodules("dns")

icon_path = root / "assets" / "phonecam.ico"

a = Analysis(
    [str(root / "phonecam" / "launcher.py")],
    pathex=[str(root)],
    binaries=binaries,
    datas=datas,
    hiddenimports=hiddenimports,
    hookspath=[],
    hooksconfig={},
    runtime_hooks=[],
    excludes=[
        "tkinter",
        "_tkinter",
        "matplotlib",
        "scipy",
        "pandas",
        "pytest",
        "pydoc",
        "doctest",
    ],
    noarchive=False,
    optimize=1,
)

pyz = PYZ(a.pure)

exe = EXE(
    pyz,
    a.scripts,
    a.binaries,
    a.datas,
    [],
    name="PhoneCam",
    debug=False,
    bootloader_ignore_signals=False,
    strip=False,
    upx=False,
    upx_exclude=[],
    runtime_tmpdir=None,
    console=False,
    disable_windowed_traceback=False,
    argv_emulation=False,
    target_arch=None,
    codesign_identity=None,
    entitlements_file=None,
    icon=str(icon_path) if icon_path.exists() else None,
)
