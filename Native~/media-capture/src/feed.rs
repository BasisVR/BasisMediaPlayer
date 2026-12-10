#![cfg_attr(
    not(any(windows, target_os = "linux", target_os = "macos")),
    allow(dead_code)
)]

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::{CaptureConfig, CaptureError, CaptureState, EncodedVideo, MAX_DIMENSION, Shared};

pub const CAMERA_PREFIX: &str = "camera:";
const REPEAT: Duration = Duration::from_millis(500);
const FIRST_FRAME: Duration = Duration::from_secs(20);

pub fn is_camera(source_id: &str) -> bool {
    source_id.starts_with(CAMERA_PREFIX)
}

pub struct Frame<'a> {
    pub data: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub bottom_up: bool,
}

#[derive(Default)]
pub(crate) struct Feed {
    data: Vec<u8>,
    width: u32,
    height: u32,
    fresh: bool,
}

pub(crate) struct Rgba<'a> {
    pub data: &'a [u8],
    pub width: u32,
    pub height: u32,
}

pub(crate) trait FrameEncoder {
    fn name(&self) -> String;
    fn hardware(&self) -> bool;
    fn set_bitrate(&mut self, kbps: u32);
    fn encode(
        &mut self,
        frame: &Rgba<'_>,
        pts_us: i64,
        key: bool,
        out: &mut Vec<EncodedVideo>,
    ) -> Result<bool, CaptureError>;
    fn poll(&mut self, _out: &mut Vec<EncodedVideo>) -> Result<(), CaptureError> {
        Ok(())
    }
}

pub fn supported() -> bool {
    cfg!(any(windows, target_os = "linux", target_os = "macos"))
}

pub(crate) fn push(shared: &Shared, frame: Frame<'_>) -> bool {
    let (w, h, stride) = (frame.width, frame.height, frame.stride as usize);
    if !is_camera(&shared.config.source_id)
        || shared.stopped()
        || w < 2
        || h < 2
        || w > MAX_DIMENSION
        || h > MAX_DIMENSION
        || stride < w as usize * 4
        || frame.data.len() < (h as usize - 1) * stride + w as usize * 4
    {
        return false;
    }
    let row = w as usize * 4;
    let mut feed = shared.feed.lock().unwrap_or_else(|e| e.into_inner());
    feed.data.resize(row * h as usize, 0);
    for y in 0..h as usize {
        let from = if frame.bottom_up {
            h as usize - 1 - y
        } else {
            y
        } * stride;
        feed.data[y * row..(y + 1) * row].copy_from_slice(&frame.data[from..from + row]);
    }
    feed.width = w;
    feed.height = h;
    feed.fresh = true;
    drop(feed);
    shared.captured.fetch_add(1, Ordering::Relaxed);
    shared.feed_wake.notify_one();
    true
}

fn take(shared: &Shared, into: &mut Vec<u8>, size: &mut (u32, u32), wait: Duration) -> bool {
    let mut feed = shared.feed.lock().unwrap_or_else(|e| e.into_inner());
    if !feed.fresh {
        feed = shared
            .feed_wake
            .wait_timeout(feed, wait)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    if !feed.fresh {
        return false;
    }
    std::mem::swap(into, &mut feed.data);
    *size = (feed.width, feed.height);
    feed.fresh = false;
    true
}

pub(crate) fn open(shared: &Arc<Shared>) -> Result<Vec<JoinHandle<()>>, CaptureError> {
    if !supported() {
        return Err(CaptureError(
            "camera sharing is not available on this platform".into(),
        ));
    }
    let video_shared = Arc::clone(shared);
    let thread = std::thread::Builder::new()
        .name("bm-capture-camera".into())
        .spawn(move || run(video_shared))
        .map_err(|e| CaptureError(format!("spawn camera thread: {e}")))?;
    shared.update(|s| {
        s.audio = false;
        s.audio_error = String::new();
    });
    Ok(vec![thread])
}

fn run(shared: Arc<Shared>) {
    let result = catch_unwind(AssertUnwindSafe(|| platform_run(&shared)))
        .unwrap_or_else(|_| Err(CaptureError("camera sharing stopped unexpectedly".into())));
    match result {
        Ok(()) => shared.update(|s| {
            if s.state != CaptureState::Error {
                s.state = CaptureState::Ended;
            }
        }),
        Err(e) => shared.fail(e.0),
    }
}

#[cfg(windows)]
fn platform_run(shared: &Arc<Shared>) -> Result<(), CaptureError> {
    use windows::Win32::Media::MediaFoundation::{
        MF_VERSION, MFSTARTUP_LITE, MFShutdown, MFStartup,
    };
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
    // SAFETY: per-thread COM and MF initialisation, balanced on exit.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
    }
    let result = encode_loop(shared, crate::win::feed_encoder);
    // SAFETY: balances the MFStartup above, after every encoder is dropped.
    unsafe {
        let _ = MFShutdown();
    }
    result
}

#[cfg(target_os = "linux")]
fn platform_run(shared: &Arc<Shared>) -> Result<(), CaptureError> {
    encode_loop(shared, crate::linux::feed_encoder)
}

