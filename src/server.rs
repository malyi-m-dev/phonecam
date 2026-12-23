//! Async HTTP (PC Dashboard + Android USB) & HTTPS (LAN Phone PWA + WebRTC + WebCodecs H.264) server.

use crate::adb::{list_adb_devices, setup_android_usb};
use crate::certs::ensure_tls_config;
use crate::h264::{MfH264Decoder, Nv12Frame};
use crate::network::discover_lan_interfaces;
use crate::paths::{DASHBOARD_HTML, PHONE_HTML};
use crate::processing::process_nv12_to_rgba_bottom_up;
use crate::rtp_h264::RtpH264Assembler;
use crate::state::AppState;
use crate::vcam::VirtualCameraWorker;
use crate::winutil::{install_driver, uninstall_driver};

use anyhow::Result;
use axum::body::Body;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
use image::codecs::png::PngEncoder;
use image::{ColorType, ImageEncoder, Luma};
use qrcode::QrCode;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Cursor;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Mutex};
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt;
use tracing::{debug, error, info};

use webrtc::api::media_engine::MediaEngine;
use webrtc::api::APIBuilder;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::data_channel::RTCDataChannel;
use webrtc::interceptor::nack::generator::Generator as NackGenerator;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use webrtc::rtcp::payload_feedbacks::receiver_estimated_maximum_bitrate::ReceiverEstimatedMaximumBitrate;
use webrtc::rtcp::receiver_report::ReceiverReport;
use webrtc::rtcp::reception_report::ReceptionReport;
use webrtc::rtp_transceiver::rtp_codec::{RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType};
use webrtc::rtp_transceiver::RTCPFeedback;

/// RFC 3550 non-zero local SSRC ("PCAM") used for outgoing RTCP ReceiverReport, REMB, and PLI packets.
const LOCAL_RTCP_SSRC: u32 = 0x5043_414D;

struct LatestNv12 {
    frame: Option<(u64, Nv12Frame)>,
    stop: bool,
}

enum DecodeMsg {
    Packet { session_id: u64, data: Vec<u8> },
    Reset,
    Stop,
}

struct ActiveSession {
    id: u64,
    pc: Option<Arc<RTCPeerConnection>>,
    cmd_tx: Option<mpsc::UnboundedSender<String>>,
}

#[derive(Clone)]
pub struct ServerCtx {
    pub state: Arc<AppState>,
    pub vcam: Arc<VirtualCameraWorker>,
    pub ca_cert_path: PathBuf,
    pub http_port: u16,
    pub https_port: u16,
    pub shutting_down: Arc<AtomicBool>,
    decode_tx: std::sync::mpsc::SyncSender<DecodeMsg>,
    decoder_error_flag: Arc<AtomicBool>,
    active_session: Arc<Mutex<ActiveSession>>,
    next_session_id: Arc<AtomicU64>,
}

impl ServerCtx {
    fn start_decoder_thread(
        state: Arc<AppState>,
        vcam: Arc<VirtualCameraWorker>,
        active_id: Arc<AtomicU64>,
        decoder_error_flag: Arc<AtomicBool>,
    ) -> std::sync::mpsc::SyncSender<DecodeMsg> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<DecodeMsg>(64);

        // Decouple H.264 decoding from NV12->RGBA conversion!
        // Dropping an older *decoded* NV12 frame never corrupts H.264 P-frames and prevents any queue lag at 60fps.
        let latest_nv12 = Arc::new((
            std::sync::Mutex::new(LatestNv12 {
                frame: None,
                stop: false,
            }),
            Condvar::new(),
        ));

        let proc_slot = latest_nv12.clone();
        let proc_state = state.clone();
        let proc_vcam = vcam.clone();
        let proc_active_id = active_id.clone();
        std::thread::Builder::new()
            .name("frame-processor".into())
            .spawn(move || {
                loop {
                    let item = {
                        let (lock, cv) = &*proc_slot;
                        let mut g = lock.lock().unwrap();
                        while g.frame.is_none() && !g.stop {
                            g = cv.wait(g).unwrap();
                        }
                        if g.stop {
                            break;
                        }
                        g.frame.take()
                    };

                    if let Some((session_id, nv12)) = item {
                        if session_id != proc_active_id.load(Ordering::Relaxed) {
                            continue;
                        }
                        let eff = proc_state.get_effective_settings();
                        let mut buf =
                            proc_vcam.acquire_buffer((eff.out_width * eff.out_height * 4) as usize);
                        process_nv12_to_rgba_bottom_up(&nv12, &eff, &mut buf);
                        proc_vcam.submit_frame(eff.out_width, eff.out_height, buf);
                    }
                }
            })
            .expect("spawn frame-processor");

