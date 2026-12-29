//! Motion JPEG on zune-jpeg. Every picture stands alone, so several are
//! decoded at once on a few threads of their own and handed out in the order
//! they came in. A picture that cannot be read is left out; the track is
//! only refused when none could be read.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;

use media_decode::{
    ColorInfo, DecodeError, Nv12Frame, SubmitOutcome, VideoDecoder, VideoFrame, YuvMatrix,
    YuvRange, packed_nv12_len,
};
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

/// Threads at most; half of the processor's threads when that is fewer.
const MAX_WORKERS: usize = 4;
/// Pictures inside the decoder per thread, waiting and finished ones
/// included.
const HELD_PER_WORKER: usize = 2;
/// A camera may code whole blocks and leave the cropping to the container.
const MAX_EDGE: usize = 15;
const MAX_PROGRESSIVE_SCANS: usize = 64;
/// Unreadable pictures in a row, with none read, before small faults in the
/// headers are let through.
const LENIENT_AFTER: u32 = 8;
/// Unreadable pictures in a row, with none read, before the track is refused.
const REFUSE_AFTER: u32 = 30;

struct Job {
    sequence: u64,
    lenient: bool,
    pts_us: i64,
    data: Vec<u8>,
}

struct Shared {
    state: Mutex<State>,
    work: Condvar,
}

#[derive(Default)]
struct State {
    jobs: VecDeque<Job>,
    /// One place per picture inside, in order; the first one's number is
    /// `first`.
    places: VecDeque<Option<Result<Nv12Frame, DecodeError>>>,
    first: u64,
    spare: Vec<Vec<u8>>,
    stopped: bool,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct SwMjpegDecoder {
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
    held_most: usize,
    decoded_any: bool,
    unread: u32,
    last_error: Option<DecodeError>,
    draining: bool,
}

impl SwMjpegDecoder {
    /// `width` and `height` are the container's. The caller has checked them
    /// against its limit; a picture that is larger is not decoded.
    pub fn new(width: u32, height: u32) -> Result<Self, DecodeError> {
        if width == 0 || height == 0 {
            return Err(DecodeError(
                "Motion JPEG track without a picture size".into(),
            ));
        }
        let threads = std::thread::available_parallelism().map_or(2, |n| n.get());
        let count = (threads / 2).clamp(1, MAX_WORKERS);
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            work: Condvar::new(),
        });
        let mut decoder = Self {
            shared,
            workers: Vec::with_capacity(count),
            held_most: count * HELD_PER_WORKER,
            decoded_any: false,
            unread: 0,
            last_error: None,
            draining: false,
        };
        for i in 0..count {
            let shared = decoder.shared.clone();
            let worker = std::thread::Builder::new()
                .name(format!("basis-mjpeg-{i}"))
                .spawn(move || work(&shared, width as usize, height as usize))
                .map_err(|e| DecodeError(format!("Motion JPEG thread failed to start: {e}")))?;
            decoder.workers.push(worker);
        }
        Ok(decoder)
    }

    fn refusal(&mut self) -> DecodeError {
        self.last_error
            .take()
            .unwrap_or_else(|| DecodeError("no Motion JPEG picture could be read".into()))
    }
}

impl VideoDecoder for SwMjpegDecoder {
    fn submit(&mut self, picture: &[u8], pts_us: i64) -> Result<SubmitOutcome, DecodeError> {
        let mut state = self.shared.lock();
        if state.places.len() >= self.held_most {
            return Ok(SubmitOutcome::NotAccepting);
        }
        let mut data = state.spare.pop().unwrap_or_default();
        data.clear();
        data.extend_from_slice(picture);
        let sequence = state.first + state.places.len() as u64;
        state.places.push_back(None);
        state.jobs.push_back(Job {
            sequence,
            lenient: !self.decoded_any && self.unread >= LENIENT_AFTER,
            pts_us,
            data,
        });
        drop(state);
        self.draining = false;
        self.shared.work.notify_one();
        Ok(SubmitOutcome::Accepted)
    }

