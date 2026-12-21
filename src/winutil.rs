//! Windows utilities: single-instance mutex, 1ms timer, driver installer, autostart, browser launch.

use crate::paths::ensure_permanent_driver_files;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_SZ,
};
use windows::Win32::System::Threading::CreateMutexW;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE_NAME: &str = "PhoneCam";

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

pub struct SingleInstanceLock {
    handle: Option<HANDLE>,
}

impl SingleInstanceLock {
    pub fn try_acquire() -> Option<Self> {
        let name = to_wide(r"Local\PhoneCam_SingleInstance_v1");
        unsafe {
            let handle = CreateMutexW(None, false, PCWSTR(name.as_ptr())).ok()?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(handle);
                return None;
            }
            Some(Self { handle: Some(handle) })
        }
    }
}

impl Drop for SingleInstanceLock {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
    }
}

pub struct HighResTimerGuard;

impl HighResTimerGuard {
    pub fn new() -> Self {
        unsafe {
            timeBeginPeriod(1);
        }
        Self
    }
}

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        unsafe {
            timeEndPeriod(1);
        }
    }
}

pub fn open_url_or_path(target: &str) {
    let _ = Command::new("cmd")
        .args(["/C", "start", "", target])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

fn run_ps_script(script: &Path, extra_args: &[&str]) -> i32 {
    let script_str = script.to_string_lossy().to_string();
    let mut args = vec!["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", &script_str];
    args.extend_from_slice(extra_args);

    for shell in ["pwsh", "powershell"] {
        if let Ok(status) = Command::new(shell)
            .args(&args)
            .creation_flags(CREATE_NO_WINDOW)
            .status()
        {
            return status.code().unwrap_or(1);
        }
    }
    1
}

pub fn install_driver(camera_name: &str, https_port: u16) -> i32 {
    let drv_dir = ensure_permanent_driver_files();
    let script = drv_dir.join("install-driver.ps1");
    let exe_str = std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let port_str = https_port.to_string();
    run_ps_script(
        &script,
        &[
            "-CameraName",
            camera_name,
            "-HttpsPort",
            &port_str,
            "-AppExe",
            &exe_str,
        ],
    )
}

pub fn uninstall_driver() -> i32 {
    let drv_dir = ensure_permanent_driver_files();
    let script = drv_dir.join("uninstall-driver.ps1");
    run_ps_script(&script, &[])
}

pub fn is_autostart_enabled() -> bool {
    let subkey = to_wide(RUN_SUBKEY);
    let val_name = to_wide(RUN_VALUE_NAME);
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return false;
        }
        let mut size: u32 = 0;
        let ok = RegQueryValueExW(
            hkey,
            PCWSTR(val_name.as_ptr()),
            None,
            None,
            None,
            Some(&mut size),
        )
        .is_ok()
            && size > 2;
        let _ = RegCloseKey(hkey);
        ok
    }
}

pub fn set_autostart(enabled: bool) -> bool {
    let subkey = to_wide(RUN_SUBKEY);
    let val_name = to_wide(RUN_VALUE_NAME);
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        )
        .is_err()
        {
            return false;
        }
        let ok = if enabled {
            let exe = std::env::current_exe()
                .ok()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            let cmd = format!("\"{exe}\" --no-browser");
            let wide = to_wide(&cmd);
            let bytes = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
            RegSetValueExW(hkey, PCWSTR(val_name.as_ptr()), 0, REG_SZ, Some(bytes)).is_ok()
        } else {
            let _ = RegDeleteValueW(hkey, PCWSTR(val_name.as_ptr()));
            true
        };
        let _ = RegCloseKey(hkey);
        ok
    }
}

/// Read UnityCapture custom friendly name from HKCR\CLSID\{5C2CD55C-92AD-4999-8666-912BD3E70010}
pub fn find_registered_unity_capture_device() -> Option<(i32, String)> {
    use windows::Win32::System::Registry::HKEY_CLASSES_ROOT;

    for num in 0..=40i32 {
        let offset = 0x10 + num + if num > 0 { 1 } else { 0 };
        let key_str = format!(r"CLSID\{{5C2CD55C-92AD-4999-8666-912BD3E700{:02X}}}", offset);
        let wide_key = to_wide(&key_str);
        unsafe {
            let mut hkey = HKEY::default();
            if RegOpenKeyExW(
                HKEY_CLASSES_ROOT,
                PCWSTR(wide_key.as_ptr()),
                0,
                KEY_READ,
                &mut hkey,
            )
            .is_err()
            {
                continue;
            }
            let mut buf = [0u16; 256];
            let mut byte_len = (buf.len() * 2) as u32;
            let res = RegQueryValueExW(
                hkey,
                PCWSTR::null(),
                None,
                None,
                Some(buf.as_mut_ptr() as *mut u8),
                Some(&mut byte_len),
            );
            let _ = RegCloseKey(hkey);
            if res.is_ok() && byte_len >= 2 {
                let len_u16 = (byte_len as usize / 2).min(buf.len());
                let name = String::from_utf16_lossy(&buf[..len_u16])
                    .trim_end_matches('\0')
                    .trim()
                    .to_string();
                if !name.is_empty() {
                    return Some((num, name));
                }
            }
        }
    }
    let _ = PWSTR::null();
    None
}