        std::thread::Builder::new()
            .name("h264-decoder".into())
            .spawn(move || {
                let mut decoder: Option<MfH264Decoder> = match MfH264Decoder::new() {
                    Ok(d) => Some(d),
                    Err(e) => {
                        error!("Failed to create Media Foundation H.264 decoder: {e}");
                        None
                    }
                };
                let mut fps_count = 0u32;
                let mut fps_win = Instant::now();
                let mut current_fps = 0.0f32;

                while let Ok(msg) = rx.recv() {
                    match msg {
                        DecodeMsg::Stop => {
                            let (lock, cv) = &*latest_nv12;
                            let mut g = lock.lock().unwrap();
                            g.stop = true;
                            g.frame = None;
                            cv.notify_one();
                            break;
                        }
                        DecodeMsg::Reset => {
                            if let Some(ref mut d) = decoder {
                                d.flush();
                            }
                            {
                                let (lock, _) = &*latest_nv12;
                                lock.lock().unwrap().frame = None;
                            }
                            decoder_error_flag.store(false, Ordering::Relaxed);
                            fps_count = 0;
                            fps_win = Instant::now();
                        }
                        DecodeMsg::Packet { session_id, data } => {
                            if session_id != active_id.load(Ordering::Relaxed) {
                                continue;
                            }
                            if decoder.is_none() {
                                decoder = MfH264Decoder::new().ok();
                            }
                            let Some(ref mut dec) = decoder else {
                                continue;
                            };

                            match dec.decode(&data) {
                                Ok(mut frames) => {
                                    let count = frames.len() as u32;
                                    if let Some(last_frame) = frames.pop() {
                                        fps_count += count;
                                        let dt = fps_win.elapsed().as_secs_f32();
                                        if dt >= 1.0 {
                                            current_fps = fps_count as f32 / dt;
                                            fps_count = 0;
                                            fps_win = Instant::now();
                                        }
                                        state.record_incoming_frame(
                                            last_frame.width,
                                            last_frame.height,
                                            current_fps,
                                        );

                                        // Hand off newest NV12 frame non-blockingly to frame-processor
                                        let (lock, cv) = &*latest_nv12;
                                        let mut g = lock.lock().unwrap();
                                        g.frame = Some((session_id, last_frame));
                                        cv.notify_one();
                                    }
                                }
                                Err(e) => {
                                    debug!("H264 decode error (requesting PLI): {e}");
                                    dec.flush();
                                    decoder_error_flag.store(true, Ordering::Relaxed);
                                }
                            }
                        }
                    }
                }
            })
            .expect("spawn h264-decoder");

        tx
    }

    async fn begin_session(
        &self,
        pc: Option<Arc<RTCPeerConnection>>,
        cmd_tx: Option<mpsc::UnboundedSender<String>>,
    ) -> u64 {
        let (new_id, old_pc) = {
            let mut g = self.active_session.lock().await;
            let old_pc = g.pc.take();
            let new_id = self.next_session_id.fetch_add(1, Ordering::SeqCst) + 1;
            g.id = new_id;
            g.pc = pc;
            g.cmd_tx = cmd_tx;
            (new_id, old_pc)
        }; // Release lock BEFORE closing old_pc so on_peer_connection_state_change cannot deadlock!

        if let Some(old_pc) = old_pc {
            tokio::spawn(async move {
                let _ = old_pc.close().await;
            });
        }

        // Clear stale telemetry (camera list, auto_rotation, codec) from previous phone
        self.state.set_phone_connected(false, "", "");
        self.vcam.clear_live_frame();
        let _ = self.decode_tx.try_send(DecodeMsg::Reset);
        new_id
    }

    async fn end_session_if_current(&self, session_id: u64) {
        let old_pc = {
            let mut g = self.active_session.lock().await;
            if g.id != session_id {
                return;
            }
            g.cmd_tx = None;
            g.pc.take()
        };
        if let Some(old_pc) = old_pc {
            tokio::spawn(async move {
                let _ = old_pc.close().await;
            });
        }
        self.state.set_phone_connected(false, "", "");
        self.vcam.clear_live_frame();
    }

    pub async fn force_disconnect(&self) {
        let old_pc = {
            let mut g = self.active_session.lock().await;
            self.next_session_id.fetch_add(1, Ordering::SeqCst);
            g.cmd_tx = None;
            g.pc.take()
        };
        if let Some(old_pc) = old_pc {
            tokio::spawn(async move {
                let _ = old_pc.close().await;
            });
        }
        let _ = self.decode_tx.try_send(DecodeMsg::Reset);
        self.state.set_phone_connected(false, "", "");
        self.vcam.clear_live_frame();
    }

    pub async fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.vcam.wake_preview_watchers();
        let old_pc = {
            let mut g = self.active_session.lock().await;
            g.cmd_tx = None;
            g.pc.take()
        };
        if let Some(pc) = old_pc {
            let _ = pc.close().await;
        }
        let _ = self.decode_tx.try_send(DecodeMsg::Stop);
    }
}

