//! Native Windows Media Foundation H.264 MFT decoder (High Profile L5.1 / 4K60, low-latency, zero external DLLs).

use anyhow::{anyhow, Context, Result};
use std::sync::Once;
use tracing::{debug, info};
use windows::core::{Interface, GUID};
use windows::Win32::Foundation::{E_NOTIMPL, S_OK};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, IMF2DBuffer, IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFStartup, MFVideoArea,
    MFMediaType_Video, MFVideoFormat_H264, MFVideoFormat_NV12, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE,
    MF_MT_SUBTYPE, MFSTARTUP_NOSOCKET, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MF_VERSION,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};

static MF_INIT: Once = Once::new();

fn ensure_mf_started() {
    MF_INIT.call_once(|| unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET);
    });
}

#[derive(Clone)]
pub struct Nv12Frame {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub y_rows: u32,
    pub data: Vec<u8>,
}

pub struct MfH264Decoder {
    mft: IMFTransform,
    width: u32,
    height: u32,
    stride: u32,
    coded_height: u32,
    provides_samples: bool,
    output_buf_size: u32,
}

// Decoder lives exclusively on its dedicated worker thread; marking Send lets us move it into that thread.
unsafe impl Send for MfH264Decoder {}

impl MfH264Decoder {
    pub fn new() -> Result<Self> {
        ensure_mf_started();
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

            let mft: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
                    .context("CoCreateInstance(CLSID_MSH264DecoderMFT)")?;

            // Enable low-latency mode so frames are emitted immediately without B-frame reordering delay
            if let Ok(attrs) = mft.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }

            // Configure H.264 input type
            let in_type: IMFMediaType = MFCreateMediaType()?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            mft.SetInputType(0, &in_type, 0)
                .context("SetInputType(MFVideoFormat_H264)")?;

            let mut dec = Self {
                mft,
                width: 0,
                height: 0,
                stride: 0,
                coded_height: 0,
                provides_samples: false,
                output_buf_size: 0,
            };
            dec.configure_nv12_output()?;

            dec.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            dec.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

