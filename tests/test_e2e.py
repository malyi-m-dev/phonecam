"""End-to-end smoke & WebRTC pipeline verification for PhoneCam."""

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
from phonecam.processing import encode_preview_jpeg, process_frame, render_status_card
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

    src = np.random.randint(0, 255, (1080, 1920, 3), dtype=np.uint8)

    s = Settings()
    t0 = time.perf_counter()
    out = process_frame(src, s)
    t1 = time.perf_counter()
    assert out.shape == (1080, 1920, 3) and out.dtype == np.uint8
    print(f"2a. Neutral 1080p frame: {(t1 - t0) * 1000:.2f} ms")

    s2 = Settings(
        rotation=90,
        mirror_h=True,
        zoom=1.4,
        pan_x=0.2,
        brightness=10,
        contrast=1.15,
        saturation=1.2,
        warmth=8,
    )
    t0 = time.perf_counter()
    out2 = process_frame(src, s2)
    t1 = time.perf_counter()
    assert out2.shape == (1080, 1920, 3)
    print(f"2b. Full transform + LUT + sat 1080p: {(t1 - t0) * 1000:.2f} ms")

    s3 = Settings(fit_mode="contain")
    out3 = process_frame(np.zeros((1920, 1080, 3), dtype=np.uint8), s3)
    assert out3.shape == (1080, 1920, 3)

    jpg = encode_preview_jpeg(out2)
    assert jpg[:2] == b"\xff\xd8" and len(jpg) > 1000

    card = render_status_card(1920, 1080, "PhoneCam Test", "Subtitle")
    assert card.shape == (1080, 1920, 3)
    print("2c. Processing, JPEG preview, and status card OK")


async def test_webrtc_runtime() -> None:
    runtime = PhoneCamRuntime(Path("D:/dev/phonecam"), http_port=18080, https_port=18443)
    runtime.start()

    ssl_ctx = ssl.create_default_context()
    ssl_ctx.check_hostname = False
    ssl_ctx.verify_mode = ssl.CERT_NONE

    try:
        async with aiohttp.ClientSession() as sess:
            async with sess.get("http://127.0.0.1:18080/") as r:
                assert r.status == 200 and "PhoneCam" in await r.text()
            async with sess.get("http://127.0.0.1:18080/api/qr.png") as r:
                png = await r.read()
                assert r.status == 200 and png[:4] == b"\x89PNG"
            async with sess.get("https://127.0.0.1:18443/cam", ssl=ssl_ctx) as r:
                assert r.status == 200 and "getUserMedia" in await r.text()
            async with sess.get("https://127.0.0.1:18443/ca.crt", ssl=ssl_ctx) as r:
                assert r.status == 200 and "BEGIN CERTIFICATE" in await r.text()

            pc = RTCPeerConnection()
            dc = pc.createDataChannel("control")
            got_cmd = asyncio.Event()
            dc_open = asyncio.Event()

            @dc.on("open")
            def _on_open() -> None:
                dc_open.set()
                dc.send(
                    json.dumps(
                        {
                            "type": "telemetry",
                            "payload": {"device_name": "TestPhone", "battery": 88, "preset": "1080p"},
                        }
                    )
                )

            @dc.on("message")
            def _on_msg(m: str) -> None:
                if json.loads(m).get("payload", {}).get("action") == "set_dim":
                    got_cmd.set()

            pc.addTrack(DummyVideoTrack())
            offer = await pc.createOffer()
            await pc.setLocalDescription(offer)

            async with sess.post(
                "https://127.0.0.1:18443/api/offer",
                json={
                    "sdp": pc.localDescription.sdp,
                    "type": pc.localDescription.type,
                    "device_name": "TestPhone",
                },
                ssl=ssl_ctx,
            ) as r:
                assert r.status == 200
                ans = await r.json()

            await pc.setRemoteDescription(RTCSessionDescription(sdp=ans["sdp"], type=ans["type"]))
            await asyncio.wait_for(dc_open.wait(), timeout=6.0)

            st = {}
            for _ in range(40):
                async with sess.get("http://127.0.0.1:18080/api/status") as r:
                    st = await r.json()
                    if st["phone"]["connected"] and st["phone"]["src_width"] > 0:
                        break
                await asyncio.sleep(0.15)

            assert st["phone"]["connected"], f"Not connected: {st}"
            assert st["phone"]["src_width"] == 1280 and st["phone"]["src_height"] == 720, st["phone"]
            assert st["phone"]["battery"] == 88, st["phone"]
            print(
                f"3a. WebRTC live stream OK! {st['phone']['src_width']}x{st['phone']['src_height']} "
                f"battery={st['phone']['battery']}%"
            )

            async with sess.post(
                "http://127.0.0.1:18080/api/phone/command",
                json={"action": "set_dim", "value": True},
            ) as r:
                assert r.status == 200
            await asyncio.wait_for(got_cmd.wait(), timeout=3.0)
            print("3b. DataChannel PC -> Phone remote command OK!")

            async with sess.get("http://127.0.0.1:18080/preview.mjpg") as r:
                assert r.status == 200
                chunk = await asyncio.wait_for(r.content.read(2048), timeout=3.0)
                assert b"--frame" in chunk and b"image/jpeg" in chunk
            print("3c. MJPEG live preview OK!")

            await pc.close()
    finally:
        runtime.stop()


if __name__ == "__main__":
    test_processing()
    asyncio.run(test_webrtc_runtime())
    print("ALL E2E CHECKS PASSED!")