pub async fn start_servers(
    data_dir: PathBuf,
    state: Arc<AppState>,
    vcam: Arc<VirtualCameraWorker>,
    http_port: u16,
    https_port: u16,
) -> Result<(ServerCtx, tokio::sync::watch::Sender<bool>)> {
    let ifaces = discover_lan_interfaces();
    let ips: Vec<String> = ifaces.iter().map(|i| i.ip.clone()).collect();
    state.set_interfaces(ifaces);

    let (tls_config, ca_cert_path) = ensure_tls_config(&data_dir.join("certs"), &ips)?;
    let next_session_id = Arc::new(AtomicU64::new(0));
    let decoder_error_flag = Arc::new(AtomicBool::new(false));
    let decode_tx = ServerCtx::start_decoder_thread(
        state.clone(),
        vcam.clone(),
        next_session_id.clone(),
        decoder_error_flag.clone(),
    );

    let ctx = ServerCtx {
        state: state.clone(),
        vcam: vcam.clone(),
        ca_cert_path,
        http_port,
        https_port,
        shutting_down: Arc::new(AtomicBool::new(false)),
        decode_tx,
        decoder_error_flag,
        active_session: Arc::new(Mutex::new(ActiveSession {
            id: 0,
            pc: None,
            cmd_tx: None,
        })),
        next_session_id,
    };

    // 1. Local HTTP router (PC Dashboard + Android USB via adb reverse)
    let dash_router = Router::new()
        .route("/", get(handle_dashboard_html))
        .route("/cam", get(handle_phone_html))
        .route("/manifest.json", get(handle_manifest))
        .route("/ca.crt", get(handle_ca_cert))
        .route("/api/ping", get(handle_ping))
        .route("/api/offer", post(handle_webrtc_offer))
        .route("/api/disconnect", post(handle_phone_disconnect))
        .route("/ws/h264", get(handle_ws_h264))
        .route("/api/status", get(handle_status))
        .route("/api/settings", post(handle_update_settings))
        .route("/api/settings/reset", post(handle_reset_settings))
        .route("/api/phone/command", post(handle_phone_command))
        .route("/api/phone/disconnect", post(handle_phone_disconnect))
        .route("/api/vcam/reconnect", post(handle_vcam_reconnect))
        .route("/api/driver/install", post(handle_driver_install))
        .route("/api/driver/uninstall", post(handle_driver_uninstall))
        .route("/api/adb/devices", get(handle_adb_devices))
        .route("/api/adb/connect", post(handle_adb_connect))
        .route("/api/qr.png", get(handle_qr_png))
        .route("/preview.mjpg", get(handle_preview_mjpg))
        .with_state(ctx.clone());

    // 2. LAN HTTPS router (Phone PWA + WebRTC + WebCodecs)
    let phone_router = Router::new()
        .route("/", get(|| async { Redirect::temporary("/cam") }))
        .route("/cam", get(handle_phone_html))
        .route("/manifest.json", get(handle_manifest))
        .route("/ca.crt", get(handle_ca_cert))
        .route("/api/ping", get(handle_ping))
        .route("/api/offer", post(handle_webrtc_offer))
        .route("/api/disconnect", post(handle_phone_disconnect))
        .route("/ws/h264", get(handle_ws_h264))
        .with_state(ctx.clone());

    let http_addr = SocketAddr::from(([127, 0, 0, 1], http_port));
    let https_addr = SocketAddr::from(([0, 0, 0, 0], https_port));

    let http_listener = TcpListener::bind(http_addr).await?;
    let https_listener = TcpListener::bind(https_addr).await?;
    let tls_acceptor = TlsAcceptor::from(tls_config);

    let (shutdown_tx, mut shutdown_rx1) = tokio::sync::watch::channel(false);
    let mut shutdown_rx2 = shutdown_tx.subscribe();
    let mut shutdown_rx3 = shutdown_tx.subscribe();

    // Watchdog: auto-clean stale sessions when a phone tab is closed without sending WebRTC BYE
    let watchdog_ctx = ctx.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        loop {
            tokio::select! {
                _ = shutdown_rx3.changed() => break,
                _ = tick.tick() => {
                    if watchdog_ctx.state.is_stream_stale(Duration::from_secs(5)) {
                        info!("No frames received for >5s — closing stale phone session.");
                        watchdog_ctx.force_disconnect().await;
                    }
                }
            }
        }
    });

    // Serve HTTP
    tokio::spawn(async move {
        let _ = axum::serve(http_listener, dash_router)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx1.changed().await;
            })
            .await;
    });

    // Serve HTTPS via tokio-rustls + hyper http1 (supports WebSocket upgrades natively!)
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx2.changed() => break,
                res = https_listener.accept() => {
                    let Ok((stream, _peer)) = res else { continue };
                    let acceptor = tls_acceptor.clone();
                    let app = phone_router.clone();
                    tokio::spawn(async move {
                        let Ok(tls_stream) = acceptor.accept(stream).await else { return };
                        let io = TokioIo::new(tls_stream);
                        let svc = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                            let app = app.clone();
                            async move {
                                let req = req.map(Body::new);
                                app.oneshot(req).await
                            }
                        });
                        let _ = http1::Builder::new()
                            .serve_connection(io, svc)
                            .with_upgrades()
                            .await;
                    });
                }
            }
        }
    });

    info!("Dashboard ready: http://127.0.0.1:{http_port}");
    info!("Phone PWA ready: {}", state.phone_url());

    Ok((ctx, shutdown_tx))
}

