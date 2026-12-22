//! Direct native Win32 UnityCapture Shared Memory virtual camera worker (zero pyvirtualcam / zero OBS).

use crate::processing::{encode_preview_jpeg_from_bottom_up_rgba, render_status_card_rgba_bottom_up};
use crate::state::AppState;
use crate::winutil::find_registered_unity_capture_device;
use std::ffi::{CString, OsStr};
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tracing::{info, warn};
use windows::core::{PCSTR, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Memory::{
    MapViewOfFile, OpenFileMappingA, UnmapViewOfFile, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS,
};
use windows::Win32::System::Threading::{
    CreateEventA, OpenEventA, OpenMutexW, ReleaseMutex, SetEvent, WaitForSingleObject,
    EVENT_MODIFY_STATE, INFINITE,
};

const SYNCHRONIZE: u32 = 0x0010_0000;

#[repr(C)]
struct SharedMemHeader {
    max_size: u32,
    width: i32,
    height: i32,
    stride: i32,
    format: i32,     // 0 = FORMAT_UINT8 (RGBA bottom-up)
    resizemode: i32, // 1 = RESIZEMODE_LINEAR
    mirrormode: i32, // 0 = MIRRORMODE_DISABLED
    timeout: i32,
}

struct UnityCaptureSender {
    cap_num: i32,
    mutex: Option<HANDLE>,
    want_event: Option<HANDLE>,
    sent_event: Option<HANDLE>,
    shared_file: Option<HANDLE>,
    mapped: Option<MEMORY_MAPPED_VIEW_ADDRESS>,
}

unsafe impl Send for UnityCaptureSender {}

impl UnityCaptureSender {
    fn new(cap_num: i32) -> Self {
        Self {
            cap_num,
            mutex: None,
            want_event: None,
            sent_event: None,
            shared_file: None,
            mapped: None,
        }
    }

    fn make_name(base: &str, cap_num: i32) -> CString {
        if cap_num == 0 {
            CString::new(base).unwrap()
        } else {
            let suffix = (b'0' + (cap_num as u8)) as char;
            CString::new(format!("{base}{suffix}")).unwrap()
        }
    }

    fn try_open(&mut self) -> bool {
        if self.mapped.is_some() {
            return true;
        }
        unsafe {
            let name_mutx = Self::make_name("UnityCapture_Mutx", self.cap_num);
            let name_want = Self::make_name("UnityCapture_Want", self.cap_num);
            let name_sent = Self::make_name("UnityCapture_Sent", self.cap_num);
            let name_data = Self::make_name("UnityCapture_Data", self.cap_num);

            if self.mutex.is_none() {
                let mutx_wide: Vec<u16> = OsStr::new(name_mutx.to_str().unwrap_or("UnityCapture_Mutx"))
                    .encode_wide()
                    .chain(std::iter::once(0))
                    .collect();
                match OpenMutexW(
                    windows::Win32::System::Threading::SYNCHRONIZATION_ACCESS_RIGHTS(SYNCHRONIZE),
                    false,
                    PCWSTR(mutx_wide.as_ptr()),
                ) {
                    Ok(h) if !h.is_invalid() => self.mutex = Some(h),
                    _ => return false, // No DirectShow receiver (Zoom/Chrome/etc.) has opened the camera yet
                }
            }

            let mutex = self.mutex.unwrap();
            let _ = WaitForSingleObject(mutex, INFINITE);

            let ok = (|| -> bool {
                if self.want_event.is_none() {
                    match CreateEventA(None, false, false, PCSTR(name_want.as_ptr() as *const u8)) {
                        Ok(h) if !h.is_invalid() => self.want_event = Some(h),
                        _ => return false,
                    }
                }
                if self.sent_event.is_none() {
                    match OpenEventA(
                        EVENT_MODIFY_STATE,
                        false,
                        PCSTR(name_sent.as_ptr() as *const u8),
                    ) {
                        Ok(h) if !h.is_invalid() => self.sent_event = Some(h),
                        _ => return false,
                    }
                }
                if self.shared_file.is_none() {
                    match OpenFileMappingA(
                        FILE_MAP_WRITE.0,
                        false,
                        PCSTR(name_data.as_ptr() as *const u8),
                    ) {
                        Ok(h) if !h.is_invalid() => self.shared_file = Some(h),
                        _ => return false,
                    }
                }
                let view = MapViewOfFile(self.shared_file.unwrap(), FILE_MAP_WRITE, 0, 0, 0);
                if view.Value.is_null() {
                    return false;
                }
                self.mapped = Some(view);
                true
            })();

            let _ = ReleaseMutex(mutex);
            ok
        }
    }

    fn send_rgba_bottom_up(&mut self, width: u32, height: u32, rgba: &[u8]) {
        if !self.try_open() {
            return;
        }
        let Some(view) = self.mapped else { return };
        let Some(mutex) = self.mutex else { return };
        let Some(sent_ev) = self.sent_event else { return };
        let Some(want_ev) = self.want_event else { return };

        let data_size = (width * height * 4) as usize;
        if rgba.len() < data_size {
            return;
        }

        unsafe {
            let hdr = view.Value as *mut SharedMemHeader;
            if ((*hdr).max_size as usize) < data_size {
                return;
            }

            let _ = WaitForSingleObject(mutex, INFINITE);
            (*hdr).width = width as i32;
            (*hdr).height = height as i32;
            (*hdr).stride = width as i32;
            (*hdr).format = 0; // FORMAT_UINT8 (RGBA)
            (*hdr).resizemode = 1; // RESIZEMODE_LINEAR
            (*hdr).mirrormode = 0; // MIRRORMODE_DISABLED
            (*hdr).timeout = i32::MAX - 200;

            let dst = (view.Value as *mut u8).add(std::mem::size_of::<SharedMemHeader>());
            std::ptr::copy_nonoverlapping(rgba.as_ptr(), dst, data_size);
            let _ = ReleaseMutex(mutex);

            let _ = SetEvent(sent_ev);
            let _ = WaitForSingleObject(want_ev, 0) == WAIT_OBJECT_0;
        }
    }
}

impl Drop for UnityCaptureSender {
    fn drop(&mut self) {
        unsafe {
            if let Some(v) = self.mapped.take() {
                let _ = UnmapViewOfFile(v);
            }
            for h in [
                self.shared_file.take(),
                self.sent_event.take(),
                self.want_event.take(),
                self.mutex.take(),
            ]
            .into_iter()
            .flatten()
            {
                let _ = CloseHandle(h);
            }
        }
    }
}

struct LiveSlot {
    frame: Option<Arc<Vec<u8>>>,
    width: u32,
    height: u32,
    seq: u64,
    last_ts: Option<Instant>,
    frozen: Option<Arc<Vec<u8>>>,
    was_frozen: bool,
}

struct PreviewSrcSlot {
    frame: Option<(Arc<Vec<u8>>, u32, u32)>,
    seq: u64,
}

struct PreviewOutSlot {
    watchers: usize,
    jpeg: Option<Arc<Vec<u8>>>,
    seq: u64,
}

pub struct VirtualCameraWorker {
    state: Arc<AppState>,
    enable_output: bool,
    stop: Arc<AtomicBool>,
    reopen: Arc<AtomicBool>,
    live: Arc<(Mutex<LiveSlot>, Condvar)>,
    preview_src: Arc<(Mutex<PreviewSrcSlot>, Condvar)>,
    preview_out: Arc<(Mutex<PreviewOutSlot>, Condvar)>,
    buf_pool: Arc<Mutex<Vec<Vec<u8>>>>,
    worker_handle: Mutex<Option<JoinHandle<()>>>,
    preview_handle: Mutex<Option<JoinHandle<()>>>,
}

impl VirtualCameraWorker {
    pub fn new(state: Arc<AppState>, enable_output: bool) -> Self {
        Self {
            state,
            enable_output,
            stop: Arc::new(AtomicBool::new(false)),
            reopen: Arc::new(AtomicBool::new(false)),
            live: Arc::new((
                Mutex::new(LiveSlot {
                    frame: None,
                    width: 0,
                    height: 0,
                    seq: 0,
                    last_ts: None,
                    frozen: None,
                    was_frozen: false,
                }),
                Condvar::new(),
            )),
            preview_src: Arc::new((
                Mutex::new(PreviewSrcSlot { frame: None, seq: 0 }),
                Condvar::new(),
            )),
            preview_out: Arc::new((
                Mutex::new(PreviewOutSlot {
                    watchers: 0,
                    jpeg: None,
                    seq: 0,
                }),
                Condvar::new(),
            )),
            buf_pool: Arc::new(Mutex::new(Vec::with_capacity(4))),
            worker_handle: Mutex::new(None),
            preview_handle: Mutex::new(None),
        }
    }

    /// Borrow a reusable RGBA frame buffer to avoid allocating 8.3 MB on every frame.
    pub fn acquire_buffer(&self, size: usize) -> Vec<u8> {
        let mut pool = self.buf_pool.lock().unwrap();
        while let Some(mut v) = pool.pop() {
            if v.capacity() >= size {
                v.resize(size, 255);
                return v;
            }
        }
        vec![255u8; size]
    }

    fn recycle_arc(pool: &Arc<Mutex<Vec<Vec<u8>>>>, arc: Arc<Vec<u8>>) {
        if let Ok(buf) = Arc::try_unwrap(arc) {
            if let Ok(mut p) = pool.lock() {
                if p.len() < 4 {
                    p.push(buf);
                }
            }
        }
    }

    pub fn start(&self) {
        self.stop.store(false, Ordering::SeqCst);

        let state = self.state.clone();
        let enable_output = self.enable_output;
        let stop = self.stop.clone();
        let reopen = self.reopen.clone();
        let live = self.live.clone();
        let preview_src = self.preview_src.clone();
        let preview_out = self.preview_out.clone();
        let buf_pool1 = self.buf_pool.clone();

        let h1 = thread::Builder::new()
            .name("vcam-worker".into())
            .spawn(move || {
                Self::vcam_loop(
                    state,
                    enable_output,
                    stop,
                    reopen,
                    live,
                    preview_src,
                    preview_out,
                    buf_pool1,
                );
            })
            .expect("spawn vcam-worker");
        *self.worker_handle.lock().unwrap() = Some(h1);

        let stop2 = self.stop.clone();
        let preview_src2 = self.preview_src.clone();
        let preview_out2 = self.preview_out.clone();
        let buf_pool2 = self.buf_pool.clone();
        let h2 = thread::Builder::new()
            .name("preview-encoder".into())
            .spawn(move || {
                Self::preview_loop(stop2, preview_src2, preview_out2, buf_pool2);
            })
            .expect("spawn preview-encoder");
        *self.preview_handle.lock().unwrap() = Some(h2);
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.reopen.store(true, Ordering::SeqCst);
        self.live.1.notify_all();
        self.preview_src.1.notify_all();
        self.preview_out.1.notify_all();

        if let Some(h) = self.worker_handle.lock().unwrap().take() {
            let _ = h.join();
        }
        if let Some(h) = self.preview_handle.lock().unwrap().take() {
            let _ = h.join();
        }
    }

    pub fn request_reopen(&self) {
        self.reopen.store(true, Ordering::SeqCst);
        self.live.1.notify_all();
    }

    pub fn submit_frame(&self, width: u32, height: u32, rgba_bottom_up: Vec<u8>) {
        let prev = {
            let (lock, cv) = &*self.live;
            let mut slot = lock.lock().unwrap();
            let old = slot.frame.replace(Arc::new(rgba_bottom_up));
            slot.width = width;
            slot.height = height;
            slot.last_ts = Some(Instant::now());
            slot.seq = slot.seq.wrapping_add(1);
            cv.notify_one();
            old
        };
        if let Some(old_arc) = prev {
            Self::recycle_arc(&self.buf_pool, old_arc);
        }
    }

    pub fn clear_live_frame(&self) {
        let (lock, cv) = &*self.live;
        let mut slot = lock.lock().unwrap();
        slot.frame = None;
        slot.frozen = None;
        slot.was_frozen = false;
        slot.last_ts = None;
        cv.notify_one();
    }

    pub fn register_preview_watcher(&self) {
        let mut g = self.preview_out.0.lock().unwrap();
        g.watchers += 1;
    }

    pub fn unregister_preview_watcher(&self) {
        let mut g = self.preview_out.0.lock().unwrap();
        g.watchers = g.watchers.saturating_sub(1);
    }

    pub fn wake_preview_watchers(&self) {
        self.preview_out.1.notify_all();
    }

    pub fn wait_next_preview_jpeg(&self, last_seq: u64, timeout: Duration) -> (Option<Arc<Vec<u8>>>, u64) {
        let (lock, cv) = &*self.preview_out;
        let mut g = lock.lock().unwrap();
        if g.seq == last_seq && !self.stop.load(Ordering::Relaxed) {
            let (guard, _) = cv.wait_timeout(g, timeout).unwrap();
            g = guard;
        }
        (g.jpeg.clone(), g.seq)
    }

    fn preview_loop(
        stop: Arc<AtomicBool>,
        src: Arc<(Mutex<PreviewSrcSlot>, Condvar)>,
        out: Arc<(Mutex<PreviewOutSlot>, Condvar)>,
        buf_pool: Arc<Mutex<Vec<Vec<u8>>>>,
    ) {
        let mut last_src_seq = u64::MAX;
        let mut last_encode = Instant::now() - Duration::from_secs(1);

        while !stop.load(Ordering::Relaxed) {
            let item = {
                let (lock, cv) = &*src;
                let mut g = lock.lock().unwrap();
                if g.seq == last_src_seq {
                    let (guard, _) = cv.wait_timeout(g, Duration::from_millis(400)).unwrap();
                    g = guard;
                }
                if stop.load(Ordering::Relaxed) || g.seq == last_src_seq {
                    continue;
                }
                last_src_seq = g.seq;
                g.frame.take()
            };

            let watchers = out.0.lock().unwrap().watchers;
            if watchers == 0 {
                if let Some((rgba, _, _)) = item {
                    Self::recycle_arc(&buf_pool, rgba);
                }
                continue;
            }
            if last_encode.elapsed() < Duration::from_millis(38) {
                if let Some((rgba, _, _)) = item {
                    Self::recycle_arc(&buf_pool, rgba);
                }
                continue;
            }

            if let Some((rgba, w, h)) = item {
                if let Some(jpeg) = encode_preview_jpeg_from_bottom_up_rgba(&rgba, w, h, 960, 82) {
                    last_encode = Instant::now();
                    let (lock, cv) = &*out;
                    let mut g = lock.lock().unwrap();
                    g.jpeg = Some(Arc::new(jpeg));
                    g.seq = g.seq.wrapping_add(1);
                    cv.notify_all();
                }
                Self::recycle_arc(&buf_pool, rgba);
            }
        }
    }

    fn vcam_loop(
        state: Arc<AppState>,
        enable_output: bool,
        stop: Arc<AtomicBool>,
        reopen: Arc<AtomicBool>,
        live: Arc<(Mutex<LiveSlot>, Condvar)>,
        preview_src: Arc<(Mutex<PreviewSrcSlot>, Condvar)>,
        preview_out: Arc<(Mutex<PreviewOutSlot>, Condvar)>,
        buf_pool: Arc<Mutex<Vec<Vec<u8>>>>,
    ) {
        while !stop.load(Ordering::Relaxed) {
            reopen.store(false, Ordering::SeqCst);
            let s = state.get_settings();
            let (width, height, fps) = (s.out_width, s.out_height, s.out_fps);

            let mut sender = if !enable_output {
                state.set_vcam_status("disabled", "disabled", "none", "");
                None
            } else {
                match find_registered_unity_capture_device() {
                    Some((cap_num, name)) => {
                        state.set_vcam_status("active", &name, "unitycapture", "");
                        info!(
                            "Virtual camera ready: {} (UnityCapture #{}, {}x{} @ {}fps)",
                            name, cap_num, width, height, fps
                        );
                        Some(UnityCaptureSender::new(cap_num))
                    }
                    None => {
                        state.set_vcam_status(
                            "driver_missing",
                            "",
                            "",
                            "UnityCapture driver not registered",
                        );
                        warn!("UnityCapture virtual camera driver not registered yet.");
                        None
                    }
                }
            };

            let standby_card = Arc::new(render_status_card_rgba_bottom_up(width, height, [56, 189, 248]));
            let paused_card = Arc::new(render_status_card_rgba_bottom_up(width, height, [251, 191, 36]));
            let idle_wait = Duration::from_millis(66); // Only re-send standby/frozen at ~15fps; live frames wake immediately!

            let mut last_seq = u64::MAX;
            let mut fps_count = 0u32;
            let mut fps_win = Instant::now();

            while !stop.load(Ordering::Relaxed) && !reopen.load(Ordering::Relaxed) {
                let settings = state.get_settings();
                let frame_arc = {
                    let (lock, cv) = &*live;
                    let mut g = lock.lock().unwrap();
                    if g.seq == last_seq && !stop.load(Ordering::Relaxed) && !reopen.load(Ordering::Relaxed) {
                        let (guard, _) = cv.wait_timeout(g, idle_wait).unwrap();
                        g = guard;
                    }
                    last_seq = g.seq;

                    if settings.paused {
                        paused_card.clone()
                    } else {
                        let fresh = g.frame.is_some()
                            && g.last_ts
                                .map(|t| t.elapsed() < Duration::from_millis(3500))
                                .unwrap_or(false);

                        if settings.frozen {
                            if !g.was_frozen {
                                g.frozen = g.frame.clone();
                                g.was_frozen = true;
                            }
                            if let Some(ref fr) = g.frozen {
                                if fr.len() == (width * height * 4) as usize {
                                    fr.clone()
                                } else {
                                    standby_card.clone()
                                }
                            } else {
                                standby_card.clone()
                            }
                        } else {
                            g.was_frozen = false;
                            g.frozen = None;
                            if fresh && g.width == width && g.height == height {
                                g.frame.clone().unwrap_or_else(|| standby_card.clone())
                            } else {
                                standby_card.clone()
                            }
                        }
                    }
                };

                if stop.load(Ordering::Relaxed) || reopen.load(Ordering::Relaxed) {
                    break;
                }

                if let Some(ref mut uc) = sender {
                    uc.send_rgba_bottom_up(width, height, &frame_arc);
                }

                // Hand off to decoupled preview encoder only when someone watches the dashboard
                if preview_out.0.lock().unwrap().watchers > 0 {
                    let old_prev = {
                        let (plock, pcv) = &*preview_src;
                        let mut pg = plock.lock().unwrap();
                        let old = pg.frame.replace((frame_arc, width, height));
                        pg.seq = pg.seq.wrapping_add(1);
                        pcv.notify_one();
                        old
                    };
                    if let Some((old_arc, _, _)) = old_prev {
                        Self::recycle_arc(&buf_pool, old_arc);
                    }
                } else {
                    Self::recycle_arc(&buf_pool, frame_arc);
                }

                fps_count += 1;
                let elapsed = fps_win.elapsed().as_secs_f32();
                if elapsed >= 1.0 {
                    state.set_vcam_fps(fps_count as f32 / elapsed);
                    fps_count = 0;
                    fps_win = Instant::now();
                }
            }
            state.set_vcam_fps(0.0);
        }
    }
}
