mod audio;
mod encoder;
mod sources;
mod video;
mod wine;

use std::sync::{Arc, Once};
use std::thread::JoinHandle;

use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_LITE, MFStartup};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoIncrementMTAUsage, CoInitializeEx};

use crate::{CaptureError, Shared, SourceInfo};

pub(crate) use sources::{Target, resolve};
pub(crate) use video::feed_encoder;

/// COM for this thread, and Media Foundation for the process. The latter is
/// never shut down: a hardware encoder's own threads outlive it for a moment,
/// and neither the platform nor the driver may be unloaded under them.
pub(crate) fn start_media() {
    static STARTED: Once = Once::new();
    // SAFETY: plain FFI. A repeated or mismatched CoInitializeEx is harmless,
    // and the MTA reference is kept for the life of the process by design.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        STARTED.call_once(|| {
            let _ = CoIncrementMTAUsage();
            let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
        });
    }
}

pub fn sources() -> Vec<SourceInfo> {
    if wine::detected() {
        return wine::sources();
    }
    sources::list()
}

pub fn supported() -> bool {
    if wine::detected() {
        return wine::supported();
    }
    windows::Graphics::Capture::GraphicsCaptureSession::IsSupported().unwrap_or(false)
}

pub fn open(shared: &Arc<Shared>) -> Result<Vec<JoinHandle<()>>, CaptureError> {
    if wine::detected() {
        return wine::open(shared);
    }
    if !supported() {
        return Err(CaptureError(
            "Windows Graphics Capture is not available (Windows 10 1903 or later)".into(),
        ));
    }
    let target = resolve(&shared.config.source_id).ok_or_else(|| {
        CaptureError(format!(
            "capture source {} is gone",
            shared.config.source_id
        ))
    })?;
    let mut threads = Vec::new();
    let video_shared = Arc::clone(shared);
    threads.push(
        std::thread::Builder::new()
            .name("bm-capture-video".into())
            .spawn(move || video::run(video_shared, target))
            .map_err(|e| CaptureError(format!("spawn capture thread: {e}")))?,
    );
    if shared.config.audio {
        let audio_shared = Arc::clone(shared);
        threads.push(
            std::thread::Builder::new()
                .name("bm-capture-audio".into())
                .spawn(move || audio::run(audio_shared, target))
                .map_err(|e| CaptureError(format!("spawn audio thread: {e}")))?,
        );
    }
    Ok(threads)
}

pub(crate) fn hr(result: windows::core::Result<()>, what: &str) -> Result<(), CaptureError> {
    result.map_err(|e| CaptureError(format!("{what}: {e}")))
}

pub(crate) fn ok<T>(result: windows::core::Result<T>, what: &str) -> Result<T, CaptureError> {
    result.map_err(|e| CaptureError(format!("{what}: {e}")))
}
