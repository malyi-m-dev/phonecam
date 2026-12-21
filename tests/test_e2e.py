"""End-to-end verification for PhoneCam v0.2.0 (I420 fast path, WebRTC H.264 L5.1, WebCodecs H.264 WS)."""

from __future__ import annotations

import asyncio
import json
import ssl
import time
from pathlib import Path

import aiohttp
import av
import numpy as np
from aiortc import RTCPeerConnection, RTCSessionDescription, VideoStreamTrack

from phonecam.app import PhoneCamRuntime
from phonecam.network import discover_lan_interfaces
from phonecam.processing import (
    encode_preview_jpeg,
    process_av_frame_to_i420,
    process_frame,
    render_status_card_i420,
)
from phonecam.state import Settings


class DummyVideoTrack(VideoStreamTrack):
    def __init__(self) -> None:
        super().__init__()
        self._arr = np.full((720, 1280, 3), (40, 120, 220), dtype=np.uint8)

    async def recv(self) -> av.VideoFrame:
        pts, time_base = await self.next_timestamp()
        frame = av.VideoFrame.from_ndarray(self._arr, format="rgb24")
        frame.pts = pts
        frame.time_base = time_base
        return frame


def test_processing() -> None:
    ifaces = discover_lan_interfaces()
    print("1. Network interfaces:", [(i.ip, i.name, i.score) for i in ifaces])
    assert len(ifaces) >= 1

    # Zero-copy I420 fast path benchmark (1080p)
    av_1080 = av.VideoFrame.from_ndarray(
        np.random.randint(0, 255, (1080, 1920, 3), dtype=np.uint8), format="rgb24"
    ).reformat(format="yuv420p")

    s_neutral = Settings()
    process_av_frame_to_i420(av_1080, s_neutral)
    t0 = time.perf_counter()
    for _ in range(20):
        out_i420 = process_av_frame_to_i420(av_1080, s_neutral)
    dt_ms = (time.perf_counter() - t0) / 20 * 1000
    assert out_i420.size == 1920 * 1080 * 3 // 2
    print(f"2a. Zero-copy I420 1080p fast path: {dt_ms:.2f} ms ({1000 / max(dt_ms, 0.01):.0f} fps max)")

    # Full transform + color path
    src_rgb = np.random.randint(0, 255, (1080, 1920, 3), dtype=np.uint8)
    s_edit = Settings(rotation=90, mirror_h=True, zoom=1.4, brightness=10, contrast=1.15, saturation=1.2, warmth=8)
    out_rgb = process_frame(src_rgb, s_edit)
    assert out_rgb.shape == (1080, 1920, 3)

    card = render_status_card_i420(1920, 1080, "PhoneCam Test", "Subtitle")
    assert card.size == 1920 * 1080 * 3 // 2
    jpg = encode_preview_jpeg(card, 1920, 1080, is_i420=True)
    assert jpg[:2] == b"\xff\xd8" and len(jpg) > 1000
    print("2b. Processing, I420 status card, and JPEG preview OK")


def _make_h264_annexb_packets(width: int = 1920, height: int = 1080, count: int = 5) -> list[bytes]:
    enc = av.CodecContext.create("libx264", "w")
    enc.width = width
    enc.height = height
    enc.pix_fmt = "yuv420p"
    enc.options = {"preset": "ultrafast", "tune": "zerolatency"}
    enc.open()
    packets: list[bytes] = []
    for i in range(count):
        arr = np.full((height, width, 3), (20 + i * 20, 140, 220), dtype=np.uint8)
        f = av.VideoFrame.from_ndarray(arr, format="rgb24").reformat(format="yuv420p")
        for pkt in enc.encode(f):
            packets.append(bytes(pkt))
    for pkt in enc.encode(None):
        packets.append(bytes(pkt))
    return packets