            info!("Media Foundation H.264 MFT decoder initialized (low-latency NV12)");
            Ok(dec)
        }
    }

    unsafe fn configure_nv12_output(&mut self) -> Result<()> {
        let mut selected = false;
        for idx in 0..32u32 {
            let Ok(avail) = self.mft.GetOutputAvailableType(0, idx) else {
                break;
            };
            let Ok(sub) = avail.GetGUID(&MF_MT_SUBTYPE) else {
                continue;
            };
            if sub == MFVideoFormat_NV12 {
                self.mft
                    .SetOutputType(0, &avail, 0)
                    .context("SetOutputType(MFVideoFormat_NV12)")?;
                self.read_output_format(&avail);
                selected = true;
                break;
            }
        }
        if !selected {
            return Err(anyhow!("NV12 output type not offered by H.264 MFT"));
        }

        let stream_info = self.mft.GetOutputStreamInfo(0)?;
        self.provides_samples =
            (stream_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        self.output_buf_size = stream_info.cbSize;
        Ok(())
    }

    unsafe fn read_output_format(&mut self, mt: &IMFMediaType) {
        if let Ok(packed) = mt.GetUINT64(&MF_MT_FRAME_SIZE) {
            let w = (packed >> 32) as u32;
            let h = (packed & 0xFFFF_FFFF) as u32;
            if w > 0 && h > 0 {
                self.width = w;
                self.height = h;
                self.coded_height = h;
            }
        }

        // Check visible aperture (e.g. 1920x1080 inside 1920x1088 macroblock-aligned frame)
        let mut area = MFVideoArea::default();
        let area_bytes = std::slice::from_raw_parts_mut(
            &mut area as *mut MFVideoArea as *mut u8,
            std::mem::size_of::<MFVideoArea>(),
        );
        if mt
            .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, area_bytes, None)
            .is_ok()
            && area.Area.cx > 0
            && area.Area.cy > 0
        {
            self.width = area.Area.cx as u32;
            self.height = area.Area.cy as u32;
        }

        if let Ok(s) = mt.GetUINT32(&MF_MT_DEFAULT_STRIDE) {
            let signed = s as i32;
            self.stride = signed.unsigned_abs().max(self.width);
        } else {
            self.stride = self.width;
        }

        debug!(
            "H.264 MFT output format: {}x{} (coded_h={}, stride={})",
            self.width, self.height, self.coded_height, self.stride
        );
    }

    pub fn flush(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }

    /// Feed one Annex-B H.264 access unit and collect any decoded NV12 frames.
    pub fn decode(&mut self, annexb: &[u8]) -> Result<Vec<Nv12Frame>> {
        if annexb.is_empty() {
            return Ok(Vec::new());
        }

        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

            let sample: IMFSample = MFCreateSample()?;
            let buf: IMFMediaBuffer = MFCreateMemoryBuffer(annexb.len() as u32)?;
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(annexb.as_ptr(), ptr, annexb.len());
            buf.Unlock()?;
            buf.SetCurrentLength(annexb.len() as u32)?;
            sample.AddBuffer(&buf)?;

            let mut frames = Vec::new();
            let hr_in = self.mft.ProcessInput(0, &sample, 0);
            if let Err(e) = hr_in {
                if e.code() == MF_E_NOTACCEPTING {
                    self.drain_output(&mut frames)?;
                    let _ = self.mft.ProcessInput(0, &sample, 0);
                } else {
                    return Err(anyhow!("ProcessInput failed: {e}"));
                }
            }

            self.drain_output(&mut frames)?;
            Ok(frames)
        }
    }

    unsafe fn drain_output(&mut self, frames: &mut Vec<Nv12Frame>) -> Result<()> {
        for _ in 0..16 {
            let mut out_sample_holder: Option<IMFSample> = None;
            if !self.provides_samples {
                let s: IMFSample = MFCreateSample()?;
                let need_size = self
                    .output_buf_size
                    .max(self.stride.max(1920) * self.coded_height.max(1088) * 3 / 2);
                let b: IMFMediaBuffer = MFCreateMemoryBuffer(need_size)?;
                s.AddBuffer(&b)?;
                out_sample_holder = Some(s);
            }

            let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(out_sample_holder.clone()),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];
            let mut status: u32 = 0;
            let res = self.mft.ProcessOutput(0, &mut out_buf, &mut status);

            // Take ownership back from ManuallyDrop so COM refs are always released cleanly
            let got_sample = std::mem::ManuallyDrop::take(&mut out_buf[0].pSample);
            let _events = std::mem::ManuallyDrop::take(&mut out_buf[0].pEvents);

            match res {
                Ok(()) => {
                    if let Some(sample) = got_sample {
                        if let Ok(frame) = self.extract_nv12(&sample) {
                            frames.push(frame);
                        }
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    break;
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.configure_nv12_output()?;
                    continue;
                }
                Err(e) => {
                    return Err(anyhow!("ProcessOutput failed: {e}"));
                }
            }
        }
        Ok(())
    }

    unsafe fn extract_nv12(&self, sample: &IMFSample) -> Result<Nv12Frame> {
        let buf: IMFMediaBuffer = sample.ConvertToContiguousBuffer()?;
        let w = self.width;
        let h = self.height;
        if w == 0 || h == 0 {
            return Err(anyhow!("Empty output dimensions"));
        }

        // Prefer IMF2DBuffer::Lock2D if supported to read exact surface pitch
        if let Ok(buf2d) = buf.cast::<IMF2DBuffer>() {
            let mut scan0 = std::ptr::null_mut();
            let mut pitch: i32 = 0;
            if buf2d.Lock2D(&mut scan0, &mut pitch).is_ok() && pitch > 0 && !scan0.is_null() {
                let stride = pitch as u32;
                let contig_len = buf2d.GetContiguousLength().unwrap_or(stride * self.coded_height * 3 / 2);
                let y_rows = ((contig_len as u64 * 2) / (3 * stride as u64)).max(h as u64) as u32;
                let total = (stride * y_rows * 3 / 2) as usize;
                let mut data = vec![0u8; total];
                std::ptr::copy_nonoverlapping(scan0, data.as_mut_ptr(), total);
                let _ = buf2d.Unlock2D();
                return Ok(Nv12Frame {
                    width: w,
                    height: h,
                    stride,
                    y_rows,
                    data,
                });
            }
        }

        let mut ptr = std::ptr::null_mut();
        let mut cur_len: u32 = 0;
        buf.Lock(&mut ptr, None, Some(&mut cur_len))?;
        let stride = self.stride.max(w);
        let slice = std::slice::from_raw_parts(ptr, cur_len as usize);
        let y_rows = if stride > 0 {
            ((cur_len as u64 * 2) / (3 * stride as u64)).max(h as u64) as u32
        } else {
            h
        };
        let need = ((stride as usize) * (y_rows as usize) * 3 / 2).min(slice.len());
        let data = slice[..need].to_vec();
        buf.Unlock()?;

        let _ = (E_NOTIMPL, S_OK, GUID::zeroed());

        Ok(Nv12Frame {
            width: w,
            height: h,
            stride,
            y_rows,
            data,
        })
    }
}
