//! Native Windows System Tray icon & menu running cleanly on the Win32 main UI thread.

use crate::paths::get_data_dir;
use crate::state::AppState;
use crate::vcam::VirtualCameraWorker;
use crate::winutil::{install_driver, is_autostart_enabled, open_url_or_path, set_autostart};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE, WM_QUIT,
};

fn build_rgba_icon(accent: [u8; 3]) -> Icon {
    let size = 32usize;
    let mut rgba = vec![0u8; size * size * 4];
    let c = (size as f32 - 1.0) * 0.5;
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - c;
            let dy = y as f32 - c;
            let dist = (dx * dx + dy * dy).sqrt();
            let o = (y * size + x) * 4;
            let (r, g, b, a) = if dist > 14.8 {
                (0, 0, 0, 0)
            } else if dist > 12.2 {
                (accent[0], accent[1], accent[2], 255)
            } else if dist > 8.6 {
                (15, 23, 42, 255)
            } else if dist > 6.6 {
                (226, 232, 240, 255)
            } else if dist > 4.2 {
                (15, 23, 42, 255)
            } else {
                (accent[0], accent[1], accent[2], 255)
            };
            rgba[o] = r;
            rgba[o + 1] = g;
            rgba[o + 2] = b;
            rgba[o + 3] = a;
        }
    }
    Icon::from_rgba(rgba, size as u32, size as u32).expect("valid tray icon")
}

pub fn run_tray_loop(
    state: Arc<AppState>,
    vcam: Arc<VirtualCameraWorker>,
    dashboard_url: String,
    https_port: u16,
    open_browser: bool,
) {
    let icon_waiting = build_rgba_icon([56, 189, 248]);
    let icon_live = build_rgba_icon([16, 185, 129]);
    let icon_paused = build_rgba_icon([245, 158, 11]);
    let icon_error = build_rgba_icon([239, 68, 68]);

    let item_status = MenuItem::new("○ Ожидание телефона...", false, None);
    let item_open = MenuItem::new("Открыть панель управления", true, None);
    let item_pause = MenuItem::new("Пауза (скрыть видео)", true, None);
    let item_driver = MenuItem::new("Установить / починить драйвер (UAC)", true, None);
    let item_autostart = CheckMenuItem::new("Автозапуск с Windows", true, is_autostart_enabled(), None);
    let item_data = MenuItem::new("Открыть папку настроек и логов", true, None);
    let item_quit = MenuItem::new("Выход", true, None);

    let menu = Menu::new();
    let _ = menu.append(&item_status);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&item_open);
    let _ = menu.append(&item_pause);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&item_driver);
    let _ = menu.append(&item_autostart);
    let _ = menu.append(&item_data);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&item_quit);

    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("PhoneCam")
        .with_icon(icon_waiting.clone())
        .build()
        .expect("create tray icon");

    if open_browser {
        let url = dashboard_url.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(250));
            open_url_or_path(&url);
        });
    }

    let id_open = item_open.id().clone();
    let id_pause = item_pause.id().clone();
    let id_driver = item_driver.id().clone();
    let id_autostart = item_autostart.id().clone();
    let id_data = item_data.id().clone();
    let id_quit = item_quit.id().clone();

    let mut last_kind = "";
    let mut last_refresh = Instant::now() - Duration::from_secs(1);

    loop {
        // Pump all pending Win32 messages on the UI thread
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        // Handle tray left-click
        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = ev
            {
                open_url_or_path(&dashboard_url);
            }
        }

        // Handle context menu selections
        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            if ev.id == id_open {
                open_url_or_path(&dashboard_url);
            } else if ev.id == id_pause {
                let cur = state.get_settings().paused;
                state.update_settings(&serde_json::json!({ "paused": !cur }));
            } else if ev.id == id_driver {
                let vcam_c = vcam.clone();
                thread::spawn(move || {
                    if install_driver("PhoneCam", https_port) == 0 {
                        vcam_c.request_reopen();
                    }
                });
            } else if ev.id == id_autostart {
                let next = !is_autostart_enabled();
                set_autostart(next);
                item_autostart.set_checked(is_autostart_enabled());
            } else if ev.id == id_data {
                let dir = get_data_dir();
                open_url_or_path(&dir.to_string_lossy());
            } else if ev.id == id_quit {
                return;
            }
        }

        // Refresh tray icon & status every 500ms
        if last_refresh.elapsed() >= Duration::from_millis(500) {
            last_refresh = Instant::now();
            let status = state.to_status_json();
            let paused = status["settings"]["paused"].as_bool().unwrap_or(false);
            let connected = status["phone"]["connected"].as_bool().unwrap_or(false);
            let vcam_ok = status["vcam"]["status"].as_str() == Some("active");
            let sw = status["phone"]["src_width"].as_u64().unwrap_or(0);
            let sh = status["phone"]["src_height"].as_u64().unwrap_or(0);
            let in_fps = status["phone"]["in_fps"].as_f64().unwrap_or(0.0);

            let (kind, status_txt, tip) = if paused {
                ("paused", "⏸ Камера на паузе".to_string(), "PhoneCam — Пауза".to_string())
            } else if connected {
                let s = format!("● В эфире: {sw}×{sh} @ {in_fps:.0}fps");
                ("live", s.clone(), format!("PhoneCam — {sw}×{sh} @ {in_fps:.0}fps"))
            } else if !vcam_ok {
                ("error", "⚠ Нужна установка драйвера".to_string(), "PhoneCam — Нужен драйвер".to_string())
            } else {
                ("waiting", "○ Ожидание телефона...".to_string(), "PhoneCam — Ожидание".to_string())
            };

            item_status.set_text(status_txt);
            item_pause.set_text(if paused {
                "Возобновить камеру"
            } else {
                "Пауза (скрыть видео)"
            });

            if kind != last_kind {
                let ic = match kind {
                    "live" => icon_live.clone(),
                    "paused" => icon_paused.clone(),
                    "error" => icon_error.clone(),
                    _ => icon_waiting.clone(),
                };
                let _ = tray.set_icon(Some(ic));
                last_kind = kind;
            }
            let _ = tray.set_tooltip(Some(tip));
        }

        thread::sleep(Duration::from_millis(30));
    }
}