async def test_transports() -> None:
    runtime = PhoneCamRuntime(Path("D:/dev/phonecam"), http_port=18080, https_port=18443)
    runtime.start()

    ssl_ctx = ssl.create_default_context()
    ssl_ctx.check_hostname = False
    ssl_ctx.verify_mode = ssl.CERT_NONE

    try:
        async with aiohttp.ClientSession() as sess:
            # Verify ADB endpoint & HTTP/HTTPS pages
            async with sess.get("http://127.0.0.1:18080/api/adb/devices") as r:
                adb_info = await r.json()
                assert r.status == 200 and "adb_available" in adb_info
                print("3a. ADB endpoint OK:", adb_info)

            async with sess.get("http://127.0.0.1:18080/cam?usb=1") as r:
                assert r.status == 200 and "VideoEncoder" in await r.text()

            # Test A: Upgraded WebRTC with H.264 Level 5.1
            pc = RTCPeerConnection()
            dc = pc.createDataChannel("control")
            dc_open = asyncio.Event()
            got_cmd = asyncio.Event()

            @dc.on("open")
            def _on_open() -> None:
                dc_open.set()
                dc.send(json.dumps({"type": "telemetry", "payload": {"device_name": "iPhoneTest", "battery": 91}}))

            @dc.on("message")
            def _on_msg(m: str) -> None:
                if json.loads(m).get("payload", {}).get("action") == "set_dim":
                    got_cmd.set()

            pc.addTrack(DummyVideoTrack())
            offer = await pc.createOffer()
            await pc.setLocalDescription(offer)

            async with sess.post(
                "https://127.0.0.1:18443/api/offer",
                json={"sdp": pc.localDescription.sdp, "type": pc.localDescription.type, "device_name": "iPhoneTest"},
                ssl=ssl_ctx,
            ) as r:
                assert r.status == 200
                ans = await r.json()

            # Confirm H.264 Level 5.1 (not 3.1!) is negotiated in SDP answer
            assert "33" in ans["sdp"] and "42e01f" not in ans["sdp"].lower(), "Expected Level 5.1 H.264 in SDP!"
            await pc.setRemoteDescription(RTCSessionDescription(sdp=ans["sdp"], type=ans["type"]))
            await asyncio.wait_for(dc_open.wait(), timeout=6.0)

            st = {}
            for _ in range(40):
                async with sess.get("http://127.0.0.1:18080/api/status") as r:
                    st = await r.json()
                    if st["phone"]["connected"] and st["phone"]["src_width"] > 0:
                        break
                await asyncio.sleep(0.15)
            assert st["phone"]["connected"] and st["phone"]["src_width"] == 1280
            print("3b. WebRTC H.264 L5.1 OK!", st["phone"]["codec"], f"{st['phone']['src_width']}x{st['phone']['src_height']}")

            async with sess.post("http://127.0.0.1:18080/api/phone/command", json={"action": "set_dim", "value": True}) as r:
                assert r.status == 200
            await asyncio.wait_for(got_cmd.wait(), timeout=3.0)
            await pc.close()

            # Test B: Ultra-Low-Latency WebCodecs H.264 over WebSocket (1080p USB simulation)
            packets = _make_h264_annexb_packets(1920, 1080, count=5)
            assert len(packets) >= 3
            async with sess.ws_connect("http://127.0.0.1:18080/ws/h264?usb=1&device=PixelUSB") as ws:
                await ws.send_str(json.dumps({"type": "telemetry", "payload": {"device_name": "PixelUSB", "battery": 77}}))
                for p in packets:
                    await ws.send_bytes(p)
                    await asyncio.sleep(0.02)

                for _ in range(30):
                    async with sess.get("http://127.0.0.1:18080/api/status") as r:
                        st = await r.json()
                        if st["phone"]["transport"] == "webcodecs-usb" and st["phone"]["src_width"] == 1920:
                            break
                    await asyncio.sleep(0.1)

                assert st["phone"]["transport"] == "webcodecs-usb", st["phone"]
                assert st["phone"]["src_width"] == 1920 and st["phone"]["src_height"] == 1080, st["phone"]
                assert st["phone"]["battery"] == 77

                # Verify remote command PC -> Phone over WS
                async with sess.post("http://127.0.0.1:18080/api/phone/command", json={"action": "flip_camera"}) as r:
                    assert r.status == 200
                ws_msg = await asyncio.wait_for(ws.receive_json(), timeout=3.0)
                assert ws_msg["payload"]["action"] == "flip_camera"
                print("3c. WebCodecs H.264 USB 1080p stream + remote command OK!")

            # Test C: MJPEG live preview
            async with sess.get("http://127.0.0.1:18080/preview.mjpg") as r:
                chunk = await asyncio.wait_for(r.content.read(2048), timeout=3.0)
                assert b"--frame" in chunk and b"image/jpeg" in chunk
            print("3d. MJPEG live preview OK!")
    finally:
        runtime.stop()


if __name__ == "__main__":
    test_processing()
    asyncio.run(test_transports())
    print("ALL v0.2.0 E2E CHECKS PASSED!")