    fn try_output(&mut self) -> Result<Option<VideoFrame>, DecodeError> {
        loop {
            let mut state = self.shared.lock();
            let Some(done) = state.places.front_mut().and_then(Option::take) else {
                let empty = state.places.is_empty();
                drop(state);
                if empty && self.draining && !self.decoded_any && self.unread > 0 {
                    return Err(self.refusal());
                }
                return Ok(None);
            };
            state.places.pop_front();
            state.first += 1;
            drop(state);
            match done {
                Ok(frame) => {
                    self.decoded_any = true;
                    self.last_error = None;
                    return Ok(Some(frame.into()));
                }
                Err(e) => {
                    if !self.decoded_any {
                        self.unread += 1;
                        self.last_error = Some(e);
                        if self.unread >= REFUSE_AFTER {
                            return Err(self.refusal());
                        }
                    }
                }
            }
        }
    }

    fn begin_drain(&mut self) -> Result<(), DecodeError> {
        self.draining = true;
        Ok(())
    }

    fn drain_dry(&self) -> bool {
        self.shared.lock().places.is_empty()
    }

    fn reset(&mut self) -> Result<(), DecodeError> {
        let mut state = self.shared.lock();
        let state = &mut *state;
        state.spare.extend(state.jobs.drain(..).map(|job| job.data));
        state.first += state.places.len() as u64;
        state.places.clear();
        self.draining = false;
        Ok(())
    }
}

impl Drop for SwMjpegDecoder {
    fn drop(&mut self) {
        {
            let mut state = self.shared.lock();
            state.stopped = true;
            state.jobs.clear();
        }
        self.shared.work.notify_all();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

fn work(shared: &Shared, width: usize, height: usize) {
    let mut scratch = Scratch::default();
    let mut state = shared.lock();
    loop {
        if state.stopped {
            return;
        }
        let Some(job) = state.jobs.pop_front() else {
            state = shared.work.wait(state).unwrap_or_else(|e| e.into_inner());
            continue;
        };
        drop(state);
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            decode(
                &job.data,
                job.pts_us,
                width,
                height,
                job.lenient,
                &mut scratch,
            )
        }))
        .unwrap_or_else(|_| {
            scratch = Scratch::default();
            Err(DecodeError("Motion JPEG picture could not be read".into()))
        });
        state = shared.lock();
        state.spare.push(job.data);
        // A number before `first` belongs to a picture dropped by a reset.
        if let Some(at) = job.sequence.checked_sub(state.first)
            && let Some(place) = state.places.get_mut(at as usize)
        {
            *place = Some(done);
        }
    }
}

#[derive(Default)]
struct Scratch {
    luma: Vec<u8>,
    blue: Vec<u8>,
    red: Vec<u8>,
}

fn unreadable(e: impl std::fmt::Debug) -> DecodeError {
    DecodeError(format!("Motion JPEG picture: {e:?}"))
}

/// The picture's end marker is there. Writers may pad after it.
fn is_whole(data: &[u8]) -> bool {
    let end = data.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    let tail = &data[end.saturating_sub(64)..end];
    data.starts_with(&[0xFF, 0xD8]) && tail.windows(2).any(|w| w == [0xFF, 0xD9])
}

