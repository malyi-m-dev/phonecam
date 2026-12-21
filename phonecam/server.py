"""Async HTTP (PC Dashboard + USB Phone) + HTTPS (LAN Phone PWA + WebRTC + WebCodecs H.264) server."""

from __future__ import annotations

import asyncio
import concurrent.futures
import io
import json
import logging
import time
from pathlib import Path
from typing import Any, Optional

import av
import qrcode
from aiohttp import WSMsgType, web
from aiortc import RTCConfiguration, RTCDataChannel, RTCPeerConnection, RTCSessionDescription
from aiortc.mediastreams import MediaStreamError

from phonecam.adb_usb import list_adb_devices, setup_android_usb
from phonecam.certs import ensure_tls_context
from phonecam.network import discover_lan_interfaces
from phonecam.paths import get_static_dir
from phonecam.processing import process_av_frame_to_i420
from phonecam.state import AppState
from phonecam.vcam import VirtualCameraWorker
from phonecam.webrtc_tuning import apply_webrtc_lan_tuning, configure_h264_decoder_context
from phonecam.winutil import install_driver, uninstall_driver

logger = logging.getLogger("phonecam.server")


def _tune_sdp_bitrate(sdp: str, max_bitrate_kbps: int = 25000) -> str:
    """Hint high video bitrate in SDP so WebRTC ramps immediately to crisp 1080p/4K on LAN."""
    lines = sdp.splitlines()
    out: list[str] = []
    in_video = False
    added_b = False

    for line in lines:
        if line.startswith("m=video"):
            in_video = True
            added_b = False
            out.append(line)
            continue
        if line.startswith("m=") and not line.startswith("m=video"):
            in_video = False
        if in_video and line.startswith("c="):
            out.append(line)
            if not added_b:
                out.append(f"b=AS:{max_bitrate_kbps}")
                out.append(f"b=TIAS:{max_bitrate_kbps * 1000}")
                added_b = True
            continue
        if in_video and (line.startswith("b=AS:") or line.startswith("b=TIAS:")):
            continue
        if in_video and line.startswith("a=fmtp:"):
            if "x-google-start-bitrate" not in line and "apt=" not in line:
                line = (
                    f"{line};x-google-min-bitrate=4000;"
                    f"x-google-start-bitrate=12000;"
                    f"x-google-max-bitrate={max_bitrate_kbps}"
                )
        out.append(line)

    return "\r\n".join(out) + "\r\n"