#[cfg(target_os = "macos")]
fn platform_run(shared: &Arc<Shared>) -> Result<(), CaptureError> {
    objc2::rc::autoreleasepool(|_| encode_loop(shared, crate::mac::feed_encoder))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn platform_run(_shared: &Arc<Shared>) -> Result<(), CaptureError> {
    Err(CaptureError(
        "camera sharing is not available on this platform".into(),
    ))
}

type Open =
    fn(&CaptureConfig, (u32, u32), (u32, u32), u32) -> Result<Box<dyn FrameEncoder>, CaptureError>;

fn encode_loop(shared: &Arc<Shared>, open: Open) -> Result<(), CaptureError> {
    let config = shared.config.clone();
    let interval = Duration::from_secs_f64(1.0 / f64::from(config.fps.max(1)));
    let opened = Instant::now();
    let mut frame = Vec::new();
    let mut size = (0u32, 0u32);
    let mut encoder: Option<Box<dyn FrameEncoder>> = None;
    let mut bitrate = shared.bitrate_kbps.load(Ordering::Acquire);
    let mut last_encode: Option<Instant> = None;
    let mut last_pts = -1i64;
    let mut dirty = false;
    let mut outputs: Vec<EncodedVideo> = Vec::new();
    while !shared.stopped() {
        let wait = match last_encode {
            Some(t) if dirty => interval.saturating_sub(t.elapsed()),
            _ => Duration::from_millis(50),
        }
        .clamp(Duration::from_millis(1), Duration::from_millis(50));
        if take(shared, &mut frame, &mut size, wait) {
            dirty = true;
        }
        if let Some(active) = encoder.as_mut() {
            active.poll(&mut outputs)?;
        }
        for packet in outputs.drain(..) {
            shared.encoded.fetch_add(1, Ordering::Relaxed);
            shared.push_video(packet);
        }
        if size == (0, 0) {
            if opened.elapsed() >= FIRST_FRAME {
                return Err(CaptureError("screenShare.error.cameraNoFrames".into()));
            }
            continue;
        }
        let want_key = shared.keyframe.load(Ordering::Acquire);
        let since = last_encode.map(|t| t.elapsed());
        let paced = since.is_none_or(|e| e >= interval);
        if !(paced && (dirty || want_key || since.is_none_or(|e| e >= REPEAT))) {
            continue;
        }
        if encoder.is_none() {
            let out = crate::fit_size(size.0, size.1, config.max_width, config.max_height);
            let created = open(&config, size, out, bitrate)?;
            let (name, hardware) = (created.name(), created.hardware());
            shared.update(|s| {
                s.state = CaptureState::Running;
                s.width = out.0;
                s.height = out.1;
                s.encoder = name;
                s.hardware = hardware;
            });
            encoder = Some(created);
        }
        let Some(active) = encoder.as_mut() else {
            continue;
        };
        let requested = shared.bitrate_kbps.load(Ordering::Acquire);
        if requested != bitrate {
            active.set_bitrate(requested);
            bitrate = requested;
        }
        let mut pts = shared.now_us();
        if pts <= last_pts {
            pts = last_pts + 1;
        }
        let key = want_key && shared.keyframe.swap(false, Ordering::AcqRel);
        let rgba = Rgba {
            data: &frame,
            width: size.0,
            height: size.1,
        };
        if active.encode(&rgba, pts, key, &mut outputs)? {
            last_encode = Some(Instant::now());
            last_pts = pts;
            dirty = false;
        } else {
            shared.dropped.fetch_add(1, Ordering::Relaxed);
            if key {
                shared.keyframe.store(true, Ordering::Release);
            }
        }
        for packet in outputs.drain(..) {
            shared.encoded.fetch_add(1, Ordering::Relaxed);
            shared.push_video(packet);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn camera_shared() -> Shared {
        Shared::new(CaptureConfig {
            source_id: format!("{CAMERA_PREFIX}test"),
            ..CaptureConfig::default()
        })
    }

    #[test]
    fn camera_ids_are_recognised() {
        assert!(is_camera("camera:Integrated Webcam"));
        assert!(!is_camera("monitor:1"));
        assert!(!is_camera("portal"));
    }

    #[test]
    fn bottom_up_frames_are_flipped_and_stride_dropped() {
        let shared = camera_shared();
        let data = [1u8, 1, 1, 1, 2, 2, 2, 2, 9, 9, 3, 3, 3, 3, 4, 4, 4, 4, 9, 9];
        assert!(push(
            &shared,
            Frame {
                data: &data,
                width: 2,
                height: 2,
                stride: 10,
                bottom_up: true,
            }
        ));
        let mut out = Vec::new();
        let mut size = (0, 0);
        assert!(take(&shared, &mut out, &mut size, Duration::ZERO));
        assert_eq!(size, (2, 2));
        assert_eq!(out, [3, 3, 3, 3, 4, 4, 4, 4, 1, 1, 1, 1, 2, 2, 2, 2]);
        assert!(!take(&shared, &mut out, &mut size, Duration::ZERO));
    }

    #[test]
    fn bad_frames_and_screen_captures_are_refused() {
        let shared = camera_shared();
        let frame = |data: &'static [u8]| Frame {
            data,
            width: 2,
            height: 2,
            stride: 8,
            bottom_up: false,
        };
        assert!(!push(&shared, frame(&[0u8; 12])));
        let screen = Shared::new(CaptureConfig {
            source_id: "monitor:1".into(),
            ..CaptureConfig::default()
        });
        assert!(!push(&screen, frame(&[0u8; 16])));
        assert!(push(&shared, frame(&[0u8; 16])));
    }
}