// ---------- Static & Utility Handlers ----------

async fn handle_dashboard_html() -> Html<&'static str> {
    Html(DASHBOARD_HTML)
}

async fn handle_phone_html() -> Html<&'static str> {
    Html(PHONE_HTML)
}

async fn handle_manifest() -> Json<Value> {
    Json(json!({
        "name": "PhoneCam",
        "short_name": "PhoneCam",
        "start_url": "/cam",
        "display": "standalone",
        "background_color": "#090d14",
        "theme_color": "#090d14",
    }))
}

async fn handle_ca_cert(State(ctx): State<ServerCtx>) -> Response {
    match std::fs::read(&ctx.ca_cert_path) {
        Ok(bytes) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/x-x509-ca-cert")
            .header(
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"PhoneCam-CA.crt\"",
            )
            .body(Body::from(bytes))
            .unwrap(),
        Err(_) => (StatusCode::NOT_FOUND, "CA cert not found").into_response(),
    }
}

async fn handle_ping() -> Json<Value> {
    Json(json!({ "ok": true }))
}

async fn handle_status(State(ctx): State<ServerCtx>) -> Json<Value> {
    Json(ctx.state.to_status_json())
}

async fn handle_update_settings(
    State(ctx): State<ServerCtx>,
    Json(patch): Json<Value>,
) -> Json<Value> {
    let (_, fmt_changed) = ctx.state.update_settings(&patch);
    if fmt_changed {
        ctx.vcam.request_reopen();
    }
    Json(ctx.state.to_status_json())
}

async fn handle_reset_settings(State(ctx): State<ServerCtx>) -> Json<Value> {
    ctx.state.reset_adjustments();
    Json(ctx.state.to_status_json())
}

async fn handle_phone_command(
    State(ctx): State<ServerCtx>,
    Json(cmd): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let msg = json!({ "type": "command", "payload": cmd }).to_string();
    let g = ctx.active_session.lock().await;
    if let Some(ref tx) = g.cmd_tx {
        if tx.send(msg).is_ok() {
            return (StatusCode::OK, Json(json!({ "ok": true })));
        }
    }
    (
        StatusCode::CONFLICT,
        Json(json!({ "ok": false, "error": "Телефон не подключён" })),
    )
}

async fn handle_phone_disconnect(State(ctx): State<ServerCtx>) -> Json<Value> {
    info!("Phone disconnect requested.");
    ctx.force_disconnect().await;
    Json(ctx.state.to_status_json())
}

async fn handle_vcam_reconnect(State(ctx): State<ServerCtx>) -> Json<Value> {
    ctx.vcam.request_reopen();
    tokio::time::sleep(Duration::from_millis(350)).await;
    Json(ctx.state.to_status_json())
}

async fn handle_driver_install(State(ctx): State<ServerCtx>) -> Json<Value> {
    let https_port = ctx.https_port;
    let code = tokio::task::spawn_blocking(move || install_driver("PhoneCam", https_port))
        .await
        .unwrap_or(1);
    if code == 0 {
        ctx.vcam.request_reopen();
        tokio::time::sleep(Duration::from_millis(450)).await;
    }
    Json(json!({
        "ok": code == 0,
        "exit_code": code,
        "status": ctx.state.to_status_json(),
    }))
}

async fn handle_driver_uninstall(State(ctx): State<ServerCtx>) -> Json<Value> {
    let code = tokio::task::spawn_blocking(uninstall_driver)
        .await
        .unwrap_or(1);
    ctx.vcam.request_reopen();
    tokio::time::sleep(Duration::from_millis(350)).await;
    Json(json!({
        "ok": code == 0,
        "exit_code": code,
        "status": ctx.state.to_status_json(),
    }))
}

async fn handle_adb_devices() -> Json<Value> {
    let (avail, devices) = tokio::task::spawn_blocking(list_adb_devices)
        .await
        .unwrap_or((false, Vec::new()));
    Json(json!({ "adb_available": avail, "devices": devices }))
}

async fn handle_adb_connect(
    State(ctx): State<ServerCtx>,
    body: Option<Json<Value>>,
) -> (StatusCode, Json<Value>) {
    let serial = body
        .and_then(|Json(v)| v.get("serial").and_then(|s| s.as_str()).map(String::from));
    let http_port = ctx.http_port;
    let https_port = ctx.https_port;
    let res = tokio::task::spawn_blocking(move || {
        setup_android_usb(http_port, https_port, serial.as_deref())
    })
    .await
    .unwrap_or_else(|_| json!({ "ok": false, "error": "ADB worker error" }));

    let status = if res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    (status, Json(res))
}