class PhoneCamServer:
    def __init__(
        self,
        data_dir: Path,
        state: AppState,
        vcam: VirtualCameraWorker,
        http_port: int = 8080,
        https_port: int = 8443,
    ) -> None:
        self._data_dir = data_dir
        self._state = state
        self._vcam = vcam
        self._http_port = http_port
        self._https_port = https_port

        self._executor = concurrent.futures.ThreadPoolExecutor(max_workers=1, thread_name_prefix="frame-proc")
        self._pc: Optional[RTCPeerConnection] = None
        self._dc: Optional[RTCDataChannel] = None
        self._ws_phone: Optional[web.WebSocketResponse] = None
        self._track_task: Optional[asyncio.Task[Any]] = None
        self._session_lock = asyncio.Lock()

        self._http_runner: Optional[web.AppRunner] = None
        self._https_runner: Optional[web.AppRunner] = None
        self._ca_cert_path: Optional[Path] = None
        self._shutting_down: bool = False

    def _refresh_network(self) -> list[str]:
        ifaces = discover_lan_interfaces()
        self._state.interfaces = [{"ip": i.ip, "name": i.name} for i in ifaces]
        ips = [i.ip for i in ifaces]
        cur = self._state.settings.active_ip
        if not cur or cur not in ips:
            self._state.update_settings({"active_ip": ips[0]})
        return ips

    async def start(self) -> None:
        apply_webrtc_lan_tuning()

        self._state.http_port = self._http_port
        self._state.https_port = self._https_port

        ips = self._refresh_network()
        ssl_ctx, ca_path = ensure_tls_context(self._data_dir / "certs", ips)
        self._ca_cert_path = ca_path

        # 1. Local HTTP Server (127.0.0.1 — PC Dashboard + Android USB via `adb reverse`)
        dash_app = web.Application()
        dash_app.router.add_get("/", self._handle_dashboard_html)
        dash_app.router.add_get("/cam", self._handle_phone_html)
        dash_app.router.add_get("/manifest.json", self._handle_manifest)
        dash_app.router.add_get("/ca.crt", self._handle_ca_cert)
        dash_app.router.add_get("/api/ping", self._handle_ping)
        dash_app.router.add_post("/api/offer", self._handle_webrtc_offer)
        dash_app.router.add_get("/ws/h264", self._handle_ws_h264)

        dash_app.router.add_get("/api/status", self._handle_status)
        dash_app.router.add_post("/api/settings", self._handle_update_settings)
        dash_app.router.add_post("/api/settings/reset", self._handle_reset_settings)
        dash_app.router.add_post("/api/phone/command", self._handle_phone_command)
        dash_app.router.add_post("/api/vcam/reconnect", self._handle_vcam_reconnect)
        dash_app.router.add_post("/api/driver/install", self._handle_driver_install)
        dash_app.router.add_post("/api/driver/uninstall", self._handle_driver_uninstall)
        dash_app.router.add_get("/api/adb/devices", self._handle_adb_devices)
        dash_app.router.add_post("/api/adb/connect", self._handle_adb_connect)
        dash_app.router.add_get("/api/qr.png", self._handle_qr_png)
        dash_app.router.add_get("/preview.mjpg", self._handle_preview_mjpg)

        self._http_runner = web.AppRunner(dash_app, access_log=None)
        await self._http_runner.setup()
        http_site = web.TCPSite(self._http_runner, "127.0.0.1", self._http_port)
        await http_site.start()

        # 2. LAN HTTPS Server (0.0.0.0 — iPhone Safari & Android Chrome over Wi-Fi)
        phone_app = web.Application()
        phone_app.router.add_get("/", self._handle_phone_redirect)
        phone_app.router.add_get("/cam", self._handle_phone_html)
        phone_app.router.add_get("/manifest.json", self._handle_manifest)
        phone_app.router.add_get("/ca.crt", self._handle_ca_cert)
        phone_app.router.add_get("/api/ping", self._handle_ping)
        phone_app.router.add_post("/api/offer", self._handle_webrtc_offer)
        phone_app.router.add_get("/ws/h264", self._handle_ws_h264)

        self._https_runner = web.AppRunner(phone_app, access_log=None)
        await self._https_runner.setup()
        https_site = web.TCPSite(self._https_runner, "0.0.0.0", self._https_port, ssl_context=ssl_ctx)
        await https_site.start()

        logger.info("Dashboard ready: http://127.0.0.1:%d", self._http_port)
        logger.info("Phone PWA ready: https://%s:%d/cam", self._state.settings.active_ip, self._https_port)

    async def stop(self) -> None:
        self._shutting_down = True
        self._vcam.wake_preview_watchers()
        await self._close_active_session()
        if self._https_runner:
            await self._https_runner.cleanup()
        if self._http_runner:
            await self._http_runner.cleanup()
        self._executor.shutdown(wait=False, cancel_futures=True)

    async def _close_active_session(self) -> None:
        if self._track_task and not self._track_task.done():
            self._track_task.cancel()
            try:
                await self._track_task
            except asyncio.CancelledError:
                pass
        self._track_task = None
        self._dc = None

        if self._pc is not None:
            pc = self._pc
            self._pc = None
            try:
                await pc.close()
            except Exception:
                pass

        if self._ws_phone is not None:
            ws = self._ws_phone
            self._ws_phone = None
            if not ws.closed:
                try:
                    await ws.close()
                except Exception:
                    pass

        self._state.set_phone_connected(False)
        self._vcam.clear_live_frame()

    # ---------- Phone Handlers (HTTPS Wi-Fi + HTTP USB) ----------

    async def _handle_phone_redirect(self, request: web.Request) -> web.StreamResponse:
        raise web.HTTPFound("/cam")

    async def _handle_phone_html(self, request: web.Request) -> web.Response:
        html = (get_static_dir() / "phone.html").read_text(encoding="utf-8")
        return web.Response(text=html, content_type="text/html", charset="utf-8")

    async def _handle_manifest(self, request: web.Request) -> web.Response:
        manifest = {
            "name": "PhoneCam",
            "short_name": "PhoneCam",
            "start_url": "/cam",
            "display": "standalone",
            "background_color": "#090d14",
            "theme_color": "#090d14",
        }
        return web.json_response(manifest)

    async def _handle_ca_cert(self, request: web.Request) -> web.Response:
        if not self._ca_cert_path or not self._ca_cert_path.exists():
            return web.Response(status=404, text="CA cert not found")
        return web.Response(
            body=self._ca_cert_path.read_bytes(),
            content_type="application/x-x509-ca-cert",
            headers={"Content-Disposition": 'attachment; filename="PhoneCam-CA.crt"'},
        )

    async def _handle_ping(self, request: web.Request) -> web.Response:
        return web.json_response({"ok": True})

    # ---------- Ultra-Low-Latency WebCodecs H.264 over WebSocket ----------

    async def _handle_ws_h264(self, request: web.Request) -> web.WebSocketResponse:
        """Receives hardware-encoded Annex-B H.264 access units directly over WebSocket (USB or Wi-Fi)."""
        ws = web.WebSocketResponse(max_msg_size=8 * 1024 * 1024, heartbeat=15.0)
        await ws.prepare(request)

        is_usb = request.query.get("usb") == "1" or (request.remote in ("127.0.0.1", "::1") and not request.secure)
        transport_label = "webcodecs-usb" if is_usb else "webcodecs-wifi"
        device_name = str(request.query.get("device", "Phone"))[:80]

        async with self._session_lock:
            await self._close_active_session()
            self._ws_phone = ws
            self._state.set_phone_connected(True, device_name=device_name, transport=transport_label)
            self._state.update_phone_telemetry({"codec": "H264 WebCodecs", "transport": transport_label})

        logger.info("WebCodecs H.264 stream opened (%s, device=%s)", transport_label, device_name)

        decoder = configure_h264_decoder_context(av.CodecContext.create("h264", "r"))
        loop = asyncio.get_running_loop()

        fps_count = 0
        fps_win_start = time.monotonic()
        current_fps = 0.0

        def _decode_and_push(raw_bytes: bytes, settings_snap: Any) -> tuple[int, int]:
            """Decode Annex-B H.264 packet in worker thread (always decode in order to keep references valid)."""
            pkt = av.Packet(raw_bytes)
            frames = decoder.decode(pkt)
            if not frames:
                return 0, 0
            # Push only the newest frame from this access unit
            f = frames[-1]
            i420 = process_av_frame_to_i420(f, settings_snap)
            self._vcam.submit_frame(i420)
            return f.width, f.height

        try:
            async for msg in ws:
                if self._ws_phone is not ws or self._shutting_down:
                    break
                if msg.type == WSMsgType.BINARY:
                    if not msg.data:
                        continue
                    settings_snap = self._state.get_effective_settings_snapshot()
                    try:
                        w, h = await loop.run_in_executor(self._executor, _decode_and_push, msg.data, settings_snap)
                    except av.error.InvalidDataError:
                        # Waiting for next IDR keyframe
                        continue
                    except Exception as exc:
                        logger.debug("H264 decode skip: %s", exc)
                        continue

                    if w > 0 and h > 0:
                        fps_count += 1
                        now = time.monotonic()
                        dt = now - fps_win_start
                        if dt >= 1.0:
                            current_fps = fps_count / dt
                            fps_count = 0
                            fps_win_start = now
                        self._state.record_incoming_frame(w, h, current_fps)

                elif msg.type == WSMsgType.TEXT:
                    try:
                        data = json.loads(msg.data)
                        if data.get("type") == "telemetry":
                            payload = dict(data.get("payload", {}))
                            payload.setdefault("transport", transport_label)
                            self._state.update_phone_telemetry(payload)
                    except Exception:
                        pass
                elif msg.type in (WSMsgType.ERROR, WSMsgType.CLOSE):
                    break
        except asyncio.CancelledError:
            pass
        finally:
            logger.info("WebCodecs H.264 stream closed (%s)", transport_label)
            if self._ws_phone is ws:
                self._ws_phone = None
                self._state.set_phone_connected(False)
                self._vcam.clear_live_frame()
        return ws

    # ---------- Upgraded WebRTC (H.264 High Profile Level 5.1 + Fixed 25Mbps REMB) ----------

    async def _handle_webrtc_offer(self, request: web.Request) -> web.Response:
        try:
            body = await request.json()
            sdp = body["sdp"]
            sdp_type = body["type"]
            device_name = str(body.get("device_name", ""))[:80]
        except Exception as exc:
            return web.json_response({"error": f"Invalid offer payload: {exc}"}, status=400)

        async with self._session_lock:
            await self._close_active_session()

            pc = RTCPeerConnection(configuration=RTCConfiguration(iceServers=[]))
            self._pc = pc

            @pc.on("connectionstatechange")
            async def on_connectionstatechange() -> None:
                logger.info("WebRTC connection state: %s", pc.connectionState)
                if pc is not self._pc:
                    return
                if pc.connectionState == "connected":
                    self._state.set_phone_connected(True, device_name=device_name, transport="webrtc")
                elif pc.connectionState in ("failed", "closed"):
                    self._state.set_phone_connected(False)
                    self._vcam.clear_live_frame()

            @pc.on("datachannel")
            def on_datachannel(channel: RTCDataChannel) -> None:
                logger.info("DataChannel opened: %s", channel.label)
                if pc is not self._pc:
                    return
                self._dc = channel

                @channel.on("message")
                def on_message(message: Any) -> None:
                    if not isinstance(message, str):
                        return
                    try:
                        data = json.loads(message)
                        if data.get("type") == "telemetry":
                            payload = dict(data.get("payload", {}))
                            payload.setdefault("transport", "webrtc")
                            self._state.update_phone_telemetry(payload)
                    except Exception:
                        pass

                @channel.on("close")
                def on_close() -> None:
                    if self._dc is channel:
                        self._dc = None

            @pc.on("track")
            def on_track(track: Any) -> None:
                logger.info("Incoming WebRTC track: %s", track.kind)
                if track.kind != "video" or pc is not self._pc:
                    return
                self._state.set_phone_connected(True, device_name=device_name, transport="webrtc")
                self._track_task = asyncio.create_task(self._consume_video_track(pc, track))

            offer = RTCSessionDescription(sdp=sdp, type=sdp_type)
            await pc.setRemoteDescription(offer)

            answer = await pc.createAnswer()
            tuned_sdp = _tune_sdp_bitrate(answer.sdp, max_bitrate_kbps=25000)
            await pc.setLocalDescription(RTCSessionDescription(sdp=tuned_sdp, type=answer.type))

            # Log negotiated video codec for transparency
            for line in pc.localDescription.sdp.splitlines():
                if line.startswith("a=fmtp:") and "profile-level-id" in line:
                    logger.info("Negotiated H.264 SDP: %s", line)
                    self._state.update_phone_telemetry({"codec": line.split("profile-level-id=", 1)[-1][:6].upper()})
                    break

            for _ in range(50):
                if pc.iceGatheringState == "complete":
                    break
                await asyncio.sleep(0.05)

            local = pc.localDescription
            return web.json_response({"sdp": local.sdp, "type": local.type})

    async def _consume_video_track(self, pc: RTCPeerConnection, track: Any) -> None:
        loop = asyncio.get_running_loop()
        pending_future: Optional[asyncio.Future[Any]] = None
        fps_count = 0
        fps_win_start = time.monotonic()
        current_fps = 0.0

        def _process_and_submit(av_frame: av.VideoFrame, settings_snap: Any) -> None:
            i420 = process_av_frame_to_i420(av_frame, settings_snap)
            self._vcam.submit_frame(i420)

        try:
            while pc is self._pc:
                frame = await track.recv()
                fps_count += 1
                now = time.monotonic()
                dt = now - fps_win_start
                if dt >= 1.0:
                    current_fps = fps_count / dt
                    fps_count = 0
                    fps_win_start = now

                self._state.record_incoming_frame(frame.width, frame.height, current_fps)

                # Never block asyncio event loop with frame conversion; drop stale frames if worker busy
                if pending_future is not None and not pending_future.done():
                    continue

                settings_snap = self._state.get_effective_settings_snapshot()
                pending_future = loop.run_in_executor(
                    self._executor,
                    _process_and_submit,
                    frame,
                    settings_snap,
                )
        except MediaStreamError:
            logger.info("Video track ended cleanly.")
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            logger.exception("Video track consumer error: %s", exc)
        finally:
            if pc is self._pc:
                self._state.set_phone_connected(False)
                self._vcam.clear_live_frame()

    # ---------- Desktop Dashboard Handlers ----------

    async def _handle_dashboard_html(self, request: web.Request) -> web.Response:
        html = (get_static_dir() / "dashboard.html").read_text(encoding="utf-8")
        return web.Response(text=html, content_type="text/html", charset="utf-8")

    async def _handle_status(self, request: web.Request) -> web.Response:
        return web.json_response(self._state.to_status_dict())

    async def _handle_update_settings(self, request: web.Request) -> web.Response:
        try:
            patch = await request.json()
        except Exception:
            return web.json_response({"error": "Invalid JSON"}, status=400)

        _, fmt_changed = self._state.update_settings(patch)
        if fmt_changed:
            self._vcam.request_reopen()
        return web.json_response(self._state.to_status_dict())

    async def _handle_reset_settings(self, request: web.Request) -> web.Response:
        self._state.reset_adjustments()
        return web.json_response(self._state.to_status_dict())

    async def _handle_phone_command(self, request: web.Request) -> web.Response:
        try:
            cmd = await request.json()
        except Exception:
            return web.json_response({"error": "Invalid JSON"}, status=400)

        msg = json.dumps({"type": "command", "payload": cmd})

        # Send via active WebSocket (WebCodecs mode) or WebRTC DataChannel
        ws = self._ws_phone
        if ws is not None and not ws.closed:
            try:
                await ws.send_str(msg)
                return web.json_response({"ok": True})
            except Exception as exc:
                return web.json_response({"ok": False, "error": str(exc)}, status=500)

        dc = self._dc
        if dc is not None and dc.readyState == "open":
            try:
                dc.send(msg)
                return web.json_response({"ok": True})
            except Exception as exc:
                return web.json_response({"ok": False, "error": str(exc)}, status=500)

        return web.json_response({"ok": False, "error": "Телефон не подключён"}, status=409)

    async def _handle_vcam_reconnect(self, request: web.Request) -> web.Response:
        self._vcam.request_reopen()
        await asyncio.sleep(0.4)
        return web.json_response(self._state.to_status_dict())

    async def _handle_driver_install(self, request: web.Request) -> web.Response:
        loop = asyncio.get_running_loop()
        code = await loop.run_in_executor(None, install_driver, "PhoneCam", self._https_port)
        if code == 0:
            self._vcam.request_reopen()
            await asyncio.sleep(0.5)
        return web.json_response({"ok": code == 0, "exit_code": code, "status": self._state.to_status_dict()})

    async def _handle_driver_uninstall(self, request: web.Request) -> web.Response:
        loop = asyncio.get_running_loop()
        code = await loop.run_in_executor(None, uninstall_driver)
        self._vcam.request_reopen()
        await asyncio.sleep(0.4)
        return web.json_response({"ok": code == 0, "exit_code": code, "status": self._state.to_status_dict()})

    async def _handle_adb_devices(self, request: web.Request) -> web.Response:
        loop = asyncio.get_running_loop()
        adb_path, devices = await loop.run_in_executor(None, list_adb_devices)
        return web.json_response(
            {
                "adb_available": adb_path is not None,
                "devices": [{"serial": d.serial, "state": d.state, "model": d.model} for d in devices],
            }
        )

    async def _handle_adb_connect(self, request: web.Request) -> web.Response:
        serial = None
        try:
            body = await request.json()
            serial = body.get("serial")
        except Exception:
            pass
        loop = asyncio.get_running_loop()
        res = await loop.run_in_executor(
            None,
            setup_android_usb,
            self._http_port,
            self._https_port,
            serial,
            True,
        )
        return web.json_response(res, status=200 if res.get("ok") else 400)

    async def _handle_qr_png(self, request: web.Request) -> web.Response:
        url = request.query.get("url")
        if not url:
            url = self._state.to_status_dict()["network"]["phone_url"]
        if not url:
            return web.Response(status=400, text="No URL")

        qr = qrcode.QRCode(
            version=None,
            error_correction=qrcode.constants.ERROR_CORRECT_M,
            box_size=8,
            border=2,
        )
        qr.add_data(url)
        qr.make(fit=True)
        img = qr.make_image(fill_color="#0f172a", back_color="#ffffff")
        buf = io.BytesIO()
        img.save(buf, format="PNG")
        return web.Response(
            body=buf.getvalue(),
            content_type="image/png",
            headers={"Cache-Control": "no-store"},
        )

    async def _handle_preview_mjpg(self, request: web.Request) -> web.StreamResponse:
        resp = web.StreamResponse(
            status=200,
            headers={
                "Content-Type": "multipart/x-mixed-replace; boundary=frame",
                "Cache-Control": "no-store, no-cache, must-revalidate",
                "Pragma": "no-cache",
            },
        )
        await resp.prepare(request)
        self._vcam.register_preview_watcher()
        loop = asyncio.get_running_loop()
        seq = -1

        try:
            while not self._shutting_down:
                jpeg, seq = await loop.run_in_executor(
                    None, self._vcam.wait_next_preview_jpeg, seq, 0.5
                )
                if self._shutting_down:
                    break
                if not jpeg:
                    continue
                chunk = (
                    b"--frame\r\n"
                    b"Content-Type: image/jpeg\r\n"
                    + f"Content-Length: {len(jpeg)}\r\n\r\n".encode("ascii")
                    + jpeg
                    + b"\r\n"
                )
                await resp.write(chunk)
        except (asyncio.CancelledError, ConnectionResetError, BrokenPipeError):
            pass
        finally:
            self._vcam.unregister_preview_watcher()
        return resp
