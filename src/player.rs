//! Standalone on-device HLS H.264 + AAC video & audio player for VioletOS.
//! Features:
//! - Static ARMv7 NEON libavformat/libavcodec/libswscale/libswresample
//! - Background segment prefetcher (zero stalls between 4s HLS segments)
//! - Fast LUT-based video blit (zero divisions in pixel loop)
//! - Continuous A/V clock pacing + instant seek cancellation
use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering::Relaxed};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use violet::{Canvas, Rect};

use crate::api::{BingeAPI, Media, PlaybackTicket, Server};
use crate::hls::{self, MediaPlaylist};
use crate::net;

const VIOLET_AUDIO_NONBLOCK: i32 = 0o4000;

#[repr(C)]
struct FfSegment {
    _priv: [u8; 0],
}

extern "C" {
    fn ff_init_once();
    fn ff_open_mem(
        data: *const u8,
        size: usize,
        want_video: libc::c_int,
        want_audio: libc::c_int,
        max_w: libc::c_int,
        max_h: libc::c_int,
    ) -> *mut FfSegment;
    fn ff_set_skip_nonref(s: *mut FfSegment, enable: libc::c_int);
    fn ff_next(
        s: *mut FfSegment,
        out_ptr: *mut *const u8,
        out_len: *mut libc::c_int,
        out_w: *mut libc::c_int,
        out_h: *mut libc::c_int,
        out_pts_ms: *mut i64,
    ) -> libc::c_int;
    fn ff_next_ex(
        s: *mut FfSegment,
        out_ptr: *mut *const u8,
        out_len: *mut libc::c_int,
        out_w: *mut libc::c_int,
        out_h: *mut libc::c_int,
        out_pts_ms: *mut i64,
        skip_video_convert: libc::c_int,
    ) -> libc::c_int;
    fn ff_close(s: *mut FfSegment);
}

#[derive(Clone)]
pub struct VideoFrame {
    pub w: usize,
    pub h: usize,
    pub px: Arc<Vec<u32>>,
}

#[derive(Clone)]
pub struct PlaybackRequest {
    pub media: Media,
    pub path: String,
    pub label: String,
    pub start_secs: u32,
}

pub struct PlayerState {
    pub status: String,
    pub error: Option<String>,
    pub servers: Vec<Server>,
    pub selected_server: usize,
    pub quality_label: String,
    pub frame: Option<VideoFrame>,
    pub frame_seq: u64,
}

pub struct VideoPlayer {
    pub request: PlaybackRequest,
    pub state: Arc<Mutex<PlayerState>>,
    pub paused: Arc<AtomicBool>,
    pub audio_boost: Arc<AtomicBool>,
    pub position_ms: Arc<AtomicU32>,
    pub duration_ms: Arc<AtomicU32>,
    seek_target_ms: Arc<AtomicI64>,
    server_switch: Arc<AtomicI64>,
    stop: Arc<AtomicBool>,
}

impl VideoPlayer {
    pub fn start(
        request: PlaybackRequest,
        api: BingeAPI,
        audio_boost: bool,
        frame_wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        unsafe { ff_init_once() };
        let state = Arc::new(Mutex::new(PlayerState {
            status: "Connecting to streaming servers…".to_string(),
            error: None,
            servers: Vec::new(),
            selected_server: 0,
            quality_label: String::new(),
            frame: None,
            frame_seq: 0,
        }));
        let paused = Arc::new(AtomicBool::new(false));
        let boost = Arc::new(AtomicBool::new(audio_boost));
        let position_ms = Arc::new(AtomicU32::new(request.start_secs * 1000));
        let duration_ms = Arc::new(AtomicU32::new(0));
        let seek_target_ms = Arc::new(AtomicI64::new(-1));
        let server_switch = Arc::new(AtomicI64::new(-1));
        let stop = Arc::new(AtomicBool::new(false));

        let (p_req, p_state, p_paused, p_boost, p_pos, p_dur, p_seek, p_sw, p_stop) = (
            request.clone(),
            state.clone(),
            paused.clone(),
            boost.clone(),
            position_ms.clone(),
            duration_ms.clone(),
            seek_target_ms.clone(),
            server_switch.clone(),
            stop.clone(),
        );

        thread::spawn(move || {
            run_player(
                p_req, api, p_state, p_paused, p_boost, p_pos, p_dur, p_seek, p_sw, p_stop,
                frame_wake,
            );
        });

        Self {
            request,
            state,
            paused,
            audio_boost: boost,
            position_ms,
            duration_ms,
            seek_target_ms,
            server_switch,
            stop,
        }
    }

    pub fn toggle_pause(&self) {
        let cur = self.paused.load(Relaxed);
        self.paused.store(!cur, Relaxed);
    }

    pub fn seek_by(&self, delta_ms: i64) {
        let cur = self.position_ms.load(Relaxed) as i64;
        let dur = self.duration_ms.load(Relaxed) as i64;
        let target = (cur + delta_ms).clamp(0, (dur - 2000).max(0));
        self.position_ms.store(target as u32, Relaxed);
        self.seek_target_ms.store(target, Relaxed);
    }

    pub fn seek_to(&self, target_ms: u32) {
        let dur = self.duration_ms.load(Relaxed);
        let t = target_ms.min(dur.saturating_sub(2000));
        self.position_ms.store(t, Relaxed);
        self.seek_target_ms.store(t as i64, Relaxed);
    }

    pub fn select_server(&self, idx: usize) {
        self.server_switch.store(idx as i64, Relaxed);
    }

