//! RTP H.264 sequence reorder buffer, Access Unit assembler, SPS/PPS cache, and instant PLI recovery.

use bytes::Bytes;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use webrtc::rtp::codecs::h264::H264Packet;
use webrtc::rtp::packet::Packet as RtpPacket;
use webrtc::rtp::packetizer::Depacketizer;

/// Maximum time to wait for a missing/reordered UDP packet (allows fast 15ms NACK + Wi-Fi retransmit).
const REORDER_WAIT: Duration = Duration::from_millis(65);
/// Maximum packets buffered while waiting for a gap before declaring loss (fits a full 25 Mbps IDR burst).
const MAX_BUFFER_PACKETS: usize = 256;
/// Minimum interval between consecutive RTCP PLI requests.
const PLI_COOLDOWN: Duration = Duration::from_millis(350);

struct BufferedRtp {
    timestamp: u32,
    marker: bool,
    payload: Bytes,
    arrived: Instant,
}

pub struct RtpH264Assembler {
    // Monotonic 64-bit sequence unwrapper
    initialized: bool,
    last_raw_seq: u16,
    cycles: u64,
    next_seq: u64,

    buffer: BTreeMap<u64, BufferedRtp>,
    depacketizer: H264Packet,
    access_unit: Vec<u8>,
    current_ts: Option<u32>,

    waiting_for_keyframe: bool,
    last_pli_sent: Option<Instant>,
    cached_sps: Option<Vec<u8>>,
    cached_pps: Option<Vec<u8>>,
}

pub struct AssembleOutput {
    pub frames: Vec<Vec<u8>>,
    pub request_pli: bool,
}

impl RtpH264Assembler {
    pub fn new() -> Self {
        Self {
            initialized: false,
            last_raw_seq: 0,
            cycles: 0,
            next_seq: 0,
            buffer: BTreeMap::new(),
            depacketizer: H264Packet::default(),
            access_unit: Vec::with_capacity(128 * 1024),
            current_ts: None,
            waiting_for_keyframe: true,
            last_pli_sent: None,
            cached_sps: None,
            cached_pps: None,
        }
    }

    /// Force recovery to next clean IDR keyframe (e.g. after decoder error or queue drop).
    pub fn mark_corrupted(&mut self) {
        self.access_unit.clear();
        self.current_ts = None;
        self.depacketizer = H264Packet::default();
        self.waiting_for_keyframe = true;
    }

    /// Highest extended 32-bit sequence number seen so far (for RFC 3550 RTCP ReceiverReport).
    pub fn highest_ext_seq(&self) -> u32 {
        if !self.initialized {
            0
        } else {
            ((self.cycles as u32) << 16) | (self.last_raw_seq as u32)
        }
    }

    fn unwrap_seq(&mut self, seq: u16) -> u64 {
        if !self.initialized {
            self.initialized = true;
            self.last_raw_seq = seq;
            self.cycles = 0;
            self.next_seq = seq as u64;
            return seq as u64;
        }

        let diff = seq.wrapping_sub(self.last_raw_seq) as i16;
        if diff > 0 {
            if seq < self.last_raw_seq {
                self.cycles += 1;
            }
            self.last_raw_seq = seq;
            (self.cycles << 16) | seq as u64
        } else {
            // Reordered / older packet
            let cyc = if seq > self.last_raw_seq {
                self.cycles.saturating_sub(1)
            } else {
                self.cycles
            };
            (cyc << 16) | seq as u64
        }
    }

    pub fn push(&mut self, pkt: RtpPacket) -> AssembleOutput {
        let now = Instant::now();
        let seq = self.unwrap_seq(pkt.header.sequence_number);

        // Drop duplicate or already-passed packet
        if seq < self.next_seq {
            return AssembleOutput {
                frames: Vec::new(),
                request_pli: false,
            };
        }

        self.buffer.entry(seq).or_insert_with(|| BufferedRtp {
            timestamp: pkt.header.timestamp,
            marker: pkt.header.marker,
            payload: pkt.payload,
            arrived: now,
        });

        let mut out = AssembleOutput {
            frames: Vec::new(),
            request_pli: false,
        };

        loop {
            // 1. Drain all contiguous in-order packets
            while let Some(item) = self.buffer.remove(&self.next_seq) {
                self.next_seq += 1;
                self.consume_ordered(item, now, &mut out);
            }

            // 2. Check if there is a gap that has timed out or exceeded buffer size
            let Some((&first_key, first_item)) = self.buffer.iter().next() else {
                break;
            };
            let timed_out = now.duration_since(first_item.arrived) >= REORDER_WAIT;
            let overflow = self.buffer.len() >= MAX_BUFFER_PACKETS;

            if timed_out || overflow {
                // Packet loss confirmed: discard partial frame, reset depacketizer, wait for clean IDR + request PLI!
                self.next_seq = first_key;
                self.mark_corrupted();
                if self.should_send_pli(now) {
                    out.request_pli = true;
                }
            } else {
                break;
            }
        }

        if self.waiting_for_keyframe && self.should_send_pli(now) {
            out.request_pli = true;
        }

        out
    }

    fn should_send_pli(&mut self, now: Instant) -> bool {
        match self.last_pli_sent {
            Some(last) if now.duration_since(last) < PLI_COOLDOWN => false,
            _ => {
                self.last_pli_sent = Some(now);
                true
            }
        }
    }

