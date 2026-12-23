//! Thread-safe application state, settings persistence, and live telemetry.

use crate::network::NetworkInterface;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::sync::RwLock;
use std::time::Instant;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub out_width: u32,
    pub out_height: u32,
    pub out_fps: u32,
    pub mirror_h: bool,
    pub mirror_v: bool,
    pub rotation: i32,
    pub auto_rotate: bool,
    pub fit_mode: String,
    pub zoom: f32,
    pub pan_x: f32,
    pub pan_y: f32,
    pub brightness: f32,
    pub contrast: f32,
    pub saturation: f32,
    pub warmth: f32,
    pub paused: bool,
    pub frozen: bool,
    pub active_ip: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            out_width: 1920,
            out_height: 1080,
            out_fps: 30,
            mirror_h: false,
            mirror_v: false,
            rotation: 0,
            auto_rotate: true,
            fit_mode: "cover".to_string(),
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            warmth: 0.0,
            paused: false,
            frozen: false,
            active_ip: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhoneCameraInfo {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PhoneTelemetry {
    pub connected: bool,
    pub device_name: String,
    pub transport: String,
    pub codec: String,
    pub src_width: u32,
    pub src_height: u32,
    pub in_fps: f32,
    pub rx_mbps: f32,
    pub pli_count: u64,
    pub cameras: Vec<PhoneCameraInfo>,
    pub active_camera_id: String,
    pub facing: String,
    pub preset: String,
    pub target_fps: u32,
    pub bitrate_mbps: u32,
    pub dim_mode: bool,
    pub torch_supported: bool,
    pub torch_on: bool,
    pub optical_zoom_supported: bool,
    pub optical_zoom: f32,
    pub optical_zoom_min: f32,
    pub optical_zoom_max: f32,
    pub auto_rotation: i32,
    pub battery: Option<i32>,
    #[serde(skip_serializing)]
    pub connected_instant: Option<Instant>,
    #[serde(skip_serializing)]
    pub last_frame_instant: Option<Instant>,
}

impl Default for PhoneTelemetry {
    fn default() -> Self {
        Self {
            connected: false,
            device_name: String::new(),
            transport: String::new(),
            codec: String::new(),
            src_width: 0,
            src_height: 0,
            in_fps: 0.0,
            rx_mbps: 0.0,
            pli_count: 0,
            cameras: Vec::new(),
            active_camera_id: String::new(),
            facing: "environment".to_string(),
            preset: "1080p".to_string(),
            target_fps: 30,
            bitrate_mbps: 12,
            dim_mode: false,
            torch_supported: false,
            torch_on: false,
            optical_zoom_supported: false,
            optical_zoom: 1.0,
            optical_zoom_min: 1.0,
            optical_zoom_max: 1.0,
            auto_rotation: 0,
            battery: None,
            connected_instant: None,
            last_frame_instant: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct VcamStatus {
    pub status: String,
    pub device: String,
    pub backend: String,
    pub error: String,
    pub fps: f32,
}

struct InnerState {
    settings: Settings,
    phone: PhoneTelemetry,
    vcam: VcamStatus,
    http_port: u16,
    https_port: u16,
    interfaces: Vec<NetworkInterface>,
}

pub struct AppState {
    config_path: PathBuf,
    inner: RwLock<InnerState>,
}

impl AppState {
    pub fn new(config_path: PathBuf, http_port: u16, https_port: u16) -> Self {
        let mut settings = fs::read_to_string(&config_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Settings>(&s).ok())
            .unwrap_or_default();
        settings.paused = false;
        settings.frozen = false;

        Self {
            config_path,
            inner: RwLock::new(InnerState {
                settings,
                phone: PhoneTelemetry::default(),
                vcam: VcamStatus {
                    status: "initializing".to_string(),
                    device: String::new(),
                    backend: String::new(),
                    error: String::new(),
                    fps: 0.0,
                },
                http_port,
                https_port,
                interfaces: Vec::new(),
            }),
        }
    }

    fn save_config(&self, settings: &Settings) {
        let mut to_save = settings.clone();
        to_save.paused = false;
        to_save.frozen = false;
        if let Ok(json) = serde_json::to_string_pretty(&to_save) {
            let _ = fs::write(&self.config_path, json);
        }
    }

    pub fn set_interfaces(&self, interfaces: Vec<NetworkInterface>) {
        let mut g = self.inner.write().unwrap();
        let valid_cur = !g.settings.active_ip.is_empty()
            && interfaces.iter().any(|i| i.ip == g.settings.active_ip);
        if !valid_cur {
            if let Some(first) = interfaces.first() {
                g.settings.active_ip = first.ip.clone();
                self.save_config(&g.settings);
            }
        }
        g.interfaces = interfaces;
    }

    pub fn get_settings(&self) -> Settings {
        self.inner.read().unwrap().settings.clone()
    }

    pub fn get_effective_settings(&self) -> Settings {
        let g = self.inner.read().unwrap();
        let mut s = g.settings.clone();
        if s.auto_rotate && g.phone.connected {
            s.rotation = (s.rotation + g.phone.auto_rotation).rem_euclid(360);
        }
        s
    }

    pub fn update_settings(&self, patch: &Value) -> (Settings, bool) {
        let mut g = self.inner.write().unwrap();
        let prev = (g.settings.out_width, g.settings.out_height, g.settings.out_fps);

        if let Some(v) = patch.get("out_width").and_then(|v| v.as_u64()) {
            g.settings.out_width = (v as u32).clamp(320, 3840);
        }
        if let Some(v) = patch.get("out_height").and_then(|v| v.as_u64()) {
            g.settings.out_height = (v as u32).clamp(240, 2160);
        }
        if let Some(v) = patch.get("out_fps").and_then(|v| v.as_u64()) {
            g.settings.out_fps = if v >= 50 { 60 } else { 30 };
        }
        if let Some(v) = patch.get("mirror_h").and_then(|v| v.as_bool()) {
            g.settings.mirror_h = v;
        }
        if let Some(v) = patch.get("mirror_v").and_then(|v| v.as_bool()) {
            g.settings.mirror_v = v;
        }
        if let Some(v) = patch.get("rotation").and_then(|v| v.as_i64()) {
            let r = (v as i32).rem_euclid(360);
            if matches!(r, 0 | 90 | 180 | 270) {
                g.settings.rotation = r;
            }
        }
        if let Some(v) = patch.get("auto_rotate").and_then(|v| v.as_bool()) {
            g.settings.auto_rotate = v;
        }
        if let Some(v) = patch.get("fit_mode").and_then(|v| v.as_str()) {
            if v == "cover" || v == "contain" {
                g.settings.fit_mode = v.to_string();
            }
        }
        if let Some(v) = patch.get("zoom").and_then(|v| v.as_f64()) {
            g.settings.zoom = ((v as f32).clamp(1.0, 3.0) * 100.0).round() / 100.0;
        }
        if let Some(v) = patch.get("pan_x").and_then(|v| v.as_f64()) {
            g.settings.pan_x = ((v as f32).clamp(-1.0, 1.0) * 100.0).round() / 100.0;
        }
        if let Some(v) = patch.get("pan_y").and_then(|v| v.as_f64()) {
            g.settings.pan_y = ((v as f32).clamp(-1.0, 1.0) * 100.0).round() / 100.0;
        }
        if let Some(v) = patch.get("brightness").and_then(|v| v.as_f64()) {
            g.settings.brightness = ((v as f32).clamp(-50.0, 50.0) * 10.0).round() / 10.0;
        }
        if let Some(v) = patch.get("contrast").and_then(|v| v.as_f64()) {
            g.settings.contrast = ((v as f32).clamp(0.5, 1.8) * 100.0).round() / 100.0;
        }
        if let Some(v) = patch.get("saturation").and_then(|v| v.as_f64()) {
            g.settings.saturation = ((v as f32).clamp(0.0, 2.0) * 100.0).round() / 100.0;
        }
        if let Some(v) = patch.get("warmth").and_then(|v| v.as_f64()) {
            g.settings.warmth = ((v as f32).clamp(-30.0, 30.0) * 10.0).round() / 10.0;
        }
        if let Some(v) = patch.get("paused").and_then(|v| v.as_bool()) {
            g.settings.paused = v;
        }
        if let Some(v) = patch.get("frozen").and_then(|v| v.as_bool()) {
            g.settings.frozen = v;
        }
        if let Some(v) = patch.get("active_ip").and_then(|v| v.as_str()) {
            g.settings.active_ip = v.trim().to_string();
        }

        let now = (g.settings.out_width, g.settings.out_height, g.settings.out_fps);
        self.save_config(&g.settings);
        (g.settings.clone(), now != prev)
    }

    pub fn reset_adjustments(&self) -> Settings {
        let mut g = self.inner.write().unwrap();
        g.settings.mirror_h = false;
        g.settings.mirror_v = false;
        g.settings.rotation = 0;
        g.settings.fit_mode = "cover".to_string();
        g.settings.zoom = 1.0;
        g.settings.pan_x = 0.0;
        g.settings.pan_y = 0.0;
        g.settings.brightness = 0.0;
        g.settings.contrast = 1.0;
        g.settings.saturation = 1.0;
        g.settings.warmth = 0.0;
        self.save_config(&g.settings);
        g.settings.clone()
    }

    pub fn set_phone_connected(&self, connected: bool, device_name: &str, transport: &str) {
        let mut g = self.inner.write().unwrap();
        g.phone.connected = connected;
        if connected {
            if g.phone.connected_instant.is_none() {
                g.phone.connected_instant = Some(Instant::now());
            }
            if !device_name.is_empty() {
                g.phone.device_name = device_name.to_string();
            }
            if !transport.is_empty() {
                g.phone.transport = transport.to_string();
            }
        } else {
            g.phone.transport.clear();
            g.phone.codec.clear();
            g.phone.src_width = 0;
            g.phone.src_height = 0;
            g.phone.in_fps = 0.0;
            g.phone.rx_mbps = 0.0;
            g.phone.pli_count = 0;
            g.phone.cameras.clear();
            g.phone.torch_on = false;
            g.phone.dim_mode = false;
            g.phone.auto_rotation = 0;
            g.phone.connected_instant = None;
            g.phone.last_frame_instant = None;
        }
    }

    pub fn is_stream_stale(&self, max_age: std::time::Duration) -> bool {
        let g = self.inner.read().unwrap();
        if !g.phone.connected {
            return false;
        }
        if let Some(last) = g.phone.last_frame_instant {
            return last.elapsed() > max_age;
        }
        if let Some(conn_ts) = g.phone.connected_instant {
            return conn_ts.elapsed() > max_age + std::time::Duration::from_secs(4);
        }
        false
    }

    pub fn update_phone_telemetry(&self, payload: &Value) {
        let mut g = self.inner.write().unwrap();
        if let Some(v) = payload.get("device_name").and_then(|v| v.as_str()) {
            g.phone.device_name = v.chars().take(80).collect();
        }
        if let Some(v) = payload.get("transport").and_then(|v| v.as_str()) {
            g.phone.transport = v.to_string();
        }
        if let Some(v) = payload.get("codec").and_then(|v| v.as_str()) {
            g.phone.codec = v.to_string();
        }
        if let Some(v) = payload.get("cameras") {
            if let Ok(cams) = serde_json::from_value::<Vec<PhoneCameraInfo>>(v.clone()) {
                g.phone.cameras = cams;
            }
        }
        if let Some(v) = payload.get("active_camera_id").and_then(|v| v.as_str()) {
            g.phone.active_camera_id = v.to_string();
        }
        if let Some(v) = payload.get("facing").and_then(|v| v.as_str()) {
            g.phone.facing = v.to_string();
        }
        if let Some(v) = payload.get("preset").and_then(|v| v.as_str()) {
            g.phone.preset = v.to_string();
        }
        if let Some(v) = payload.get("target_fps").and_then(|v| v.as_u64()) {
            g.phone.target_fps = v as u32;
        }
        if let Some(v) = payload.get("bitrate_mbps").and_then(|v| v.as_u64()) {
            g.phone.bitrate_mbps = v as u32;
        }
        if let Some(v) = payload.get("dim_mode").and_then(|v| v.as_bool()) {
            g.phone.dim_mode = v;
        }
        if let Some(v) = payload.get("torch_supported").and_then(|v| v.as_bool()) {
            g.phone.torch_supported = v;
        }
        if let Some(v) = payload.get("torch_on").and_then(|v| v.as_bool()) {
            g.phone.torch_on = v;
        }
        if let Some(v) = payload.get("optical_zoom_supported").and_then(|v| v.as_bool()) {
            g.phone.optical_zoom_supported = v;
        }
        if let Some(v) = payload.get("optical_zoom").and_then(|v| v.as_f64()) {
            g.phone.optical_zoom = v as f32;
        }
        if let Some(v) = payload.get("optical_zoom_min").and_then(|v| v.as_f64()) {
            g.phone.optical_zoom_min = v as f32;
        }
        if let Some(v) = payload.get("optical_zoom_max").and_then(|v| v.as_f64()) {
            g.phone.optical_zoom_max = v as f32;
        }
        if let Some(v) = payload.get("auto_rotation").and_then(|v| v.as_i64()) {
            let r = (v as i32).rem_euclid(360);
            g.phone.auto_rotation = if matches!(r, 0 | 90 | 180 | 270) { r } else { 0 };
        }
        if let Some(v) = payload.get("battery") {
            g.phone.battery = v.as_i64().map(|x| x as i32);
        }
    }

    pub fn record_incoming_frame(&self, width: u32, height: u32, fps: f32) {
        let mut g = self.inner.write().unwrap();
        g.phone.src_width = width;
        g.phone.src_height = height;
        g.phone.in_fps = (fps * 10.0).round() / 10.0;
        g.phone.last_frame_instant = Some(Instant::now());
    }

    pub fn set_rx_mbps(&self, mbps: f32) {
        let mut g = self.inner.write().unwrap();
        g.phone.rx_mbps = (mbps * 10.0).round() / 10.0;
    }

    pub fn inc_pli_count(&self) -> u64 {
        let mut g = self.inner.write().unwrap();
        g.phone.pli_count += 1;
        g.phone.pli_count
    }

    pub fn set_vcam_status(&self, status: &str, device: &str, backend: &str, error: &str) {
        let mut g = self.inner.write().unwrap();
        g.vcam.status = status.to_string();
        g.vcam.device = device.to_string();
        g.vcam.backend = backend.to_string();
        g.vcam.error = error.to_string();
    }

    pub fn set_vcam_fps(&self, fps: f32) {
        let mut g = self.inner.write().unwrap();
        g.vcam.fps = (fps * 10.0).round() / 10.0;
    }

    pub fn phone_url(&self) -> String {
        let g = self.inner.read().unwrap();
        let ip = if !g.settings.active_ip.is_empty() {
            g.settings.active_ip.as_str()
        } else {
            g.interfaces.first().map(|i| i.ip.as_str()).unwrap_or("")
        };
        if ip.is_empty() {
            String::new()
        } else {
            format!("https://{}:{}/cam", ip, g.https_port)
        }
    }

    pub fn to_status_json(&self) -> Value {
        let g = self.inner.read().unwrap();
        let active_ip = if !g.settings.active_ip.is_empty() {
            g.settings.active_ip.clone()
        } else {
            g.interfaces.first().map(|i| i.ip.clone()).unwrap_or_default()
        };
        let phone_url = if active_ip.is_empty() {
            String::new()
        } else {
            format!("https://{}:{}/cam", active_ip, g.https_port)
        };
        let ca_url = if active_ip.is_empty() {
            String::new()
        } else {
            format!("https://{}:{}/ca.crt", active_ip, g.https_port)
        };

        serde_json::json!({
            "settings": g.settings,
            "phone": g.phone,
            "vcam": g.vcam,
            "network": {
                "active_ip": active_ip,
                "interfaces": g.interfaces,
                "http_port": g.http_port,
                "https_port": g.https_port,
                "phone_url": phone_url,
                "ca_url": ca_url,
            }
        })
    }
}