    pub fn stop(&self) {
        self.stop.store(true, Relaxed);
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn set_status(state: &Arc<Mutex<PlayerState>>, msg: &str) {
    let mut s = state.lock().unwrap();
    s.status = msg.to_string();
    s.error = None;
}

fn set_error(state: &Arc<Mutex<PlayerState>>, msg: &str) {
    let mut s = state.lock().unwrap();
    s.status.clear();
    s.error = Some(msg.to_string());
}

struct AvClock {
    wall0: Option<Instant>,
    media0_ms: u64,
}

impl AvClock {
    fn new() -> Self {
        Self {
            wall0: None,
            media0_ms: 0,
        }
    }
    fn reset(&mut self) {
        self.wall0 = None;
        self.media0_ms = 0;
    }
    fn advance_pause(&mut self, dur: Duration) {
        if let Some(w) = &mut self.wall0 {
            *w += dur;
        }
    }
    /// Current playback clock position in stream media milliseconds.
    fn now_media_ms(&self) -> Option<u64> {
        let w = self.wall0?;
        Some(self.media0_ms.saturating_add(w.elapsed().as_millis() as u64))
    }
    fn anchor(&mut self, media_ms: u64) {
        self.wall0 = Some(Instant::now());
        self.media0_ms = media_ms;
    }
}

struct DecodedFrame {
    media_ms: u64,
    frame: Option<VideoFrame>,
}

fn spawn_decode_session(
    hls_video: MediaPlaylist,
    hls_audio: Option<MediaPlaylist>,
    v_init: Option<Arc<Vec<u8>>>,
    a_init: Option<Arc<Vec<u8>>>,
    start_seg_idx: usize,
    referer: String,
    cancel: Arc<AtomicBool>,
    free_px: Arc<Mutex<Vec<Vec<u32>>>>,
    tx: SyncSender<DecodedFrame>,
    audio_tx: SyncSender<(u64, Vec<u8>)>,
) -> thread::JoinHandle<bool> {
    thread::spawn(move || {
        // Single sequential prefetcher thread with 3-segment lookahead buffer (~12-18s).
        // Uses AT MOST 1 TCP socket at a time so VioletOS's global socket pool
        // never hits EMFILE (os error 24) and the Mac Agent relay stays healthy.
        let (fetch_tx, fetch_rx) = mpsc::sync_channel::<FetchedSeg>(3);
        let f_video = hls_video.clone();
        let f_audio = hls_audio;
        let f_cancel = cancel.clone();
        let fetch_handle = thread::spawn(move || {
            let mut idx = start_seg_idx;
            let mut last_audio: Option<(usize, Vec<u8>)> = None;
            while idx < f_video.segments.len() && !f_cancel.load(Relaxed) {
                let seg = &f_video.segments[idx];
                let v_buf = fetch_bytes(&seg.url, &referer).map(|v_bytes| match v_init.as_deref() {
                    Some(init) => {
                        let mut m = Vec::with_capacity(init.len() + v_bytes.len());
                        m.extend_from_slice(init);
                        m.extend_from_slice(&v_bytes);
                        m
                    }
                    None => v_bytes,
                });
                if f_cancel.load(Relaxed) {
                    break;
                }
                let mut has_split_audio = false;
                let mut a_idx = None;
                let mut a_pcm = Vec::new();
                if let Some(ap) = f_audio.as_ref() {
                    let v_start = seg.start_ms;
                    let v_end = seg.start_ms.saturating_add(seg.duration_ms);
                    let mut ai = find_segment(ap, v_start);
                    a_idx = Some(ai);
                    // Span ALL audio segments overlapping [v_start, v_end) and cache the last
                    // decoded audio segment so boundaries never drop 1-3s of audio!
                    while ai < ap.segments.len() && !f_cancel.load(Relaxed) {
                        let aseg = &ap.segments[ai];
                        let a_start = aseg.start_ms;
                        let a_end = aseg.start_ms.saturating_add(aseg.duration_ms);
                        if a_start >= v_end {
                            break;
                        }
                        if a_end > v_start {
                            let cached_hit = last_audio.as_ref().map(|(ci, _)| *ci == ai).unwrap_or(false);
                            if !cached_hit {
                                if let Ok(ab) = fetch_bytes(&aseg.url, &referer) {
                                    let a_buf = match a_init.as_deref() {
                                        Some(init) => {
                                            let mut m = Vec::with_capacity(init.len() + ab.len());
                                            m.extend_from_slice(init);
                                            m.extend_from_slice(&ab);
                                            m
                                        }
                                        None => ab,
                                    };
                                    last_audio = Some((ai, decode_audio_only(&a_buf)));
                                }
                            }
                            if let Some((ci, ref full_pcm)) = last_audio {
                                if ci == ai {
                                    let ov_start = v_start.max(a_start);
                                    let ov_end = v_end.min(a_end);
                                    let start_byte = ((ov_start.saturating_sub(a_start) as usize) * 192) & !3;
                                    let len_bytes = ((ov_end.saturating_sub(ov_start) as usize) * 192) & !3;
                                    if start_byte < full_pcm.len() && len_bytes > 0 {
                                        let end_byte = (start_byte + len_bytes).min(full_pcm.len());
                                        a_pcm.extend_from_slice(&full_pcm[start_byte..end_byte]);
                                    }
                                    has_split_audio = true;
                                }
                            }
                        }
                        ai += 1;
                    }
                }
                if fetch_tx
                    .send(FetchedSeg {
                        idx,
                        v_buf,
                        has_split_audio,
                        a_idx,
                        a_pcm,
                    })
                    .is_err()
                {
                    break;
                }
                idx += 1;
            }
        });

        let mut played_any = false;
        while !cancel.load(Relaxed) {
            let fetched = match fetch_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(f) => f,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            let _ = fetched.a_idx;
            let v_buf = match fetched.v_buf {
                Ok(b) => b,
                Err(_) => {
                    if !played_any {
                        drop(fetch_rx);
                        let _ = fetch_handle.join();
                        return false;
                    }
                    continue;
                }
            };

            let seg = &hls_video.segments[fetched.idx];
            let ok = decode_segment_into_queue(
                &v_buf,
                !fetched.has_split_audio,
                &fetched.a_pcm,
                seg.start_ms,
                seg.duration_ms,
                &cancel,
                &free_px,
                &tx,
                &audio_tx,
            );
            if ok {
                played_any = true;
            } else if !played_any {
                drop(fetch_rx);
                let _ = fetch_handle.join();
                return false;
            }
        }
        drop(fetch_rx);
        let _ = fetch_handle.join();
        played_any
    })
}

fn decode_segment_into_queue(
    v_buf: &[u8],
    decode_muxed_audio: bool,
    split_pcm: &[u8],
    seg_start_ms: u32,
    seg_dur_ms: u32,
    cancel: &Arc<AtomicBool>,
    free_px: &Arc<Mutex<Vec<Vec<u32>>>>,
    tx: &SyncSender<DecodedFrame>,
    audio_tx: &SyncSender<(u64, Vec<u8>)>,
) -> bool {
    #[cfg(target_arch = "aarch64")]
    let (dec_w, dec_h) = (854, 480);
    #[cfg(not(target_arch = "aarch64"))]
    let (dec_w, dec_h) = (480, 270);
    let seg = unsafe {
        ff_open_mem(
            v_buf.as_ptr(),
            v_buf.len(),
            1,
            if decode_muxed_audio { 1 } else { 0 },
            dec_w,
            dec_h,
        )
    };
    if seg.is_null() {
        return false;
    }

    let mut split_off: usize = 0;
    let mut first_v_pts: Option<i64> = None;
    let mut last_v_pts: i64 = 0;
    let mut got_video = false;

    let mut ptr: *const u8 = std::ptr::null();
    let mut len: libc::c_int = 0;
    let mut w: libc::c_int = 0;
    let mut h: libc::c_int = 0;
    let mut pts: i64 = 0;

    let mut muxed_audio: VecDeque<(i64, Vec<u8>)> = VecDeque::new();
    let mut pending_audio: Vec<Vec<u8>> = Vec::new();
    let mut last_media_ms: u64 = seg_start_ms as u64;

    loop {
        if cancel.load(Relaxed) {
            break;
        }
        let kind = unsafe { ff_next_ex(seg, &mut ptr, &mut len, &mut w, &mut h, &mut pts, 0) };
        if kind <= 0 {
            break;
        }
        if kind == 2 && !ptr.is_null() && len > 0 {
            let chunk = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
            muxed_audio.push_back((pts, chunk.to_vec()));
        } else if kind == 1 && !ptr.is_null() && w > 0 && h > 0 {
            got_video = true;
            let base = *first_v_pts.get_or_insert(pts);
            last_v_pts = pts;
            let rel_ms = (pts - base).max(0) as u64;
            let media_ms = (seg_start_ms as u64).saturating_add(rel_ms.min(seg_dur_ms as u64));
            last_media_ms = media_ms;

            // Drain only muxed audio chunks whose PTS matches this video frame
            // (prevents 4-thread H.264 pipeline latency from pushing audio ahead of video).
            while let Some(&(a_pts, _)) = muxed_audio.front() {
                if a_pts < base - 100 {
                    // Drop pre-roll audio significantly before the first video frame.
                    muxed_audio.pop_front();
                } else if a_pts <= pts + 40 {
                    if let Some((_, pcm)) = muxed_audio.pop_front() {
                        pending_audio.push(pcm);
                    }
                } else {
                    break;
                }
            }

            // Attach split-track audio chunk for this video frame
            if !split_pcm.is_empty() {
                let target_bytes = (((rel_ms + 30) * 192) as usize) & !3;
                let end = target_bytes.min(split_pcm.len());
                if end > split_off {
                    pending_audio.push(split_pcm[split_off..end].to_vec());
                    split_off = end;
                }
            }

            let count = (w as usize) * (h as usize);
            let mut px = {
                let mut pool = free_px.lock().unwrap();
                match pool.pop() {
                    Some(mut b) => {
                        b.resize(count, 0);
                        b
                    }
                    None => vec![0u32; count],
                }
            };
            unsafe {
                std::ptr::copy_nonoverlapping(ptr as *const u32, px.as_mut_ptr(), count);
            }
            let frame = VideoFrame {
                w: w as usize,
                h: h as usize,
                px: Arc::new(px),
            };
            // Push PTS-aligned audio to the dedicated audio writer IMMEDIATELY so
            // VioletOS's 341 ms PCM ring fills in parallel with the 8-frame (~333 ms)
            // video queue — keeping speaker playback locked to video presentation!
            for pcm in pending_audio.drain(..) {
                let _ = audio_tx.try_send((media_ms, pcm));
            }
            if tx
                .send(DecodedFrame {
                    media_ms,
                    frame: Some(frame),
                })
                .is_err()
            {
                break;
            }
        }
    }

    // Drain any remaining muxed audio belonging to this segment's tail
    while let Some((a_pts, pcm)) = muxed_audio.pop_front() {
        if !got_video || a_pts <= last_v_pts + 80 {
            pending_audio.push(pcm);
        }
    }
    if !split_pcm.is_empty() && split_off < split_pcm.len() && !cancel.load(Relaxed) {
        pending_audio.push(split_pcm[split_off..].to_vec());
    }
    if !cancel.load(Relaxed) {
        for pcm in pending_audio.drain(..) {
            let _ = audio_tx.try_send((last_media_ms, pcm));
        }
    }

    unsafe { ff_close(seg) };
    got_video
}

struct FetchedSeg {
    idx: usize,
    v_buf: Result<Vec<u8>, String>,
    has_split_audio: bool,
    a_idx: Option<usize>,
    a_pcm: Vec<u8>,
}

fn spawn_prefetch(
    hls_video: &MediaPlaylist,
    hls_audio: Option<&MediaPlaylist>,
    v_init: Option<Arc<Vec<u8>>>,
    a_init: Option<Arc<Vec<u8>>>,
    idx: usize,
    referer: &str,
) -> Option<thread::JoinHandle<FetchedSeg>> {
    let seg = hls_video.segments.get(idx)?;
    let v_url = seg.url.clone();
    let v_start_ms = seg.start_ms;
    let v_dur_ms = seg.duration_ms;
    let a_info = hls_audio.and_then(|ap| {
        let aidx = find_segment(ap, seg.start_ms);
        ap.segments.get(aidx).map(|s| (aidx, s.url.clone(), s.start_ms))
    });
    let a_idx = a_info.as_ref().map(|x| x.0);
    let ref_v = referer.to_string();
    Some(thread::spawn(move || {
        let ref_a = ref_v.clone();
        let a_handle = a_info.map(|(_, u, a_start_ms)| {
            thread::spawn(move || {
                let ab = fetch_bytes(&u, &ref_a).ok()?;
                let a_buf = match a_init.as_deref() {
                    Some(init) => {
                        let mut m = Vec::with_capacity(init.len() + ab.len());
                        m.extend_from_slice(init);
                        m.extend_from_slice(&ab);
                        m
                    }
                    None => ab,
                };
                let full_pcm = decode_audio_only(&a_buf);
                // Slice decoded audio strictly to this video segment's [v_start_ms .. v_start_ms + v_dur_ms]
                // so longer audio segments NEVER replay the same speech across two video segments!
                let offset_ms = v_start_ms.saturating_sub(a_start_ms) as usize;
                let start_byte = (offset_ms * 192) & !3;
                let len_bytes = ((v_dur_ms as usize) * 192) & !3;
                if start_byte >= full_pcm.len() {
                    Some(Vec::new())
                } else {
                    let end_byte = (start_byte + len_bytes).min(full_pcm.len());
                    Some(full_pcm[start_byte..end_byte].to_vec())
                }
            })
        });
        let v_buf = fetch_bytes(&v_url, &ref_v).map(|v_bytes| match v_init.as_deref() {
            Some(init) => {
                let mut m = Vec::with_capacity(init.len() + v_bytes.len());
                m.extend_from_slice(init);
                m.extend_from_slice(&v_bytes);
                m
            }
            None => v_bytes,
        });
        let decoded_audio = a_handle.and_then(|h| h.join().ok().flatten());
        let has_split_audio = decoded_audio.is_some();
        let a_pcm = decoded_audio.unwrap_or_default();
        FetchedSeg {
            idx,
            v_buf,
            has_split_audio,
            a_idx,
            a_pcm,
        }
    }))
}

fn run_player(
    req: PlaybackRequest,
    api: BingeAPI,
    state: Arc<Mutex<PlayerState>>,
    paused: Arc<AtomicBool>,
    audio_boost: Arc<AtomicBool>,
    position_ms: Arc<AtomicU32>,
    duration_ms: Arc<AtomicU32>,
    seek_target_ms: Arc<AtomicI64>,
    server_switch: Arc<AtomicI64>,
    stop: Arc<AtomicBool>,
    frame_wake: Arc<dyn Fn() + Send + Sync>,
) {
    let mut audio_dev = File::options()
        .write(true)
        .custom_flags(VIOLET_AUDIO_NONBLOCK)
        .open("/dev/violet/audio")
        .ok();

    set_status(&state, "Requesting playback ticket…");
    let ticket: PlaybackTicket = match api.ticket(&req.path) {
        Ok(t) => t,
        Err(e) => {
            set_error(&state, &e);
            return;
        }
    };
    if stop.load(Relaxed) {
        return;
    }

    set_status(&state, "Loading streaming servers…");
    let servers = match api.servers(&ticket) {
        Ok(s) => s,
        Err(e) => {
            set_error(&state, &e);
            return;
        }
    };
    {
        let mut st = state.lock().unwrap();
        st.servers = servers.clone();
    }

    let referer = format!("{}/", api.base_url);
    let mut srv_idx: usize = 0;
    let mut start_ms: u32 = req.start_secs * 1000;

    'server_loop: while !stop.load(Relaxed) {
        if srv_idx >= servers.len() {
            set_error(
                &state,
                "All streaming servers failed for this title. Tap Servers to retry one.",
            );
            while !stop.load(Relaxed) {
                let sw = server_switch.swap(-1, Relaxed);
                if sw >= 0 && (sw as usize) < servers.len() {
                    srv_idx = sw as usize;
                    continue 'server_loop;
                }
                thread::sleep(Duration::from_millis(60));
            }
            return;
        }

        let srv = &servers[srv_idx];
        {
            let mut st = state.lock().unwrap();
            st.selected_server = srv_idx;
            st.status = format!("Connecting to {}…", srv.label);
            st.error = None;
        }

        let resolved = match api.resolve(srv, &ticket) {
            Ok(r) => r,
            Err(_) => {
                srv_idx += 1;
                continue 'server_loop;
            }
        };
        let Some(stream_url) = resolved.url else {
            srv_idx += 1;
            continue 'server_loop;
        };

        set_status(&state, &format!("Loading {} playlist…", srv.label));
        let hls_res = match hls::load_hls(&stream_url, &referer) {
            Ok(h) => h,
            Err(_) => {
                srv_idx += 1;
                continue 'server_loop;
            }
        };

        duration_ms.store(hls_res.video.total_ms, Relaxed);
        {
            let mut st = state.lock().unwrap();
            st.quality_label = hls_res.quality_label.clone();
        }

        let v_init: Option<Arc<Vec<u8>>> = match &hls_res.video.init_url {
            Some(u) => match fetch_bytes(u, &referer) {
                Ok(b) => Some(Arc::new(b)),
                Err(_) => {
                    srv_idx += 1;
                    continue 'server_loop;
                }
            },
            None => None,
        };
        let a_init: Option<Arc<Vec<u8>>> = match hls_res.audio.as_ref().and_then(|a| a.init_url.as_ref()) {
            Some(u) => fetch_bytes(u, &referer).ok().map(Arc::new),
            None => None,
        };

        let mut seg_idx = find_segment(&hls_res.video, start_ms);
        let mut played_any_frame = false;
        let free_px: Arc<Mutex<Vec<Vec<u32>>>> = Arc::new(Mutex::new(Vec::with_capacity(12)));

        // Outer session loop: restarts the background decoder & audio threads on seek
        'session_loop: while !stop.load(Relaxed) {
            let cancel = Arc::new(AtomicBool::new(false));
            // 12 full decoded 854x480 video frames (~0.50s smooth jitter buffer, ~19 MiB RAM)
            let (item_tx, item_rx) = mpsc::sync_channel::<DecodedFrame>(12);
            // Dedicated audio writer thread with 24-chunk PCM queue + master audio clock.
            // VioletOS's /dev/violet/audio ring buffer holds 16,384 stereo frames at 48 kHz
            // (~341 ms), so once write_audio_reliable returns, the speaker is playing ~320 ms
            // behind the written audio end timestamp. Video paces directly to this clock!
            const AUDIO_HW_LATENCY_MS: u64 = 320;
            let (audio_tx, audio_rx) = mpsc::sync_channel::<(u64, Vec<u8>)>(64);
            let audio_clock: Arc<Mutex<Option<(u64, Instant)>>> = Arc::new(Mutex::new(None));
            let a_clock = audio_clock.clone();
            let a_cancel = cancel.clone();
            let a_paused = paused.clone();
            let a_boost = audio_boost.clone();
            let mut a_dev_moved = audio_dev.take();
            let audio_handle = thread::spawn(move || {
                let mut total_written_ms: u64 = 0;
                while !a_cancel.load(Relaxed) {
                    if a_paused.load(Relaxed) {
                        thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                    match audio_rx.recv_timeout(Duration::from_millis(30)) {
                        Ok((chunk_ms, pcm)) => {
                            let chunk_dur_ms = (pcm.len() as u64) / 192;
                            write_audio_reliable(
                                &mut a_dev_moved,
                                &pcm,
                                a_boost.load(Relaxed),
                                &a_cancel,
                                &a_paused,
                            );
                            total_written_ms = total_written_ms.saturating_add(chunk_dur_ms);
                            // Estimate live ring fill (ramps from 0 up to 320 ms on start)
                            let hw_lat = total_written_ms.min(AUDIO_HW_LATENCY_MS);
                            let speaker_ms = chunk_ms.saturating_add(chunk_dur_ms).saturating_sub(hw_lat);
                            if let Ok(mut ck) = a_clock.lock() {
                                *ck = Some((speaker_ms, Instant::now()));
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
                a_dev_moved
            });

            let dec_handle = spawn_decode_session(
                hls_res.video.clone(),
                hls_res.audio.clone(),
                v_init.clone(),
                a_init.clone(),
                seg_idx,
                referer.clone(),
                cancel.clone(),
                free_px.clone(),
                item_tx,
                audio_tx,
            );
            let mut av_clock = AvClock::new();

            loop {
                if stop.load(Relaxed) {
                    cancel.store(true, Relaxed);
                    drop(item_rx);
                    let _ = dec_handle.join();
                    audio_dev = audio_handle.join().ok().flatten();
                    return;
                }
                let sw = server_switch.swap(-1, Relaxed);
                if sw >= 0 && (sw as usize) < servers.len() {
                    cancel.store(true, Relaxed);
                    drop(item_rx);
                    let _ = dec_handle.join();
                    audio_dev = audio_handle.join().ok().flatten();
                    start_ms = position_ms.load(Relaxed);
                    srv_idx = sw as usize;
                    continue 'server_loop;
                }
                let sk = seek_target_ms.swap(-1, Relaxed);
                if sk >= 0 {
                    cancel.store(true, Relaxed);
                    drop(item_rx);
                    let _ = dec_handle.join();
                    audio_dev = audio_handle.join().ok().flatten();
                    start_ms = sk as u32;
                    position_ms.store(start_ms, Relaxed);
                    seg_idx = find_segment(&hls_res.video, start_ms);
                    set_status(&state, "Seeking…");
                    continue 'session_loop;
                }

                while paused.load(Relaxed) && !stop.load(Relaxed) {
                    if seek_target_ms.load(Relaxed) >= 0 || server_switch.load(Relaxed) >= 0 {
                        break;
                    }
                    let pause_start = Instant::now();
                    thread::sleep(Duration::from_millis(25));
                    let dt = pause_start.elapsed();
                    av_clock.advance_pause(dt);
                    if let Ok(mut ck) = audio_clock.lock() {
                        if let Some((_, at)) = ck.as_mut() {
                            *at += dt;
                        }
                    }
                }
                if stop.load(Relaxed)
                    || seek_target_ms.load(Relaxed) >= 0
                    || server_switch.load(Relaxed) >= 0
                {
                    continue;
                }

                match item_rx.recv_timeout(Duration::from_millis(25)) {
                    Ok(item) => {
                        let media_ms = item.media_ms;
                        if let Some(frame) = item.frame {
                            played_any_frame = true;
                            position_ms.store(media_ms as u32, Relaxed);

                            match av_clock.now_media_ms() {
                                None => av_clock.anchor(media_ms),
                                Some(now_m) if now_m > media_ms + 700 || media_ms > now_m + 700 => {
                                    av_clock.anchor(media_ms);
                                }
                                _ => {}
                            }

                            // Pace video directly to the Master Audio Clock (the speaker's
                            // actual playback position after VioletOS's 341 ms PCM ring),
                            // falling back to wall-clock AvClock when silent.
                            loop {
                                if stop.load(Relaxed)
                                    || paused.load(Relaxed)
                                    || seek_target_ms.load(Relaxed) >= 0
                                    || server_switch.load(Relaxed) >= 0
                                {
                                    break;
                                }
                                let master_ms = audio_clock
                                    .lock()
                                    .ok()
                                    .and_then(|ck| {
                                        ck.and_then(|(ms, at)| {
                                            let el = at.elapsed().as_millis() as u64;
                                            if el < 600 {
                                                Some(ms.saturating_add(el))
                                            } else {
                                                None
                                            }
                                        })
                                    })
                                    .or_else(|| av_clock.now_media_ms());
                                match master_ms {
                                    Some(now_m) if media_ms > now_m + 4 => {
                                        let diff = media_ms - now_m;
                                        if diff > 1500 {
                                            // Discontinuity (seek/segment jump); don't stall
                                            break;
                                        }
                                        thread::sleep(Duration::from_millis(diff.min(20)));
                                    }
                                    _ => break,
                                }
                            }

                            let old_frame = {
                                let mut st = state.lock().unwrap();
                                st.status.clear();
                                let prev = st.frame.replace(frame);
                                st.frame_seq = st.frame_seq.wrapping_add(1);
                                prev
                            };
                            frame_wake();
                            if let Some(old) = old_frame {
                                if let Ok(reused) = Arc::try_unwrap(old.px) {
                                    let mut pool = free_px.lock().unwrap();
                                    if pool.len() < 12 {
                                        pool.push(reused);
                                    }
                                }
                            }
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => {
                        let ok = dec_handle.join().unwrap_or(false);
                        audio_dev = audio_handle.join().ok().flatten();
                        if !ok && !played_any_frame {
                            srv_idx += 1;
                            continue 'server_loop;
                        }
                        break 'session_loop;
                    }
                }
            }
        }

        if stop.load(Relaxed) {
            return;
        }
        set_status(&state, "Playback finished");
        return;
    }
}

fn find_segment(pl: &MediaPlaylist, target_ms: u32) -> usize {
    for (i, seg) in pl.segments.iter().enumerate() {
        if target_ms < seg.start_ms + seg.duration_ms {
            return i;
        }
    }
    pl.segments.len().saturating_sub(1)
}

fn fetch_bytes(url: &str, referer: &str) -> Result<Vec<u8>, String> {
    let hdrs = [("Referer", referer), ("User-Agent", net::SAFARI_UA)];
    let mut last_err = String::new();
    for attempt in 0..3 {
        match net::get_timeout(url, &hdrs, 12) {
            Ok(resp) if (200..300).contains(&resp.status) => return Ok(resp.body),
            Ok(resp) => last_err = format!("HTTP {}", resp.status),
            Err(e) => last_err = e.to_string(),
        }
        if attempt < 2 {
            thread::sleep(Duration::from_millis(300));
        }
    }
    Err(last_err)
}

fn decode_audio_only(buf: &[u8]) -> Vec<u8> {
    let mut pcm = Vec::new();
    unsafe {
        let seg = ff_open_mem(buf.as_ptr(), buf.len(), 0, 1, 0, 0);
        if seg.is_null() {
            return pcm;
        }
        let mut ptr: *const u8 = std::ptr::null();
        let mut len: libc::c_int = 0;
        let mut w: libc::c_int = 0;
        let mut h: libc::c_int = 0;
        let mut pts: i64 = 0;
        loop {
            let kind = ff_next(seg, &mut ptr, &mut len, &mut w, &mut h, &mut pts);
            if kind <= 0 {
                break;
            }
            if kind == 2 && !ptr.is_null() && len > 0 {
                pcm.extend_from_slice(std::slice::from_raw_parts(ptr, len as usize));
            }
        }
        ff_close(seg);
    }
    pcm
}

fn decode_and_play_segment(
    v_buf: &[u8],
    decode_muxed_audio: bool,
    split_pcm: &[u8],
    seg_start_ms: u32,
    seg_dur_ms: u32,
    av_clock: &mut AvClock,
    state: &Arc<Mutex<PlayerState>>,
    paused: &Arc<AtomicBool>,
    audio_boost: &Arc<AtomicBool>,
    position_ms: &Arc<AtomicU32>,
    seek_target_ms: &Arc<AtomicI64>,
    server_switch: &Arc<AtomicI64>,
    stop: &Arc<AtomicBool>,
    audio_dev: &mut Option<File>,
    frame_wake: &(dyn Fn() + Send + Sync),
) -> bool {
    // On 64-bit AArch64 (ARMv8 NEON + 8 cores + DVFS), decode at crisp 640x360;
    // on 32-bit ARMv7, keep 480x270.
    #[cfg(target_arch = "aarch64")]
    let (dec_w, dec_h) = (854, 480);
    #[cfg(not(target_arch = "aarch64"))]
    let (dec_w, dec_h) = (480, 270);
    let seg = unsafe {
        ff_open_mem(
            v_buf.as_ptr(),
            v_buf.len(),
            1,
            if decode_muxed_audio { 1 } else { 0 },
            dec_w,
            dec_h,
        )
    };
    if seg.is_null() {
        return false;
    }

    let mut split_off: usize = 0;
    let mut first_v_pts: Option<i64> = None;
    let mut got_video = false;
    let mut last_media_ms: u64 = seg_start_ms as u64;
    let mut consec_drops: u32 = 0;
    let mut spare_buf: Option<Vec<u32>> = None;

    let mut ptr: *const u8 = std::ptr::null();
    let mut len: libc::c_int = 0;
    let mut w: libc::c_int = 0;
    let mut h: libc::c_int = 0;
    let mut pts: i64 = 0;

    loop {
        if stop.load(Relaxed)
            || seek_target_ms.load(Relaxed) >= 0
            || server_switch.load(Relaxed) >= 0
        {
            break;
        }
        while paused.load(Relaxed) && !stop.load(Relaxed) {
            if seek_target_ms.load(Relaxed) >= 0 || server_switch.load(Relaxed) >= 0 {
                break;
            }
            let pause_start = Instant::now();
            thread::sleep(Duration::from_millis(25));
            av_clock.advance_pause(pause_start.elapsed());
        }
        if stop.load(Relaxed)
            || seek_target_ms.load(Relaxed) >= 0
            || server_switch.load(Relaxed) >= 0
        {
            break;
        }

        // Compare continuous A/V master clock against our last decoded media timestamp.
        // Only skip YUV->BGRA if video fell >150ms behind real time (max 1 consecutive drop)
        // so normal decode jitter never drops 2/3 of frames.
        let behind_ms = if got_video {
            av_clock
                .now_media_ms()
                .map(|now_m| now_m.saturating_sub(last_media_ms))
                .unwrap_or(0)
        } else {
            0
        };
        let skip_convert = if behind_ms > 150 && consec_drops < 1 { 1 } else { 0 };

        let kind = unsafe {
            ff_next_ex(seg, &mut ptr, &mut len, &mut w, &mut h, &mut pts, skip_convert)
        };
        if kind <= 0 {
            break;
        }

        if kind == 2 && !ptr.is_null() && len > 0 {
            let chunk = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
            write_audio(audio_dev, chunk, audio_boost.load(Relaxed));
        } else if kind == 3 {
            // Skipped YUV->BGRA on a late frame: still advance clock & feed audio!
            let base = *first_v_pts.get_or_insert(pts);
            let rel_ms = (pts - base).max(0) as u64;
            let media_ms = (seg_start_ms as u64).saturating_add(rel_ms.min(seg_dur_ms as u64));
            last_media_ms = media_ms;
            consec_drops += 1;
            position_ms.store(media_ms as u32, Relaxed);
            if !split_pcm.is_empty() {
                let target_bytes = (((rel_ms + 180) * 192) as usize) & !3;
                let end = target_bytes.min(split_pcm.len());
                if end > split_off {
                    write_audio(audio_dev, &split_pcm[split_off..end], audio_boost.load(Relaxed));
                    split_off = end;
                }
            }
        } else if kind == 1 && !ptr.is_null() && w > 0 && h > 0 {
            got_video = true;
            consec_drops = 0;
            let base = *first_v_pts.get_or_insert(pts);
            let rel_ms = (pts - base).max(0) as u64;
            let media_ms = (seg_start_ms as u64).saturating_add(rel_ms.min(seg_dur_ms as u64));
            last_media_ms = media_ms;
            position_ms.store(media_ms as u32, Relaxed);

            // Anchor continuous A/V clock once at start (or re-anchor after >600ms network stall)
            match av_clock.now_media_ms() {
                None => av_clock.anchor(media_ms),
                Some(now_m) if now_m > media_ms + 600 || media_ms > now_m + 600 => {
                    av_clock.anchor(media_ms);
                }
                _ => {}
            }

            // Feed split-track audio smoothly with 180ms buffer ahead so audio never stutters
            if !split_pcm.is_empty() {
                let target_bytes = (((rel_ms + 180) * 192) as usize) & !3;
                let end = target_bytes.min(split_pcm.len());
                if end > split_off {
                    write_audio(audio_dev, &split_pcm[split_off..end], audio_boost.load(Relaxed));
                    split_off = end;
                }
            }

            // Pace video to continuous A/V master clock across all HLS segments
            if let Some(now_m) = av_clock.now_media_ms() {
                if media_ms > now_m + 2 {
                    let wait = (media_ms - now_m).min(120);
                    thread::sleep(Duration::from_millis(wait));
                }
            }

            let count = (w as usize) * (h as usize);
            let mut px = match spare_buf.take() {
                Some(mut b) => {
                    b.resize(count, 0);
                    b
                }
                None => vec![0u32; count],
            };
            unsafe {
                std::ptr::copy_nonoverlapping(ptr as *const u32, px.as_mut_ptr(), count);
            }

            let old_frame = {
                let mut st = state.lock().unwrap();
                st.status.clear();
                let prev = st.frame.replace(VideoFrame {
                    w: w as usize,
                    h: h as usize,
                    px: Arc::new(px),
                });
                st.frame_seq = st.frame_seq.wrapping_add(1);
                prev
            };
            frame_wake();
            if let Some(old) = old_frame {
                if let Ok(reused) = Arc::try_unwrap(old.px) {
                    spare_buf = Some(reused);
                }
            }
        }
    }

    if !split_pcm.is_empty()
        && split_off < split_pcm.len()
        && !stop.load(Relaxed)
        && seek_target_ms.load(Relaxed) < 0
    {
        write_audio(audio_dev, &split_pcm[split_off..], audio_boost.load(Relaxed));
    }

    unsafe { ff_close(seg) };
    got_video
}

fn write_audio_reliable(
    dev: &mut Option<File>,
    pcm: &[u8],
    boost: bool,
    cancel: &AtomicBool,
    paused: &AtomicBool,
) {
    let Some(f) = dev.as_mut() else { return };
    if pcm.is_empty() {
        return;
    }
    // Unity gain (1.0x) by default for clean, undistorted audio on headphones
    // and the calibrated FS1603S speaker; optional Boost adds gentle +3.5 dB.
    let gain_num: i32 = if boost { 150 } else { 100 };
    let mut boosted = Vec::new();
    let slice: &[u8] = if gain_num == 100 {
        pcm
    } else {
        boosted.reserve(pcm.len());
        for ch in pcm.chunks_exact(2) {
            let s = i16::from_le_bytes([ch[0], ch[1]]) as i32;
            let x = (s * gain_num) / 100;
            let y = if x > 28000 {
                let over = x - 28000;
                28000 + (over * 4767) / (over + 4767)
            } else if x < -28000 {
                let over = -x - 28000;
                -(28000 + (over * 4767) / (over + 4767))
            } else {
                x
            };
            boosted.extend_from_slice(&(y.clamp(i16::MIN as i32, i16::MAX as i32) as i16).to_le_bytes());
        }
        &boosted
    };
    let mut off = 0;
    while off < slice.len() && !cancel.load(Relaxed) {
        if paused.load(Relaxed) {
            thread::sleep(Duration::from_millis(15));
            continue;
        }
        match f.write(&slice[off..]) {
            Ok(0) => {
                thread::sleep(Duration::from_millis(5));
            }
            Ok(n) => {
                off += n;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(4));
            }
            Err(_) => break,
        }
    }
}

fn write_audio(dev: &mut Option<File>, pcm: &[u8], boost: bool) {
    let Some(f) = dev.as_mut() else { return };
    if pcm.is_empty() {
        return;
    }
    // Movie dialogue is typically mixed around -20 dBFS; apply soft-clipped gain
    // so speech is clear and loud on the handset speaker without harsh digital clipping.
    let gain_num: i32 = if boost { 300 } else { 175 }; // 3.0x (+9.5 dB) or 1.75x (+4.9 dB)
    let mut boosted = Vec::with_capacity(pcm.len());
    for ch in pcm.chunks_exact(2) {
        let s = i16::from_le_bytes([ch[0], ch[1]]) as i32;
        let x = (s * gain_num) / 100;
        // Smooth soft-clip knee above 24000 so loud peaks compress gently into +-32767
        let y = if x > 24000 {
            let over = x - 24000;
            24000 + (over * 8767) / (over + 8767)
        } else if x < -24000 {
            let over = -x - 24000;
            -(24000 + (over * 8767) / (over + 8767))
        } else {
            x
        };
        boosted.extend_from_slice(&(y.clamp(i16::MIN as i32, i16::MAX as i32) as i16).to_le_bytes());
    }
    let slice: &[u8] = &boosted;

    let mut off = 0;
    let mut tries = 0;
    while off < slice.len() && tries < 4 {
        match f.write(&slice[off..]) {
            Ok(0) => break,
            Ok(n) => {
                off += n;
                tries = 0;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                tries += 1;
                thread::sleep(Duration::from_millis(3));
            }
            Err(_) => break,
        }
    }
}

/// Blazing-fast LUT-based video blit (ZERO divisions in the inner pixel loop!).
/// Returns the actual screen Rect covered by the video frame so caller can present just that rect.
pub fn blit_video(c: &mut Canvas, frame: &VideoFrame, dst: Rect, landscape: bool) -> Rect {
    if frame.w == 0 || frame.h == 0 {
        return Rect::new(0, 0, 0, 0);
    }
    let cw = c.w;
    let dw = dst.width();
    let dh = dst.height();
    if dw <= 0 || dh <= 0 {
        return Rect::new(0, 0, 0, 0);
    }

    let fw = frame.w;
    let fh = frame.h;
    let src = &frame.px;

    if !landscape {
        let scale = (dw as f32 / fw as f32).min(dh as f32 / fh as f32);
        let vw = ((fw as f32 * scale) as i32).max(1);
        let vh = ((fh as f32 * scale) as i32).max(1);
        let ox = dst.x0 + (dw - vw) / 2;
        let oy = dst.y0 + (dh - vh) / 2;
        let x0 = ox.max(0);
        let x1 = (ox + vw).min(c.w as i32);
        let y0 = oy.max(0);
        let y1 = (oy + vh).min(c.h as i32);
        if x0 >= x1 || y0 >= y1 {
            return Rect::new(0, 0, 0, 0);
        }

        // Precompute X source lookup table once per frame (zero divisions per pixel!)
        let span_x = (x1 - x0) as usize;
        let mut x_lut = [0usize; 720];
        let vw_u = vw as usize;
        for i in 0..span_x {
            x_lut[i] = (((x0 - ox) as usize + i) * fw / vw_u).min(fw - 1);
        }
        let vh_u = vh as usize;
        let x0_u = x0 as usize;
        let mut prev_sy = usize::MAX;
        let mut prev_row_start = 0usize;
        for y in y0..y1 {
            let sy = (((y - oy) as usize) * fh / vh_u).min(fh - 1);
            let dst_start = y as usize * cw + x0_u;
            if sy == prev_sy {
                c.px.copy_within(prev_row_start..prev_row_start + span_x, dst_start);
            } else {
                let srow = &src[sy * fw..sy * fw + fw];
                let drow = &mut c.px[dst_start..dst_start + span_x];
                for i in 0..span_x {
                    drow[i] = srow[x_lut[i]];
                }
                prev_sy = sy;
                prev_row_start = dst_start;
            }
        }
        Rect::new(x0, y0, x1, y1)
    } else {
        // Landscape 90° CW: video width maps along Y, video height maps along X.
        // Step 1: 16x16 L1-cache-tiled transpose of the compact (fw x fh) frame into (fh x fw)
        // so Step 2 reads sequentially from L1 cache instead of 1920-byte column strides!
        let scale = (dh as f32 / fw as f32).min(dw as f32 / fh as f32);
        let rot_w = ((fh as f32 * scale) as i32).max(1);
        let rot_h = ((fw as f32 * scale) as i32).max(1);
        let ox = dst.x0 + (dw - rot_w) / 2;
        let oy = dst.y0 + (dh - rot_h) / 2;
        let x0 = ox.max(0);
        let x1 = (ox + rot_w).min(c.w as i32);
        let y0 = oy.max(0);
        let y1 = (oy + rot_h).min(c.h as i32);
        if x0 >= x1 || y0 >= y1 {
            return Rect::new(0, 0, 0, 0);
        }

        thread_local! {
            static ROT_BUF: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) };
        }

        let span_x = (x1 - x0) as usize;
        let mut x_lut = [0usize; 720];
        let rw_u = rot_w as usize;
        for i in 0..span_x {
            x_lut[i] = ((((x0 - ox) as usize + i) * fh) / rw_u).min(fh - 1);
        }

        ROT_BUF.with(|cell| {
            let mut rot = cell.borrow_mut();
            let need = fw * fh;
            if rot.len() < need {
                rot.resize(need, 0);
            }
            const TILE: usize = 16;
            let mut ty = 0;
            while ty < fh {
                let y_end = (ty + TILE).min(fh);
                let mut tx = 0;
                while tx < fw {
                    let x_end = (tx + TILE).min(fw);
                    for sy in ty..y_end {
                        let dst_col = fh - 1 - sy;
                        let srow = &src[sy * fw..sy * fw + fw];
                        for sx in tx..x_end {
                            rot[sx * fh + dst_col] = srow[sx];
                        }
                    }
                    tx += TILE;
                }
                ty += TILE;
            }

            let rh_u = rot_h as usize;
            let x0_u = x0 as usize;
            let mut prev_sx = usize::MAX;
            let mut prev_row_start = 0usize;
            for y in y0..y1 {
                let sx = (((y - oy) as usize) * fw / rh_u).min(fw - 1);
                let dst_start = y as usize * cw + x0_u;
                if sx == prev_sx {
                    // ~62% of rows in 480->1280 scaling are exact duplicates: pure memcpy!
                    c.px.copy_within(prev_row_start..prev_row_start + span_x, dst_start);
                } else {
                    let srow = &rot[sx * fh..sx * fh + fh];
                    let drow = &mut c.px[dst_start..dst_start + span_x];
                    for i in 0..span_x {
                        drow[i] = srow[x_lut[i]];
                    }
                    prev_sx = sx;
                    prev_row_start = dst_start;
                }
            }
        });
        Rect::new(x0, y0, x1, y1)
    }
}
