//! Android USB mode helper via adb reverse.

use serde::Serialize;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Serialize)]
pub struct AdbDevice {
    pub serial: String,
    pub state: String,
    pub model: String,
}

pub fn find_adb() -> Option<PathBuf> {
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let p = dir.join("adb.exe");
            if p.exists() {
                return Some(p);
            }
        }
    }
    let local = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_default();
    let candidates = [
        local.join("Android").join("Sdk").join("platform-tools").join("adb.exe"),
        PathBuf::from(r"C:\Android\platform-tools\adb.exe"),
        PathBuf::from(r"C:\platform-tools\adb.exe"),
    ];
    candidates.into_iter().find(|p| p.exists())
}

fn run_adb(adb: &PathBuf, args: &[&str]) -> (bool, String, String) {
    match Command::new(adb)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        Ok(out) => (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ),
        Err(e) => (false, String::new(), e.to_string()),
    }
}

pub fn list_adb_devices() -> (bool, Vec<AdbDevice>) {
    let Some(adb) = find_adb() else {
        return (false, Vec::new());
    };
    let (ok, stdout, _) = run_adb(&adb, &["devices", "-l"]);
    if !ok {
        return (true, Vec::new());
    }

    let mut devices = Vec::new();
    for line in stdout.lines().skip(1) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() < 2 {
            continue;
        }
        let serial = parts[0].to_string();
        let state = parts[1].to_string();
        let mut model = serial.clone();
        for tok in &parts[2..] {
            if let Some(m) = tok.strip_prefix("model:") {
                model = m.replace('_', " ");
                break;
            }
        }
        devices.push(AdbDevice { serial, state, model });
    }
    (true, devices)
}

pub fn setup_android_usb(
    http_port: u16,
    https_port: u16,
    serial: Option<&str>,
) -> serde_json::Value {
    let Some(adb) = find_adb() else {
        return serde_json::json!({
            "ok": false,
            "error": "ADB не найден на ПК (установи Android Platform-Tools или добавь adb.exe в PATH)."
        });
    };

    let (_, devices) = list_adb_devices();
    let ready: Vec<&AdbDevice> = devices.iter().filter(|d| d.state == "device").collect();
    if ready.is_empty() {
        if devices.iter().any(|d| d.state == "unauthorized") {
            return serde_json::json!({
                "ok": false,
                "error": "Подтверди запрос «Разрешить отладку по USB» на экране телефона и попробуй снова."
            });
        }
        return serde_json::json!({
            "ok": false,
            "error": "Android-телефон по USB не найден. Подключи кабель и включи «Отладку по USB»."
        });
    }

    let target = serial
        .and_then(|s| ready.iter().copied().find(|d| d.serial == s))
        .unwrap_or(ready[0]);

    let tcp_http = format!("tcp:{http_port}");
    let tcp_https = format!("tcp:{https_port}");

    let (ok1, _, err1) = run_adb(&adb, &["-s", &target.serial, "reverse", &tcp_http, &tcp_http]);
    if !ok1 {
        return serde_json::json!({
            "ok": false,
            "error": format!("adb reverse {tcp_http} не удался: {err1}")
        });
    }
    let _ = run_adb(&adb, &["-s", &target.serial, "reverse", &tcp_https, &tcp_https]);

    let usb_url = format!("http://localhost:{http_port}/cam?usb=1");
    let _ = run_adb(
        &adb,
        &[
            "-s",
            &target.serial,
            "shell",
            "am",
            "start",
            "-a",
            "android.intent.action.VIEW",
            "-d",
            &usb_url,
        ],
    );

    serde_json::json!({
        "ok": true,
        "device": target.model,
        "serial": target.serial,
        "url": usb_url,
    })
}