async fn handle_qr_png(
    State(ctx): State<ServerCtx>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let url = q
        .get("url")
        .cloned()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ctx.state.phone_url());
    if url.is_empty() {
        return (StatusCode::BAD_REQUEST, "No URL").into_response();
    }

    let Ok(code) = QrCode::new(url.as_bytes()) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "QR error").into_response();
    };
    let img = code
        .render::<Luma<u8>>()
        .quiet_zone(true)
        .module_dimensions(8, 8)
        .dark_color(Luma([15u8]))
        .light_color(Luma([255u8]))
        .build();

    let mut png = Vec::new();
    let enc = PngEncoder::new(Cursor::new(&mut png));
    if enc
        .write_image(img.as_raw(), img.width(), img.height(), ColorType::L8.into())
        .is_err()
    {
        return (StatusCode::INTERNAL_SERVER_ERROR, "PNG error").into_response();
    }

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "image/png")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(png))
        .unwrap()
}

async fn handle_preview_mjpg(State(ctx): State<ServerCtx>) -> Response {
    ctx.vcam.register_preview_watcher();

    let stream = async_stream_preview(ctx.clone());
    Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("multipart/x-mixed-replace; boundary=frame"),
        )
        .header(header::CACHE_CONTROL, "no-store, no-cache, must-revalidate")
        .body(Body::from_stream(stream))
        .unwrap()
}

fn async_stream_preview(
    ctx: ServerCtx,
) -> impl futures_util::Stream<Item = std::result::Result<Bytes, std::io::Error>> {
    struct PreviewGuard(Arc<VirtualCameraWorker>);
    impl Drop for PreviewGuard {
        fn drop(&mut self) {
            self.0.unregister_preview_watcher();
        }
    }

    let (tx, rx) = mpsc::channel::<std::result::Result<Bytes, std::io::Error>>(2);
    let guard = PreviewGuard(ctx.vcam.clone());

    tokio::spawn(async move {
        let _guard = guard;
        let mut seq = u64::MAX;
        while !ctx.shutting_down.load(Ordering::Relaxed) {
            let vcam = ctx.vcam.clone();
            let res = tokio::task::spawn_blocking(move || {
                vcam.wait_next_preview_jpeg(seq, Duration::from_millis(500))
            })
            .await;

            let Ok((maybe_jpg, next_seq)) = res else { break };
            seq = next_seq;
            if ctx.shutting_down.load(Ordering::Relaxed) {
                break;
            }
            let Some(jpg) = maybe_jpg else { continue };
            let mut chunk = Vec::with_capacity(jpg.len() + 96);
            chunk.extend_from_slice(
                format!(
                    "--frame\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
                    jpg.len()
                )
                .as_bytes(),
            );
            chunk.extend_from_slice(&jpg);
            chunk.extend_from_slice(b"\r\n");

            if tx.send(Ok(Bytes::from(chunk))).await.is_err() {
                break;
            }
        }
    });

    futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    })
}

// ---------- Ultra-Low-Latency WebCodecs H.264 over WebSocket ----------

async fn handle_ws_h264(
    ws: WebSocketUpgrade,
    State(ctx): State<ServerCtx>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let is_usb = q.get("usb").map(|v| v == "1").unwrap_or(false);
    let device = q
        .get("device")
        .cloned()
        .unwrap_or_else(|| "Phone".to_string());
    ws.max_message_size(8 * 1024 * 1024)
        .on_upgrade(move |socket| run_ws_h264(socket, ctx, is_usb, device))
}

async fn run_ws_h264(socket: WebSocket, ctx: ServerCtx, is_usb: bool, device_name: String) {
    let transport = if is_usb {
        "webcodecs-usb"
    } else {
        "webcodecs-wifi"
    };
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<String>();

    let session_id = ctx.begin_session(None, Some(cmd_tx)).await;
    ctx.state.set_phone_connected(true, &device_name, transport);
    ctx.state.update_phone_telemetry(&json!({
        "codec": "H.264 WebCodecs",
        "transport": transport,
    }));
    info!("WebCodecs H.264 stream opened ({transport}, device={device_name})");

    // Forward remote commands PC -> Phone
    let writer_task = tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            if ws_tx.send(WsMessage::Text(cmd.into())).await.is_err() {
                break;
            }
        }
    });

    let mut rx_bytes_win = 0u64;
    let mut rx_win_start = Instant::now();

    while let Some(Ok(msg)) = ws_rx.next().await {
        if ctx.shutting_down.load(Ordering::Relaxed)
            || ctx.next_session_id.load(Ordering::Relaxed) != session_id
        {
            break;
        }
        match msg {
            WsMessage::Binary(bin) => {
                if !bin.is_empty() {
                    rx_bytes_win += bin.len() as u64;
                    let dt = rx_win_start.elapsed().as_secs_f32();
                    if dt >= 1.0 {
                        ctx.state
                            .set_rx_mbps((rx_bytes_win as f32 * 8.0) / dt / 1_000_000.0);
                        rx_bytes_win = 0;
                        rx_win_start = Instant::now();
                    }
                    let _ = ctx.decode_tx.try_send(DecodeMsg::Packet {
                        session_id,
                        data: bin.to_vec(),
                    });
                }
            }
            WsMessage::Text(txt) => {
                if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                    if val.get("type").and_then(|v| v.as_str()) == Some("telemetry") {
                        if let Some(payload) = val.get("payload") {
                            ctx.state.update_phone_telemetry(payload);
                        }
                    }
                }
            }
            WsMessage::Close(_) => break,
            _ => {}
        }
    }

    writer_task.abort();
    info!("WebCodecs H.264 stream closed ({transport})");
    ctx.end_session_if_current(session_id).await;
}

