//! Embedded assets and permanent %LOCALAPPDATA%\PhoneCam directory management.

use std::fs;
use std::path::PathBuf;

pub const DASHBOARD_HTML: &str = include_str!("../phonecam/static/dashboard.html");
pub const PHONE_HTML: &str = include_str!("../phonecam/static/phone.html");

const UNITY_CAPTURE_DLL_64: &[u8] = include_bytes!("../driver/UnityCaptureFilter64.dll");
const UNITY_CAPTURE_DLL_32: &[u8] = include_bytes!("../driver/UnityCaptureFilter32.dll");
const INSTALL_DRIVER_PS1: &str = include_str!("../driver/install-driver.ps1");
const UNINSTALL_DRIVER_PS1: &str = include_str!("../driver/uninstall-driver.ps1");

pub fn get_data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let dir = base.join("PhoneCam");
    let _ = fs::create_dir_all(&dir);
    dir
}

/// Extract UnityCapture DLLs and installer scripts to a permanent path safe for regsvr32.
pub fn ensure_permanent_driver_files() -> PathBuf {
    let drv_dir = get_data_dir().join("driver");
    let _ = fs::create_dir_all(&drv_dir);

    let files: &[(&str, &[u8], bool)] = &[
        ("UnityCaptureFilter64.dll", UNITY_CAPTURE_DLL_64, false),
        ("UnityCaptureFilter32.dll", UNITY_CAPTURE_DLL_32, false),
        ("install-driver.ps1", INSTALL_DRIVER_PS1.as_bytes(), true),
        ("uninstall-driver.ps1", UNINSTALL_DRIVER_PS1.as_bytes(), true),
    ];

    for (name, bytes, always_overwrite) in files {
        let dst = drv_dir.join(name);
        let need_write = if *always_overwrite || !dst.exists() {
            true
        } else {
            fs::metadata(&dst).map(|m| m.len() != bytes.len() as u64).unwrap_or(true)
        };
        if need_write {
            // DLL may be loaded by another app; ignore sharing violation if already extracted
            let _ = fs::write(&dst, bytes);
        }
    }

    drv_dir
}