    fn consume_ordered(&mut self, item: BufferedRtp, now: Instant, out: &mut AssembleOutput) {
        if let Some(prev_ts) = self.current_ts {
            if item.timestamp != prev_ts && !self.access_unit.is_empty() {
                self.emit_access_unit(now, out);
            }
        }
        self.current_ts = Some(item.timestamp);

        if !item.payload.is_empty() {
            match self.depacketizer.depacketize(&item.payload) {
                Ok(nals) => {
                    if !nals.is_empty() {
                        self.access_unit.extend_from_slice(&nals);
                    }
                }
                Err(_) => {
                    self.mark_corrupted();
                    if self.should_send_pli(now) {
                        out.request_pli = true;
                    }
                    return;
                }
            }
        }

        if item.marker && !self.access_unit.is_empty() {
            self.emit_access_unit(now, out);
        }
    }

    fn emit_access_unit(&mut self, now: Instant, out: &mut AssembleOutput) {
        let au = std::mem::take(&mut self.access_unit);
        self.current_ts = None;

        let (has_idr, has_sps, has_pps) = self.inspect_and_cache_params(&au);

        if self.waiting_for_keyframe {
            if !has_idr {
                // Ignore P-frames until a clean IDR arrives so decoder never smears!
                if self.should_send_pli(now) {
                    out.request_pli = true;
                }
                return;
            }
            self.waiting_for_keyframe = false;
            self.last_pli_sent = None;
        }

        // If an IDR arrived without inline SPS/PPS, prepend our cached SPS/PPS cleanly
        if has_idr && (!has_sps || !has_pps) {
            let mut full = Vec::with_capacity(au.len() + 128);
            if !has_sps {
                if let Some(ref sps) = self.cached_sps {
                    full.extend_from_slice(sps);
                }
            }
            if !has_pps {
                if let Some(ref pps) = self.cached_pps {
                    full.extend_from_slice(pps);
                }
            }
            full.extend_from_slice(&au);
            out.frames.push(full);
        } else {
            out.frames.push(au);
        }
    }

    fn inspect_and_cache_params(&mut self, data: &[u8]) -> (bool, bool, bool) {
        let mut has_idr = false;
        let mut has_sps = false;
        let mut has_pps = false;

        let mut starts: Vec<(usize, usize)> = Vec::new();
        let len = data.len();
        let mut i = 0;
        while i + 3 < len {
            if data[i] == 0 && data[i + 1] == 0 {
                if data[i + 2] == 1 {
                    starts.push((i, i + 3));
                    i += 3;
                    continue;
                } else if i + 4 <= len && data[i + 2] == 0 && data[i + 3] == 1 {
                    starts.push((i, i + 4));
                    i += 4;
                    continue;
                }
            }
            i += 1;
        }

        for idx in 0..starts.len() {
            let (sc_start, nal_start) = starts[idx];
            let nal_end = if idx + 1 < starts.len() {
                starts[idx + 1].0
            } else {
                len
            };
            if nal_start >= nal_end {
                continue;
            }
            let nal_type = data[nal_start] & 0x1F;
            match nal_type {
                5 => has_idr = true,
                7 => {
                    has_sps = true;
                    self.cached_sps = Some(data[sc_start..nal_end].to_vec());
                }
                8 => {
                    has_pps = true;
                    self.cached_pps = Some(data[sc_start..nal_end].to_vec());
                }
                _ => {}
            }
        }

        (has_idr, has_sps, has_pps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use webrtc::rtp::header::Header;

    fn make_pkt(seq: u16, ts: u32, marker: bool, nal: &[u8]) -> RtpPacket {
        RtpPacket {
            header: Header {
                sequence_number: seq,
                timestamp: ts,
                marker,
                ..Default::default()
            },
            payload: Bytes::copy_from_slice(nal),
        }
    }

    #[test]
    fn reorders_out_of_order_and_recovers_with_pli_on_gap() {
        let mut asm = RtpH264Assembler::new();
        // SPS (nal 7) + PPS (nal 8) + IDR (nal 5) arriving out of order: seq 2 before seq 1
        let sps = [0x67, 0x64, 0x00, 0x1f];
        let idr = [0x65, 0x88, 0x84, 0x01];
        let pframe = [0x41, 0x9a, 0x01, 0x02];

        let o1 = asm.push(make_pkt(10, 1000, false, &sps));
        assert!(o1.frames.is_empty());
        // Out of order: seq 12 arrives before seq 11
        let o2 = asm.push(make_pkt(12, 2000, true, &pframe));
        assert!(o2.frames.is_empty()); // held waiting for seq 11
        // Now seq 11 (IDR) arrives -> both IDR and P-frame emit cleanly in exact order!
        let o3 = asm.push(make_pkt(11, 1000, true, &idr));
        assert_eq!(o3.frames.len(), 2);

        // Simulate packet loss (skip seq 13, send 14..280 to trigger overflow/loss)
        let mut requested_pli = false;
        for s in 14..280u16 {
            let o = asm.push(make_pkt(s, 3000 + s as u32 * 90, true, &pframe));
            if o.request_pli {
                requested_pli = true;
            }
            // Must NOT emit broken P-frames while waiting for IDR!
            assert!(o.frames.is_empty());
        }
        assert!(requested_pli, "Expected PLI request after packet loss");

        // Now a clean IDR arrives -> immediately resumes emitting frames (with cached SPS prepended)!
        let o_rec = asm.push(make_pkt(280, 99000, true, &idr));
        assert_eq!(o_rec.frames.len(), 1);
        assert!(o_rec.frames[0].windows(4).any(|w| w == [0, 0, 0, 1]));
    }
}