// ---------- Native Rust WebRTC (H.264 Constrained High / High / Main / Baseline L5.1 + 25Mbps REMB) ----------

#[derive(Deserialize)]
struct OfferRequest {
    sdp: String,
    #[serde(rename = "type")]
    sdp_type: String,
    #[serde(default)]
    device_name: String,
}

fn tune_sdp_bitrate(sdp: &str, max_kbps: u32) -> String {
    let mut out = Vec::new();
    let mut in_video = false;
    let mut added_b = false;

    for raw_line in sdp.lines() {
        let mut line = raw_line.to_string();
        if line.starts_with("m=video") {
            in_video = true;
            added_b = false;
            out.push(line);
            continue;
        }
        if line.starts_with("m=") && !line.starts_with("m=video") {
            in_video = false;
        }
        if in_video && line.starts_with("c=") {
            out.push(line);
            if !added_b {
                out.push(format!("b=AS:{max_kbps}"));
                out.push(format!("b=TIAS:{}", max_kbps * 1000));
                added_b = true;
            }
            continue;
        }
        if in_video && (line.starts_with("b=AS:") || line.starts_with("b=TIAS:")) {
            continue;
        }
        // Strip transport-cc / TWCC so Safari/Chrome honor our steady 25 Mbps REMB on LAN
        if in_video && (line.contains("transport-cc") || line.contains("transport-wide-cc")) {
            continue;
        }
        if in_video
            && line.starts_with("a=fmtp:")
            && !line.contains("x-google-start-bitrate")
            && !line.contains("apt=")
        {
            line.push_str(&format!(
                ";x-google-min-bitrate=4000;x-google-start-bitrate=12000;x-google-max-bitrate={max_kbps}"
            ));
        }
        out.push(line);
    }
    out.join("\r\n") + "\r\n"
}

