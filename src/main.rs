#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod adb;
mod certs;
mod h264;
mod network;
mod paths;
mod processing;
mod rtp_h264;
mod server;
mod state;
mod tray;
mod vcam;
mod winutil;

use crate::paths::get_data_dir;
use crate::server::start_servers;
use crate::state::AppState;
use crate::vcam::VirtualCameraWorker;
use crate::winutil::{
    install_driver, open_url_or_path, uninstall_driver, HighResTimerGuard, SingleInstanceLock,
};
use clap::Parser;
use std::fs::OpenOptions;
use std::sync::Arc;
use tracing::{error, info};

#[derive(Parser, Debug)]
#[command(name = "PhoneCam", version, about = "Native Rust iPhone & Android Webcam for Windows")]
struct Cli {
    #[arg(long, default_value_t = 8080)]
    http_port: u16,
    #[arg(long, default_value_t = 8443)]
    https_port: u16,
    #[arg(long)]
    no_tray: bool,
    #[arg(long)]
    no_browser: bool,
    #[arg(long)]
    no_vcam: bool,
    #[arg(long)]
    install_driver: bool,
    #[arg(long)]
    uninstall_driver: bool,
    #[arg(long)]
    debug: bool,
}

fn init_logging(data_dir: &std::path::Path, debug: bool, console_mode: bool) {
    let filter = if debug {
        "PhoneCam=debug,phonecam=debug,webrtc=info"
    } else {
        "PhoneCam=info,phonecam=info,webrtc=warn"
    };

    if console_mode {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(false)
            .try_init();
        return;
    }

    let log_path = data_dir.join("phonecam.log");
    // Truncate if > 2 MB
    if let Ok(meta) = std::fs::metadata(&log_path) {
        if meta.len() > 2 * 1024 * 1024 {
            let _ = std::fs::remove_file(&log_path);
        }
    }
    if let Ok(file) = OpenOptions::new().create(true).append(true).open(&log_path) {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_target(false)
            .with_writer(std::sync::Mutex::new(file))
            .try_init();
    }
}

fn main() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let cli = Cli::parse();
    let data_dir = get_data_dir();
    init_logging(&data_dir, cli.debug, cli.no_tray);

    if cli.install_driver {
        std::process::exit(install_driver("PhoneCam", cli.https_port));
    }
    if cli.uninstall_driver {
        std::process::exit(uninstall_driver());
    }

    let _single_lock = if cli.http_port == 8080 {
        match SingleInstanceLock::try_acquire() {
            Some(lock) => Some(lock),
            None => {
                info!("PhoneCam is already running — opening dashboard.");
                if !cli.no_browser {
                    open_url_or_path(&format!("http://127.0.0.1:{}", cli.http_port));
                }
                return;
            }
        }
    } else {
        None
    };

    let _timer_guard = HighResTimerGuard::new();

    let state = Arc::new(AppState::new(
        data_dir.join("config.json"),
        cli.http_port,
        cli.https_port,
    ));
    let vcam = Arc::new(VirtualCameraWorker::new(state.clone(), !cli.no_vcam));
    vcam.start();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let (server_ctx, shutdown_tx) = match rt.block_on(start_servers(
        data_dir.clone(),
        state.clone(),
        vcam.clone(),
        cli.http_port,
        cli.https_port,
    )) {
        Ok(res) => res,
        Err(e) => {
            error!("Failed to start PhoneCam servers: {e}");
            vcam.stop();
            std::process::exit(1);
        }
    };

    let dash_url = format!("http://127.0.0.1:{}", cli.http_port);
    info!("==================================================");
    info!("PhoneCam (Rust v{}) запущен!", env!("CARGO_PKG_VERSION"));
    info!("Панель ПК : {dash_url}");
    info!("Телефон   : {}", state.phone_url());
    info!("==================================================");

    if cli.no_tray {
        if !cli.no_browser {
            open_url_or_path(&dash_url);
        }
        rt.block_on(async {
            let _ = tokio::signal::ctrl_c().await;
        });
    } else {
        tray::run_tray_loop(
            state.clone(),
            vcam.clone(),
            dash_url,
            cli.https_port,
            !cli.no_browser,
        );
    }

    let _ = shutdown_tx.send(true);
    rt.block_on(server_ctx.shutdown());
    vcam.stop();
}