fn decode(
    data: &[u8],
    pts_us: i64,
    width: usize,
    height: usize,
    lenient: bool,
    scratch: &mut Scratch,
) -> Result<Nv12Frame, DecodeError> {
    if !is_whole(data) {
        return Err(DecodeError("Motion JPEG picture is cut off".into()));
    }
    let options = DecoderOptions::default()
        .set_max_width(width + MAX_EDGE)
        .set_max_height(height + MAX_EDGE)
        .jpeg_set_max_scans(MAX_PROGRESSIVE_SCANS)
        .set_strict_mode(!lenient);
    let mut jpeg = JpegDecoder::new_with_options(ZCursor::new(data), options);
    jpeg.decode_headers().map_err(unreadable)?;
    let (coded_width, coded_height) = jpeg
        .dimensions()
        .ok_or_else(|| DecodeError("Motion JPEG picture without a size".into()))?;
    if coded_width < width || coded_height < height {
        return Err(DecodeError(format!(
            "Motion JPEG picture is {coded_width}x{coded_height}, the track is {width}x{height}"
        )));
    }
    let gray = match jpeg.input_colorspace() {
        Some(ColorSpace::Luma) => true,
        Some(ColorSpace::YCbCr) => false,
        other => {
            return Err(DecodeError(format!(
                "Motion JPEG colour layout {other:?} is not supported"
            )));
        }
    };

    let (even_width, even_height) = (width.next_multiple_of(2), height.next_multiple_of(2));
    let mut out = vec![0u8; packed_nv12_len("Motion JPEG picture", even_width, even_height)?];
    let (luma, chroma) = out.split_at_mut(even_width * even_height);

    let mut raw = jpeg.raw_output();
    let layout = raw
        .layout()
        .ok_or_else(|| DecodeError("Motion JPEG picture without a layout".into()))?;
    let count = if gray { 1 } else { 3 };
    if raw.num_components() != Some(count) {
        return Err(DecodeError(
            "Motion JPEG picture with odd components".into(),
        ));
    }
    let most_across = layout[..count]
        .iter()
        .map(|p| p.horizontal_sampling_factor)
        .max()
        .unwrap_or(1);
    let most_down = layout[..count]
        .iter()
        .map(|p| p.vertical_sampling_factor)
        .max()
        .unwrap_or(1);
    let whole = &layout[0];
    if whole.width != coded_width || whole.height != coded_height {
        return Err(DecodeError("Motion JPEG picture with reduced luma".into()));
    }
    let straight = coded_width == even_width && coded_height == even_height;
    let luma_plane: &mut [u8] = if straight {
        &mut *luma
    } else {
        scratch.luma.resize(coded_width * coded_height, 0);
        &mut scratch.luma
    };

    if gray {
        raw.decode_into_planes_strided(&mut [luma_plane], &[coded_width])
            .map_err(unreadable)?;
        chroma.fill(128);
    } else {
        let (blue, red) = (&layout[1], &layout[2]);
        scratch.blue.resize(blue.width * blue.height, 0);
        scratch.red.resize(red.width * red.height, 0);
        raw.decode_into_planes_strided(
            &mut [luma_plane, &mut scratch.blue, &mut scratch.red],
            &[coded_width, blue.width, red.width],
        )
        .map_err(unreadable)?;
        for (plane, info, at) in [(&scratch.blue, blue, 0), (&scratch.red, red, 1)] {
            let across = shrink(most_across, info.horizontal_sampling_factor)?;
            let down = shrink(most_down, info.vertical_sampling_factor)?;
            half_plane(
                plane,
                info.width,
                info.height,
                across,
                down,
                chroma,
                even_width,
                at,
            );
        }
    }

    if !straight {
        for (row, line) in luma.chunks_exact_mut(even_width).enumerate() {
            let from = row.min(coded_height - 1) * coded_width;
            let have = even_width.min(coded_width);
            line[..have].copy_from_slice(&scratch.luma[from..from + have]);
            line[have..].fill(scratch.luma[from + have - 1]);
        }
    }

    Ok(Nv12Frame {
        width: even_width as u32,
        height: even_height as u32,
        pts_us,
        // JFIF: BT.601, all 256 levels.
        color: ColorInfo {
            matrix: YuvMatrix::Bt601,
            range: YuvRange::Full,
        },
        data: out,
    })
}

/// Luma samples per chroma sample along one side.
fn shrink(most: usize, own: usize) -> Result<usize, DecodeError> {
    match (most / own.max(1), most % own.max(1)) {
        (ratio @ (1 | 2 | 4), 0) => Ok(ratio),
        _ => Err(DecodeError(
            "Motion JPEG chroma layout is not supported".into(),
        )),
    }
}

/// Brings one chroma plane to half the luma's size and writes it into its
/// half of the shared NV12 plane.
#[allow(clippy::too_many_arguments)]
fn half_plane(
    plane: &[u8],
    plane_width: usize,
    plane_height: usize,
    across: usize,
    down: usize,
    chroma: &mut [u8],
    stride: usize,
    at: usize,
) {
    for (row, line) in chroma.chunks_exact_mut(stride).enumerate() {
        let (first, second) = (row * 2 / down, (row * 2 + 1) / down);
        let first = first.min(plane_height - 1) * plane_width;
        let second = second.min(plane_height - 1) * plane_width;
        let upper = &plane[first..first + plane_width];
        let lower = &plane[second..second + plane_width];
        if across == 2 && first == second && plane_width >= stride / 2 {
            for (pair, value) in line.as_chunks_mut::<2>().0.iter_mut().zip(upper) {
                pair[at] = *value;
            }
            continue;
        }
        for (column, pair) in line.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let left = (column * 2 / across).min(plane_width - 1);
            let right = ((column * 2 + 1) / across).min(plane_width - 1);
            let sum = u16::from(upper[left])
                + u16::from(upper[right])
                + u16::from(lower[left])
                + u16::from(lower[right]);
            pair[at] = ((sum + 2) / 4) as u8;
        }
    }
}
