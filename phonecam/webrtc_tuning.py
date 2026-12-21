"""WebRTC LAN performance tuning for aiortc: H.264 High/Main Level 5.1, low-delay decode, high REMB."""

from __future__ import annotations

import logging
from typing import Optional

import av
from aiortc import codecs as aiortc_codecs
from aiortc import rate as aiortc_rate
from aiortc.codecs import h264 as aiortc_h264
from aiortc.rtcrtpparameters import RTCRtcpFeedback, RTCRtpCodecParameters

logger = logging.getLogger("phonecam.tuning")

_APPLIED = False

# Target LAN REMB advertised to phone encoders (25 Mbps) so local Wi-Fi never throttles quality.
LAN_REMB_BPS = 25_000_000


def configure_h264_decoder_context(codec: av.CodecContext) -> av.CodecContext:
    """Configure an FFmpeg H.264 decoder for lowest latency + multi-slice parallelism."""
    try:
        codec.thread_type = "SLICE"
        codec.thread_count = 4
    except Exception:
        pass
    try:
        codec.flags |= av.codec.context.Flags.low_delay
    except Exception:
        pass
    return codec


def apply_webrtc_lan_tuning() -> None:
    """Unlock H.264 High/Main/Baseline Level 5.1 (up to 4K60), low-delay decoding, and fixed LAN REMB."""
    global _APPLIED
    if _APPLIED:
        return
    _APPLIED = True

    # 1. Replace aiortc's default Level 3.1 Baseline-only list with High/Main/Baseline Level 5.1 (4K60 capable)
    #    Keep H.264 ahead of VP8 so hardware encoders on iPhone & Android are always preferred.
    new_video_codecs: list[RTCRtpCodecParameters] = []
    dynamic_pt = 97

    def add_codec(mime_type: str, params: Optional[dict[str, str]] = None) -> None:
        nonlocal dynamic_pt
        new_video_codecs.extend(
            [
                RTCRtpCodecParameters(
                    mimeType=mime_type,
                    clockRate=90000,
                    payloadType=dynamic_pt,
                    rtcpFeedback=[
                        RTCRtcpFeedback(type="nack"),
                        RTCRtcpFeedback(type="nack", parameter="pli"),
                        RTCRtcpFeedback(type="goog-remb"),
                    ],
                    parameters=params or {},
                ),
                RTCRtpCodecParameters(
                    mimeType="video/rtx",
                    clockRate=90000,
                    payloadType=dynamic_pt + 1,
                    parameters={"apt": dynamic_pt},
                ),
            ]
        )
        dynamic_pt += 2

    # Profiles in preference order:
    # 640c33 = Constrained High L5.1 (Apple VideoToolbox / Chrome HW favorite)
    # 640033 = High L5.1
    # 4d0033 = Main L5.1
    # 42e033 = Constrained Baseline L5.1
    # 420033 = Baseline L5.1
    for profile_level_id in ("640c33", "640033", "4d0033", "42e033", "420033"):
        add_codec(
            "video/H264",
            {
                "level-asymmetry-allowed": "1",
                "packetization-mode": "1",
                "profile-level-id": profile_level_id,
            },
        )

    # Keep VP8 as fallback
    add_codec("video/VP8")

    aiortc_codecs.CODECS["video"][:] = new_video_codecs

    # 2. Configure H264Decoder for low-latency SLICE-threaded decoding
    orig_h264_init = aiortc_h264.H264Decoder.__init__

    def _fast_h264_init(self: aiortc_h264.H264Decoder) -> None:
        orig_h264_init(self)
        configure_h264_decoder_context(self.codec)

    aiortc_h264.H264Decoder.__init__ = _fast_h264_init  # type: ignore[method-assign]

    # 3. Disable false-positive LAN overuse throttling in RemoteBitrateEstimator
    #    On LAN, Python GIL pauses can make OveruseDetector slash bitrate unnecessarily.
    #    Instead, report a steady 25 Mbps REMB every 500ms so the phone honors its configured bitrate.
    def _lan_remb_add(
        self: aiortc_rate.RemoteBitrateEstimator,
        arrival_time_ms: int,
        abs_send_time: int,
        payload_size: int,
        ssrc: int,
    ) -> Optional[tuple[int, list[int]]]:
        self.ssrcs[ssrc] = arrival_time_ms
        if self.last_update_ms is None or (arrival_time_ms - self.last_update_ms) >= 500:
            self.last_update_ms = arrival_time_ms
            return LAN_REMB_BPS, list(self.ssrcs.keys())
        return None

    aiortc_rate.RemoteBitrateEstimator.add = _lan_remb_add  # type: ignore[method-assign]

    logger.info("WebRTC LAN tuning applied: H.264 High/Main/Baseline L5.1 + SLICE low_delay + 25Mbps REMB")