fn build_webrtc_api() -> Result<webrtc::api::API> {
    let mut m = MediaEngine::default();
    let fb = vec![
        RTCPFeedback {
            typ: "goog-remb".to_string(),
            parameter: String::new(),
        },
        RTCPFeedback {
            typ: "ccm".to_string(),
            parameter: "fir".to_string(),
        },
        RTCPFeedback {
            typ: "nack".to_string(),
            parameter: String::new(),
        },
        RTCPFeedback {
            typ: "nack".to_string(),
            parameter: "pli".to_string(),
        },
    ];

    // Register H.264 High / Constrained High / Main / Constrained Baseline / Baseline at Level 5.1 (4K60!)
    let profiles = [
        (102, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640c33"),
        (104, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640033"),
        (106, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=4d0033"),
        (108, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e033"),
        (110, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=420033"),
    ];
    for (pt, fmtp) in profiles {
        m.register_codec(
            RTCRtpCodecParameters {
                capability: RTCRtpCodecCapability {
                    mime_type: "video/H264".to_string(),
                    clock_rate: 90000,
                    channels: 0,
                    sdp_fmtp_line: fmtp.to_string(),
                    rtcp_feedback: fb.clone(),
                },
                payload_type: pt,
                ..Default::default()
            },
            RTPCodecType::Video,
        )?;
    }

    // Intentionally do NOT call register_default_interceptors():
    // 1. Disabling TWCC (transport-cc) ensures Safari/Chrome honor our steady 25 Mbps REMB instead of
    //    delay-gradient GCC collapsing bitrate on Wi-Fi jitter spikes.
    // 2. Avoiding webrtc-rs's default ReceiverReport avoids its % 128 bitmap bug that reports 8-10x fake loss
    //    at high LAN bitrates; we emit clean RFC 3550 compound [ReceiverReport + REMB] packets ourselves.
    // 3. Fast 15ms NACK generator recovers dropped Wi-Fi UDP packets well inside our 65ms reorder window.
    let mut registry = Registry::new();
    let nack_gen = NackGenerator::builder()
        .with_interval(Duration::from_millis(15))
        .with_skip_last_n(1);
    registry.add(Box::new(nack_gen));

    Ok(APIBuilder::new()
        .with_media_engine(m)
        .with_interceptor_registry(registry)
        .build())
}

async fn handle_webrtc_offer(
    State(ctx): State<ServerCtx>,
    Json(req): Json<OfferRequest>,
) -> Response {
    match handle_webrtc_offer_inner(ctx, req).await {
        Ok(ans) => Json(ans).into_response(),
        Err(e) => {
            error!("WebRTC offer error: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response()
        }
    }
}

async fn handle_webrtc_offer_inner(ctx: ServerCtx, req: OfferRequest) -> Result<Value> {
    let api = build_webrtc_api()?;
    let pc = Arc::new(
        api.new_peer_connection(RTCConfiguration {
            ice_servers: vec![],
            ..Default::default()
        })
        .await?,
    );

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<String>();
    let cmd_rx = Arc::new(Mutex::new(Some(cmd_rx)));
    let session_id = ctx.begin_session(Some(pc.clone()), Some(cmd_tx)).await;
    let device_name: String = req.device_name.chars().take(80).collect();

    // Connection state lifecycle
    {
        let ctx = ctx.clone();
        let dev = device_name.clone();
        pc.on_peer_connection_state_change(Box::new(move |st: RTCPeerConnectionState| {
            let ctx = ctx.clone();
            let dev = dev.clone();
            Box::pin(async move {
                info!("WebRTC state: {st}");
                match st {
                    RTCPeerConnectionState::Connected => {
                        ctx.state.set_phone_connected(true, &dev, "webrtc");
                    }
                    RTCPeerConnectionState::Disconnected => {
                        let ctx_d = ctx.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_secs(3)).await;
                            if ctx_d.state.is_stream_stale(Duration::from_secs(3)) {
                                ctx_d.end_session_if_current(session_id).await;
                            }
                        });
                    }
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                        ctx.end_session_if_current(session_id).await;
                    }
                    _ => {}
                }
            })
        }));
    }

    // DataChannel for telemetry & PC -> Phone remote commands
    {
        let ctx = ctx.clone();
        let cmd_rx = cmd_rx.clone();
        pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
            let ctx = ctx.clone();
            let cmd_rx = cmd_rx.clone();
            Box::pin(async move {
                info!("DataChannel opened: {}", dc.label());
                let dc_send = dc.clone();
                dc.on_open(Box::new(move || {
                    let dc_send = dc_send.clone();
                    let cmd_rx = cmd_rx.clone();
                    Box::pin(async move {
                        if let Some(mut rx) = cmd_rx.lock().await.take() {
                            tokio::spawn(async move {
                                while let Some(msg) = rx.recv().await {
                                    if dc_send.send_text(msg).await.is_err() {
                                        break;
                                    }
                                }
                            });
                        }
                    })
                }));

                let ctx_msg = ctx.clone();
                dc.on_message(Box::new(move |msg: DataChannelMessage| {
                    let ctx_msg = ctx_msg.clone();
                    Box::pin(async move {
                        if msg.is_string {
                            if let Ok(txt) = std::str::from_utf8(&msg.data) {
                                if let Ok(val) = serde_json::from_str::<Value>(txt) {
                                    if val.get("type").and_then(|v| v.as_str()) == Some("telemetry") {
                                        if let Some(payload) = val.get("payload") {
                                            ctx_msg.state.update_phone_telemetry(payload);
                                        }
                                    }
                                }
                            }
                        }
                    })
                }));
            })
        }));
    }

    // Incoming H.264 RTP video track -> Annex-B depacketizer -> Media Foundation H.264 MFT!
    {
        let ctx = ctx.clone();
        let pc_weak = Arc::downgrade(&pc);
        let dev = device_name.clone();
        pc.on_track(Box::new(move |track, _, _| {
            let ctx = ctx.clone();
            let pc_weak = pc_weak.clone();
            let dev = dev.clone();
            Box::pin(async move {
                if track.kind() != RTPCodecType::Video {
                    return;
                }
                let ssrc = track.ssrc();
                let codec = track.codec();
                info!(
                    "Incoming WebRTC track: {} ({})",
                    codec.capability.mime_type, codec.capability.sdp_fmtp_line
                );
                if let Some(idx) = codec.capability.sdp_fmtp_line.find("profile-level-id=") {
                    let prof = &codec.capability.sdp_fmtp_line[idx + 17..];
                    let tag: String = prof.chars().take(6).collect::<String>().to_uppercase();
                    ctx.state.update_phone_telemetry(&json!({ "codec": tag }));
                }
                ctx.state.set_phone_connected(true, &dev, "webrtc");

                let highest_ext_seq = Arc::new(AtomicU32::new(0));

                // Periodic RFC 3550 compound [ReceiverReport(loss=0) + 25 Mbps REMB] + initial PLI
                let remb_task = tokio::spawn({
                    let pc_weak = pc_weak.clone();
                    let next_id = ctx.next_session_id.clone();
                    let highest_ext_seq = highest_ext_seq.clone();
                    async move {
                        if let Some(pc_ref) = pc_weak.upgrade() {
                            let _ = pc_ref
                                .write_rtcp(&[
                                    Box::new(ReceiverReport {
                                        ssrc: LOCAL_RTCP_SSRC,
                                        ..Default::default()
                                    }),
                                    Box::new(PictureLossIndication {
                                        sender_ssrc: LOCAL_RTCP_SSRC,
                                        media_ssrc: ssrc,
                                    }),
                                ])
                                .await;
                        }
                        let mut tick = tokio::time::interval(Duration::from_millis(500));
                        loop {
                            tick.tick().await;
                            if next_id.load(Ordering::Relaxed) != session_id {
                                break;
                            }
                            let Some(pc_ref) = pc_weak.upgrade() else { break };
                            let seq = highest_ext_seq.load(Ordering::Relaxed);
                            let rr = ReceiverReport {
                                ssrc: LOCAL_RTCP_SSRC,
                                reports: vec![ReceptionReport {
                                    ssrc,
                                    fraction_lost: 0,
                                    total_lost: 0,
                                    last_sequence_number: seq,
                                    jitter: 0,
                                    last_sender_report: 0,
                                    delay: 0,
                                }],
                                ..Default::default()
                            };
                            let remb = ReceiverEstimatedMaximumBitrate {
                                sender_ssrc: LOCAL_RTCP_SSRC,
                                bitrate: 25_000_000.0,
                                ssrcs: vec![ssrc],
                            };
                            let _ = pc_ref.write_rtcp(&[Box::new(rr), Box::new(remb)]).await;
                        }
                    }
                });

                let mut assembler = RtpH264Assembler::new();
                let mut rx_bytes_win = 0u64;
                let mut rx_win_start = Instant::now();

                while let Ok((rtp_pkt, _)) = track.read_rtp().await {
                    if ctx.next_session_id.load(Ordering::Relaxed) != session_id
                        || ctx.shutting_down.load(Ordering::Relaxed)
                    {
                        break;
                    }

                    rx_bytes_win += rtp_pkt.payload.len() as u64;
                    let dt = rx_win_start.elapsed().as_secs_f32();
                    if dt >= 1.0 {
                        ctx.state
                            .set_rx_mbps((rx_bytes_win as f32 * 8.0) / dt / 1_000_000.0);
                        rx_bytes_win = 0;
                        rx_win_start = Instant::now();
                    }

                    // If Media Foundation reported a decode error, recover cleanly on next IDR
                    if ctx.decoder_error_flag.swap(false, Ordering::Relaxed) {
                        assembler.mark_corrupted();
                    }

                    let res = assembler.push(rtp_pkt);
                    highest_ext_seq.store(assembler.highest_ext_seq(), Ordering::Relaxed);
                    let mut need_pli = res.request_pli;

                    for data in res.frames {
                        if ctx.decode_tx.try_send(DecodeMsg::Packet { session_id, data }).is_err() {
                            // Never silently drop a P-frame and keep decoding corrupted deltas!
                            assembler.mark_corrupted();
                            need_pli = true;
                            break;
                        }
                    }

                    if need_pli {
                        if let Some(pc_ref) = pc_weak.upgrade() {
                            let cnt = ctx.state.inc_pli_count();
                            info!("Sending RTCP PLI #{cnt} (keyframe recovery) for ssrc={ssrc}");
                            let seq = highest_ext_seq.load(Ordering::Relaxed);
                            let _ = pc_ref
                                .write_rtcp(&[
                                    Box::new(ReceiverReport {
                                        ssrc: LOCAL_RTCP_SSRC,
                                        reports: vec![ReceptionReport {
                                            ssrc,
                                            fraction_lost: 0,
                                            total_lost: 0,
                                            last_sequence_number: seq,
                                            jitter: 0,
                                            last_sender_report: 0,
                                            delay: 0,
                                        }],
                                        ..Default::default()
                                    }),
                                    Box::new(PictureLossIndication {
                                        sender_ssrc: LOCAL_RTCP_SSRC,
                                        media_ssrc: ssrc,
                                    }),
                                ])
                                .await;
                        }
                    }
                }

                remb_task.abort();
                info!("WebRTC video track ended.");
                ctx.end_session_if_current(session_id).await;
            })
        }));
    }

    let offer = if req.sdp_type == "offer" {
        RTCSessionDescription::offer(req.sdp)?
    } else {
        RTCSessionDescription::answer(req.sdp)?
    };
    pc.set_remote_description(offer).await?;

    let answer = pc.create_answer(None).await?;
    let mut gather_complete = pc.gathering_complete_promise().await;
    pc.set_local_description(answer).await?;
    let _ = tokio::time::timeout(Duration::from_millis(2500), gather_complete.recv()).await;

    let local = pc
        .local_description()
        .await
        .ok_or_else(|| anyhow::anyhow!("Missing local SDP"))?;
    let tuned_sdp = tune_sdp_bitrate(&local.sdp, 25000);

    Ok(json!({
        "sdp": tuned_sdp,
        "type": "answer",
    }))
}
