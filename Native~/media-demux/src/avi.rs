//! RIFF/AVI demuxer: reads `hdrl` for the stream list, then walks `movi`
//! (and the `movi` lists of OpenDML `AVIX` continuation RIFFs) in file
//! order, timing each stream from its own chunk count as `strh` scale and
//! rate state it. The legacy `idx1` index and the OpenDML `indx`/`ix##`
//! indexes serve the seek, the keyframe flags and the duration; a file
//! with neither (a capture cut off before its index) still plays, and the
//! first seek walks the chunk headers to build one.
//!
//! Video: H.264 and H.265 (Annex B as AVI carries them, or length-prefixed
//! with an `avcC`/`hvcC` record behind the bitmap header), VP8, VP9 and
//! AV1. AVI states no presentation time, so H.264 pictures are placed by
//! their picture order count within each IDR period. Audio: integer and
//! float PCM, MP3, and AAC raw or in ADTS. Anything else is refused per
//! stream with its reason, like the other containers.

use std::collections::VecDeque;

use media_bitstream::{
    aac_channels_from_config, build_asc, h264_nal_type, h265_nal_type, nal_units, parse_adts,
    parse_asc, sps_dimensions, unescape_rbsp,
};
use media_clock::{Generation, MediaTime};

use crate::avc::{self, AvcConfig, START_CODE};
use crate::source::SeqReader;
use crate::wav::{PCM_16, PCM_24, PCM_32, PCM_F32, PCM_F64, PCM_RATES, PCM_U8};
use crate::{
    Au, AudioCodec, AudioTrackInfo, ByteSource, DemuxError, DemuxLimits, DemuxOptions, Demuxer,
    EosReason, Format, StreamEvent, TrackId, VideoCodec, push_note,
};

/// AVI numbers its streams with two decimal digits.
const MAX_STREAMS: usize = 100;
/// Index entries held for the seek. Two hours of 60 fps video with its
/// audio is under a million; the cap is what a hostile index meets.
const MAX_INDEX_ENTRIES: usize = 2_000_000;
/// Garbage bytes skipped while looking for the next chunk header before
/// the walk gives up and ends the stream.
const RESYNC_CAP: u64 = 1024 * 1024;
/// Bytes a re-framed audio stream may hold without finding a frame.
const CARRY_CAP: usize = 1024 * 1024;
/// How far a picture-order placement may stray from the decode slot before
/// it is distrusted (an MMCO reset, a stream the parse misreads).
const MAX_REORDER_SLOTS: i64 = 64;
/// Bytes of a video chunk read to classify it as a keyframe when the index
/// has to be built by walking.
const KEY_SNIFF_BYTES: usize = 1024;

const AVIIF_KEYFRAME: u32 = 0x10;

const WAVE_FORMAT_PCM: u16 = 0x0001;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;
const WAVE_FORMAT_MPEG: u16 = 0x0050;
const WAVE_FORMAT_MPEGLAYER3: u16 = 0x0055;
const WAVE_FORMAT_AAC: u16 = 0x00FF;
const WAVE_FORMAT_MPEG_ADTS_AAC: u16 = 0x1600;
const WAVE_FORMAT_MPEG_HEAAC: u16 = 0x1610;
const WAVE_FORMAT_FAAD_AAC: u16 = 0x706D;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

fn le16(p: &[u8]) -> u16 {
    u16::from_le_bytes([p[0], p[1]])
}

fn le32(p: &[u8]) -> u32 {
    u32::from_le_bytes([p[0], p[1], p[2], p[3]])
}

fn le64(p: &[u8]) -> u64 {
    u64::from_le_bytes([p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7]])
}

fn fourcc(p: &[u8]) -> [u8; 4] {
    [p[0], p[1], p[2], p[3]]
}

fn fourcc_text(cc: [u8; 4]) -> String {
    cc.iter()
        .map(|&b| if b.is_ascii_graphic() { b as char } else { '?' })
        .collect()
}

/// `NNxx`: two decimal digits and two letters.
fn stream_chunk(id: [u8; 4]) -> Option<(u16, [u8; 2])> {
    if id[0].is_ascii_digit()
        && id[1].is_ascii_digit()
        && id[2].is_ascii_alphabetic()
        && id[3].is_ascii_alphabetic()
    {
        let stream = u16::from(id[0] - b'0') * 10 + u16::from(id[1] - b'0');
        return Some((stream, [id[2], id[3]]));
    }
    None
}

/// Data chunks: compressed or uncompressed video, and audio. Palette
/// changes and text ride the same streams and are not samples.
fn is_sample(kind: [u8; 2]) -> bool {
    matches!(&kind, b"dc" | b"db" | b"wb")
}

/// A chunk id a writer could have put down: printable ASCII throughout.
fn plausible_id(id: [u8; 4]) -> bool {
    id.iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b' ' || b == b'_')
}

/// `ticks * scale / rate` seconds, in microseconds, without overflow.
fn tick_us(ticks: i64, scale: u64, rate: u64) -> i64 {
    if rate == 0 {
        return 0;
    }
    let us = i128::from(ticks) * i128::from(scale) * 1_000_000 / i128::from(rate);
    us.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

fn ticks(count: u64) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

/// Read up to `n` bytes at `offset`, fewer only at the end of the source.
fn read_upto(src: &mut dyn ByteSource, offset: u64, n: usize) -> Result<Vec<u8>, DemuxError> {
    let mut buf = vec![0u8; n];
    let mut filled = 0usize;
    while filled < n {
        let got = src
            .read_at(offset.saturating_add(filled as u64), &mut buf[filled..])
            .map_err(DemuxError::Source)?;
        if got == 0 {
            break;
        }
        filled += got;
    }
    buf.truncate(filled);
    Ok(buf)
}

/// The metadata byte budget every header and index read is charged to.
struct Budget(u64);

impl Budget {
    fn charge(&mut self, bytes: u64, what: &'static str) -> Result<(), DemuxError> {
        if bytes > self.0 {
            return Err(DemuxError::Cap(what));
        }
        self.0 -= bytes;
        Ok(())
    }
}

#[derive(Default)]
struct StreamHeader {
    kind: [u8; 4],
    handler: [u8; 4],
    scale: u32,
    rate: u32,
    start: u32,
    length: u32,
    sample_size: u32,
    format: Vec<u8>,
    name: Option<String>,
    /// The OpenDML `indx` chunk body, when the stream has one.
    index: Vec<u8>,
}

#[derive(Default)]
struct Header {
    us_per_frame: u32,
    total_frames: u32,
    width: u32,
    height: u32,
    /// OpenDML `dmlh`: the frame count across every RIFF.
    dml_frames: u32,
    streams: Vec<StreamHeader>,
}

fn parse_strl(body: &[u8]) -> StreamHeader {
    let mut stream = StreamHeader::default();
    let mut pos = 0usize;
    while pos + 8 <= body.len() {
        let id = fourcc(&body[pos..]);
        let size = le32(&body[pos + 4..]) as usize;
        let start = pos + 8;
        let end = start.saturating_add(size).min(body.len());
        let data = &body[start..end];
        match &id {
            b"strh" if data.len() >= 36 => {
                stream.kind = fourcc(data);
                stream.handler = fourcc(&data[4..]);
                stream.scale = le32(&data[20..]);
                stream.rate = le32(&data[24..]);
                stream.start = le32(&data[28..]);
                stream.length = le32(&data[32..]);
                if data.len() >= 48 {
                    stream.sample_size = le32(&data[44..]);
                }
            }
            b"strf" => stream.format = data.to_vec(),
            b"strn" => {
                let text = data.split(|&b| b == 0).next().unwrap_or(&[]);
                let name = String::from_utf8_lossy(text).trim().to_string();
                if !name.is_empty() {
                    stream.name = Some(name);
                }
            }
            b"indx" => stream.index = data.to_vec(),
            _ => {}
        }
        pos = start.saturating_add(size).saturating_add(size & 1);
    }
    stream
}

fn parse_hdrl(body: &[u8], header: &mut Header) {
    let mut pos = 0usize;
    while pos + 8 <= body.len() {
        let id = fourcc(&body[pos..]);
        let size = le32(&body[pos + 4..]) as usize;
        let start = pos + 8;
        let end = start.saturating_add(size).min(body.len());
        let data = &body[start..end];
        match &id {
            b"avih" if data.len() >= 40 => {
                header.us_per_frame = le32(data);
                header.total_frames = le32(&data[16..]);
                header.width = le32(&data[32..]);
                header.height = le32(&data[36..]);
            }
            b"LIST" if data.len() >= 4 => match &data[..4] {
                b"strl" => {
                    if header.streams.len() < MAX_STREAMS {
                        header.streams.push(parse_strl(&data[4..]));
                    }
                }
                b"odml" => {
                    let inner = &data[4..];
                    if inner.len() >= 12 && &inner[..4] == b"dmlh" {
                        header.dml_frames = le32(&inner[8..]);
                    }
                }
                _ => {}
            },
            _ => {}
        }
        pos = start.saturating_add(size).saturating_add(size & 1);
    }
}

/// One sample chunk as an index states it.
#[derive(Clone, Copy, Debug)]
struct Entry {
    /// Absolute offset of the chunk header.
    offset: u64,
    size: u32,
    stream: u16,
    key: bool,
}

/// The H.264 sequence-parameter fields the slice header parse needs.
#[derive(Clone, Copy)]
struct SpsTiming {
    separate_colour_plane: bool,
    log2_max_frame_num: u32,
    poc_type: u32,
    log2_max_poc_lsb: u32,
    frame_mbs_only: bool,
}

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.pos / 8)?;
        let bit = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Some(u32::from(bit))
    }

    fn bits(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Some(v)
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0u32;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let rest = self.bits(zeros)?;
        Some(((1u64 << zeros) - 1 + u64::from(rest)).min(u64::from(u32::MAX)) as u32)
    }

    fn se(&mut self) -> Option<i64> {
        let k = i64::from(self.ue()?);
        Some(if k & 1 == 1 { (k + 1) / 2 } else { -(k / 2) })
    }
}

/// The timing fields of an SPS NAL (header byte included).
fn parse_sps_timing(nal: &[u8]) -> Option<SpsTiming> {
    let rbsp = unescape_rbsp(nal.get(1..)?);
    let mut g = Bits {
        data: &rbsp,
        pos: 0,
    };
    let profile = g.bits(8)?;
    g.bits(16)?;
    g.ue()?;
    let mut separate_colour_plane = false;
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma = g.ue()?;
        if chroma == 3 {
            separate_colour_plane = g.bit()? == 1;
        }
        g.ue()?;
        g.ue()?;
        g.bit()?;
        if g.bit()? == 1 {
            let lists = if chroma == 3 { 12 } else { 8 };
            for i in 0..lists {
                if g.bit()? == 1 {
                    let size = if i < 6 { 16 } else { 64 };
                    let mut last = 8i64;
                    let mut next = 8i64;
                    for _ in 0..size {
                        if next != 0 {
                            next = (last + g.se()? + 256).rem_euclid(256);
                        }
                        if next != 0 {
                            last = next;
                        }
                    }
                }
            }
        }
    }
    let log2_max_frame_num = g.ue()?.checked_add(4)?;
    let poc_type = g.ue()?;
    let mut log2_max_poc_lsb = 0;
    if poc_type == 0 {
        log2_max_poc_lsb = g.ue()?.checked_add(4)?;
    }
    if log2_max_frame_num > 16 || log2_max_poc_lsb > 16 {
        return None;
    }
    let mut frame_mbs_only = true;
    if poc_type != 1 {
        g.ue()?;
        g.bit()?;
        g.ue()?;
        g.ue()?;
        frame_mbs_only = g.bit()? == 1;
    }
    Some(SpsTiming {
        separate_colour_plane,
        log2_max_frame_num,
        poc_type,
        log2_max_poc_lsb,
        frame_mbs_only,
    })
}

/// Places H.264 pictures in presentation order. AVI keeps decode order
/// only, and a decoder hands a picture out with the time of the AU it
/// came in, so a stream with B-frames would otherwise play its pictures
/// in the wrong slots. The picture order count, relative to the last IDR,
/// says how many frame slots each picture sits after it.
#[derive(Default)]
struct PocClock {
    sps: Option<SpsTiming>,
    prev_msb: i64,
    prev_lsb: i64,
    /// Decode slot and POC of the picture the placement counts from.
    anchor: Option<(i64, i64)>,
    /// POC units per frame: 2 for frame-coded streams, 1 when the stream
    /// shows odd counts.
    step: i64,
}

impl PocClock {
    fn reset(&mut self) {
        self.prev_msb = 0;
        self.prev_lsb = 0;
        self.anchor = None;
    }

    /// The presentation slot of the AU decoded in `slot`, or `slot` itself
    /// where the stream does not say.
    fn place(&mut self, annexb: &[u8], slot: i64) -> i64 {
        for nal in nal_units(annexb) {
            if nal.is_empty() {
                continue;
            }
            match h264_nal_type(nal[0]) {
                7 => {
                    if let Some(sps) = parse_sps_timing(nal) {
                        self.sps = Some(sps);
                    }
                }
                1 | 5 => return self.place_slice(nal, slot).unwrap_or(slot),
                _ => {}
            }
        }
        slot
    }

    fn place_slice(&mut self, nal: &[u8], slot: i64) -> Option<i64> {
        let sps = self.sps?;
        if sps.poc_type != 0 {
            // Type 2 is output order by definition; type 1 is rare enough
            // to be left in decode order.
            return None;
        }
        let idr = h264_nal_type(nal[0]) == 5;
        let reference = (nal[0] >> 5) & 3 != 0;
        let head = &nal[1..nal.len().min(48)];
        let rbsp = unescape_rbsp(head);
        let mut g = Bits {
            data: &rbsp,
            pos: 0,
        };
        g.ue()?;
        g.ue()?;
        g.ue()?;
        if sps.separate_colour_plane {
            g.bits(2)?;
        }
        g.bits(sps.log2_max_frame_num)?;
        if !sps.frame_mbs_only && g.bit()? == 1 {
            // Field pictures pair up into one slot; not placed.
            return None;
        }
        if idr {
            g.ue()?;
        }
        let lsb = i64::from(g.bits(sps.log2_max_poc_lsb)?);
        let max = 1i64 << sps.log2_max_poc_lsb;
        if idr {
            self.prev_msb = 0;
            self.prev_lsb = 0;
        }
        let msb = if lsb < self.prev_lsb && self.prev_lsb - lsb >= max / 2 {
            self.prev_msb + max
        } else if lsb > self.prev_lsb && lsb - self.prev_lsb > max / 2 {
            self.prev_msb - max
        } else {
            self.prev_msb
        };
        let poc = msb + lsb;
        if reference {
            self.prev_msb = msb;
            self.prev_lsb = lsb;
        }
        if idr || self.anchor.is_none() {
            self.anchor = Some((slot, poc));
        }
        let (anchor_slot, anchor_poc) = self.anchor?;
        let delta = poc - anchor_poc;
        if self.step == 0 {
            self.step = 2;
        }
        if delta % self.step != 0 {
            self.step = 1;
        }
        let placed = anchor_slot + delta / self.step;
        ((placed - slot).abs() <= MAX_REORDER_SLOTS).then_some(placed)
    }
}

struct VideoTrack {
    stream: u16,
    track: TrackId,
    codec: VideoCodec,
    scale: u64,
    rate: u64,
    start: i64,
    /// Frames counted so far, empty (dropped-frame) chunks included.
    frames: u64,
    /// The stored record when the chunks are length-prefixed rather than
    /// Annex B.
    config: Option<AvcConfig>,
    /// Parameter sets from the stream format, in Annex B, put in front of a
    /// keyframe that does not carry its own.
    prefix: Vec<u8>,
    poc: Option<PocClock>,
}

impl VideoTrack {
    fn time(&self, slot: i64) -> MediaTime {
        MediaTime::from_micros(tick_us(
            slot.saturating_add(self.start),
            self.scale,
            self.rate,
        ))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AudioKind {
    Pcm {
        frame_bytes: usize,
    },
    Mp3,
    /// Raw AAC frames, one per chunk; a chunk that turns out to hold ADTS
    /// is read as ADTS.
    Aac,
    Adts,
}

struct AudioTrack {
    stream: u16,
    track: TrackId,
    kind: AudioKind,
    sample_rate: u32,
    /// The rate the AU timeline counts in: the AAC core rate, which an
    /// SBR stream's output doubles.
    clock_rate: u32,
    channels: u32,
    scale: u64,
    rate: u64,
    sample_size: u64,
    start: i64,
    codec_private: Vec<u8>,
    chunks: u64,
    bytes: u64,
    /// Where the samples counted in `samples` begin.
    anchor_us: i64,
    samples: u64,
    carry: Vec<u8>,
}

impl AudioTrack {
    fn codec(&self) -> AudioCodec {
        match self.kind {
            AudioKind::Pcm { .. } => AudioCodec::Pcm,
            AudioKind::Mp3 => AudioCodec::Mp3,
            AudioKind::Aac | AudioKind::Adts => AudioCodec::Aac,
        }
    }

    /// Start time of the chunk after `chunks` chunks and `bytes` bytes.
    fn chunk_time(&self, chunks: u64, bytes: u64) -> i64 {
        let start = tick_us(self.start, self.scale, self.rate);
        let at = match self.kind {
            AudioKind::Pcm { frame_bytes } => {
                let frames = bytes / frame_bytes as u64;
                tick_us(ticks(frames), 1, u64::from(self.sample_rate))
            }
            _ if self.sample_size > 0 => {
                tick_us(ticks(bytes / self.sample_size), self.scale, self.rate)
            }
            _ => tick_us(ticks(chunks), self.scale, self.rate),
        };
        start.saturating_add(at)
    }

    fn pts(&self) -> MediaTime {
        let rate = u64::from(self.clock_rate.max(1));
        MediaTime::from_micros(
            self.anchor_us
                .saturating_add(tick_us(ticks(self.samples), 1, rate)),
        )
    }

    fn reanchor(&mut self) {
        self.anchor_us = self.chunk_time(self.chunks, self.bytes);
        self.samples = 0;
        self.carry.clear();
    }
}

/// What a WAVEFORMATEX names, or why it cannot be played.
fn audio_kind(format: &[u8]) -> Result<(AudioKind, u32, u32, u32, Vec<u8>), String> {
    if format.len() < 16 {
        return Err("audio stream without a usable format".into());
    }
    let mut tag = le16(format);
    let channels = u32::from(le16(&format[2..]));
    let sample_rate = le32(&format[4..]);
    let block_align = le16(&format[12..]);
    let bits = le16(&format[14..]);
    let extra_len = if format.len() >= 18 {
        usize::from(le16(&format[16..]))
    } else {
        0
    };
    let extra = format.get(18..).unwrap_or(&[]);
    let extra = &extra[..extra.len().min(extra_len)];
    if tag == WAVE_FORMAT_EXTENSIBLE && extra.len() >= 8 {
        tag = le16(&extra[6..]);
    }
    match tag {
        WAVE_FORMAT_PCM | WAVE_FORMAT_IEEE_FLOAT => {
            let code = match (tag, bits) {
                (WAVE_FORMAT_PCM, 8) => PCM_U8,
                (WAVE_FORMAT_PCM, 16) => PCM_16,
                (WAVE_FORMAT_PCM, 24) => PCM_24,
                (WAVE_FORMAT_PCM, 32) => PCM_32,
                (WAVE_FORMAT_IEEE_FLOAT, 32) => PCM_F32,
                (WAVE_FORMAT_IEEE_FLOAT, 64) => PCM_F64,
                _ => return Err(format!("PCM audio at {bits} bits is not supported")),
            };
            if !(1..=8).contains(&channels)
                || !PCM_RATES.contains(&sample_rate)
                || u32::from(block_align) != channels * u32::from(bits / 8)
            {
                return Err(format!(
                    "PCM audio with {channels} channels at {sample_rate} Hz is not supported"
                ));
            }
            Ok((
                AudioKind::Pcm {
                    frame_bytes: usize::from(block_align),
                },
                sample_rate,
                sample_rate,
                channels,
                vec![0, code, 1],
            ))
        }
        WAVE_FORMAT_MPEGLAYER3 => {
            if !(1..=2).contains(&channels) || !(8_000..=48_000).contains(&sample_rate) {
                return Err(format!(
                    "MP3 audio with {channels} channels at {sample_rate} Hz is not supported"
                ));
            }
            Ok((
                AudioKind::Mp3,
                sample_rate,
                sample_rate,
                channels,
                Vec::new(),
            ))
        }
        WAVE_FORMAT_AAC
        | WAVE_FORMAT_MPEG_ADTS_AAC
        | WAVE_FORMAT_MPEG_HEAAC
        | WAVE_FORMAT_FAAD_AAC => {
            let (adts, stored) = match tag {
                WAVE_FORMAT_MPEG_HEAAC if extra.len() >= 12 => {
                    (le16(extra) == 1, extra[12..].to_vec())
                }
                WAVE_FORMAT_AAC => (false, extra.to_vec()),
                _ => (true, Vec::new()),
            };
            let config = match stored.is_empty() {
                false => stored,
                true => {
                    let channel_config = if channels == 8 { 7 } else { channels as u8 };
                    build_asc(2, sample_rate, channel_config).to_vec()
                }
            };
            let Some(parsed) = parse_asc(&config) else {
                return Err("AAC audio without a readable AudioSpecificConfig".into());
            };
            if !(1..=4).contains(&parsed.object_type) {
                return Err(format!(
                    "AAC object type {} is not supported",
                    parsed.object_type
                ));
            }
            if parsed.channel_config < 1 || parsed.channel_config > 6 {
                return Err(format!(
                    "AAC channel configuration {} is not supported",
                    parsed.channel_config
                ));
            }
            let kind = if adts {
                AudioKind::Adts
            } else {
                AudioKind::Aac
            };
            Ok((
                kind,
                parsed.output_rate,
                parsed.core_rate,
                u32::from(parsed.channels()),
                config,
            ))
        }
        WAVE_FORMAT_MPEG => Err("MPEG-1 Layer I/II audio is not supported".into()),
        0x2000 => Err("AC-3 audio is not supported".into()),
        0x2001 => Err("DTS audio is not supported".into()),
        other => Err(format!("audio format 0x{other:04X} is not supported")),
    }
}

/// The video codec a FourCC names.
fn video_codec(cc: [u8; 4]) -> Option<VideoCodec> {
    let upper = cc.map(|b| b.to_ascii_uppercase());
    match &upper {
        b"H264" | b"X264" | b"AVC1" | b"DAVC" | b"VSSH" | b"Q264" | b"V264" | b"GAVC" => {
            Some(VideoCodec::H264)
        }
        b"HEVC" | b"H265" | b"X265" | b"HEV1" | b"HVC1" => Some(VideoCodec::H265),
        b"VP80" => Some(VideoCodec::Vp8),
        b"VP90" => Some(VideoCodec::Vp9),
        b"AV01" => Some(VideoCodec::Av1),
        b"MJPG" => Some(VideoCodec::Mjpeg),
        _ => None,
    }
}

fn starts_annex_b(data: &[u8]) -> bool {
    data.starts_with(&[0, 0, 1]) || data.starts_with(&[0, 0, 0, 1])
}

fn param_sets_annex_b(config: &AvcConfig) -> Vec<u8> {
    let mut out = Vec::new();
    for ps in config.sps.iter().chain(config.pps.iter()) {
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(ps);
    }
    out
}

/// Whether the head of a video chunk is a sync point, for an index built
/// by walking (which reads no more of each chunk than this).
fn sniff_key(codec: VideoCodec, head: &[u8]) -> bool {
    match codec {
        VideoCodec::H264 => {
            nal_units(head).any(|nal| !nal.is_empty() && matches!(h264_nal_type(nal[0]), 5 | 7))
                || (!starts_annex_b(head) && head.len() > 4 && matches!(head[4] & 0x1F, 5 | 7))
        }
        VideoCodec::H265 => nal_units(head)
            .any(|nal| !nal.is_empty() && matches!(h265_nal_type(nal[0]), 16..=23 | 32)),
        VideoCodec::Vp8 => head.first().is_some_and(|b| b & 1 == 0),
        VideoCodec::Vp9 => vp9_key(head),
        // A temporal unit that opens with a sequence header.
        VideoCodec::Av1 => head.iter().take(4).any(|b| (b >> 3) & 0xF == 1),
        VideoCodec::Mjpeg => true,
    }
}

fn vp9_key(head: &[u8]) -> bool {
    let mut g = Bits { data: head, pos: 0 };
    let Some(marker) = g.bits(2) else {
        return false;
    };
    if marker != 2 {
        return false;
    }
    let low = g.bit().unwrap_or(0);
    let high = g.bit().unwrap_or(0);
    if (high << 1 | low) == 3 && g.bit().is_none() {
        return false;
    }
    if g.bit() != Some(0) {
        // show_existing_frame.
        return false;
    }
    g.bit() == Some(0)
}

pub struct AviDemuxer {
    reader: SeqReader,
    generation: Generation,
    limits: DemuxLimits,
    seekable: bool,
    /// Absolute offset of the first chunk in the first `movi` list.
    movi_data: u64,
    index: Vec<Entry>,
    /// Whether `index` came from the file or still has to be walked.
    indexed: bool,
    video: Option<VideoTrack>,
    audio: Option<AudioTrack>,
    duration: Option<MediaTime>,
    pending: VecDeque<StreamEvent>,
    notes: Vec<String>,
    refusals: Vec<String>,
    audio_tracks: Vec<AudioTrackInfo>,
    ended: bool,
}

impl AviDemuxer {
    pub fn open(
        src: Box<dyn ByteSource>,
        limits: DemuxLimits,
        generation: Generation,
    ) -> Result<Self, DemuxError> {
        Self::open_with(src, limits, generation, &DemuxOptions::default())
    }

    pub fn open_with(
        mut src: Box<dyn ByteSource>,
        limits: DemuxLimits,
        generation: Generation,
        options: &DemuxOptions,
    ) -> Result<Self, DemuxError> {
        let size = src.size().map_err(DemuxError::Source)?;
        let seekable = size.is_some();
        let mut budget = Budget(limits.max_metadata_bytes);

        let head = read_upto(src.as_mut(), 0, 12)?;
        if head.len() < 12 || &head[..4] != b"RIFF" || &head[8..12] != b"AVI " {
            return Err(DemuxError::Parse("not a RIFF/AVI stream".into()));
        }

        let mut header = Header::default();
        let mut have_hdrl = false;
        let mut pos = 12u64;
        let movi = loop {
            budget.charge(12, "AVI chunk walk")?;
            let chunk = read_upto(src.as_mut(), pos, 12)?;
            if chunk.len() < 8 {
                return Err(DemuxError::Parse("AVI ended before its movi list".into()));
            }
            let id = fourcc(&chunk);
            let len = u64::from(le32(&chunk[4..]));
            if &id == b"LIST" && chunk.len() >= 12 {
                match &chunk[8..12] {
                    b"hdrl" if !have_hdrl => {
                        let body_len = len.saturating_sub(4);
                        budget.charge(body_len, "AVI header list")?;
                        let body = read_upto(src.as_mut(), pos + 12, body_len as usize)?;
                        parse_hdrl(&body, &mut header);
                        have_hdrl = true;
                    }
                    b"movi" => break (pos, len),
                    _ => {}
                }
            }
            pos = pos.saturating_add(8).saturating_add(len + (len & 1));
            if size.is_some_and(|size| pos >= size) {
                return Err(DemuxError::Parse("AVI without a movi list".into()));
            }
        };
        if !have_hdrl || header.streams.is_empty() {
            return Err(DemuxError::Parse("AVI without a stream header list".into()));
        }
        let (movi_pos, movi_len) = movi;
        let movi_data = movi_pos + 12;

        let mut notes = Vec::new();
        let mut index = None;
        if let Some(size) = size {
            match load_index(
                src.as_mut(),
                size,
                &header,
                movi_pos,
                movi_len,
                &mut budget,
                &mut notes,
            ) {
                Ok(loaded) => index = loaded,
                Err(DemuxError::Cap(what)) => {
                    push_note(&mut notes, || format!("AVI index ignored ({what})"));
                }
                Err(e) => return Err(e),
            }
        }

        let mut this = Self {
            reader: SeqReader::new(src),
            generation,
            limits,
            seekable,
            movi_data,
            indexed: index.is_some(),
            index: index.unwrap_or_default(),
            video: None,
            audio: None,
            duration: None,
            pending: VecDeque::new(),
            notes,
            refusals: Vec::new(),
            audio_tracks: Vec::new(),
            ended: false,
        };
        this.select_tracks(&header, options);
        if this.video.is_none() && this.audio.is_none() {
            if !this.refusals.is_empty() {
                return Err(DemuxError::Refused(this.refusals.join("; ")));
            }
            return Err(DemuxError::Unsupported(
                "no recognised video or audio stream in the AVI file",
            ));
        }

        this.reader.reposition(movi_data);
        this.duration = this.stated_duration(&header);

        if let Some(video) = &this.video {
            let format = this.video_format(video, &header);
            this.pending
                .push_back(StreamEvent::Format(video.track, format));
        }
        if let Some(audio) = &this.audio {
            this.pending.push_back(StreamEvent::Format(
                audio.track,
                Format::Audio {
                    codec: audio.codec(),
                    sample_rate: audio.sample_rate,
                    channels: audio.channels,
                    codec_private: audio.codec_private.clone(),
                },
            ));
        }
        if let Some(audio) = &mut this.audio {
            audio.reanchor();
        }
        Ok(this)
    }

    fn video_format(&self, video: &VideoTrack, header: &Header) -> Format {
        let stream = &header.streams[usize::from(video.stream)];
        let (mut width, mut height) = if stream.format.len() >= 12 {
            (
                (le32(&stream.format[4..]) as i32).unsigned_abs(),
                (le32(&stream.format[8..]) as i32).unsigned_abs(),
            )
        } else {
            (0, 0)
        };
        if width == 0 || height == 0 || width > 16384 || height > 16384 {
            (width, height) = (header.width, header.height);
        }
        if (width == 0 || height == 0 || width > 16384 || height > 16384)
            && video.codec == VideoCodec::H264
        {
            (width, height) = nal_units(&video.prefix)
                .find(|nal| !nal.is_empty() && h264_nal_type(nal[0]) == 7)
                .and_then(sps_dimensions)
                .unwrap_or((0, 0));
        }
        Format::Video {
            codec: video.codec,
            coded_width: width,
            coded_height: height,
            display_width: width,
            display_height: height,
            quarter_turns: 0,
            codec_private: Vec::new(),
        }
    }

    fn select_tracks(&mut self, header: &Header, options: &DemuxOptions) {
        let mut offered = Vec::new();
        let mut usable: Vec<(u16, AudioKind, u32, u32, u32, Vec<u8>)> = Vec::new();
        for (i, stream) in header.streams.iter().enumerate() {
            if &stream.kind != b"auds" {
                continue;
            }
            match audio_kind(&stream.format) {
                Ok((kind, sample_rate, clock_rate, channels, private)) => {
                    let id = TrackId(i as u32 + 1);
                    let codec = match kind {
                        AudioKind::Pcm { .. } => AudioCodec::Pcm,
                        AudioKind::Mp3 => AudioCodec::Mp3,
                        AudioKind::Aac | AudioKind::Adts => AudioCodec::Aac,
                    };
                    offered.push(AudioTrackInfo {
                        id,
                        language: None,
                        label: stream.name.clone(),
                        codec,
                        sample_rate,
                        channels,
                    });
                    usable.push((i as u16, kind, sample_rate, clock_rate, channels, private));
                }
                Err(why) => {
                    push_note(&mut self.refusals, || format!("stream {i}: {why}"));
                }
            }
        }
        let chosen = if options.audio_track < usable.len() {
            options.audio_track
        } else {
            if options.audio_track != 0 {
                push_note(&mut self.notes, || {
                    format!(
                        "audio track {} requested, container has {}; using the first",
                        options.audio_track,
                        usable.len()
                    )
                });
            }
            0
        };
        if let Some((stream, kind, sample_rate, clock_rate, channels, private)) =
            usable.into_iter().nth(chosen)
        {
            let header_stream = &header.streams[usize::from(stream)];
            let (mut scale, mut rate) = (
                u64::from(header_stream.scale),
                u64::from(header_stream.rate),
            );
            if scale == 0 || rate == 0 {
                (scale, rate) = match kind {
                    AudioKind::Mp3 => (1152, u64::from(sample_rate)),
                    _ => (1024, u64::from(clock_rate)),
                };
            }
            self.audio = Some(AudioTrack {
                stream,
                track: TrackId(u32::from(stream) + 1),
                kind,
                sample_rate,
                clock_rate,
                channels,
                scale,
                rate,
                sample_size: u64::from(header_stream.sample_size),
                start: i64::from(header_stream.start),
                codec_private: private,
                chunks: 0,
                bytes: 0,
                anchor_us: 0,
                samples: 0,
                carry: Vec::new(),
            });
        }
        if offered.len() > 1 {
            self.audio_tracks = offered;
        }

        for (i, stream) in header.streams.iter().enumerate() {
            if &stream.kind != b"vids" {
                continue;
            }
            let compression = if stream.format.len() >= 20 {
                fourcc(&stream.format[16..])
            } else {
                stream.handler
            };
            let codec = video_codec(compression).or_else(|| video_codec(stream.handler));
            let Some(codec) = codec else {
                push_note(&mut self.refusals, || {
                    format!(
                        "video codec '{}' is not supported (supported in AVI: H.264, H.265, VP8, VP9, AV1, Motion JPEG)",
                        fourcc_text(compression)
                    )
                });
                continue;
            };
            if self.video.is_some() {
                push_note(&mut self.notes, || {
                    format!("stream {i}: skipped (a second video stream)")
                });
                continue;
            }
            let extra = stream.format.get(40..).unwrap_or(&[]);
            let mut config = None;
            let mut prefix = Vec::new();
            if starts_annex_b(extra) {
                prefix = extra.to_vec();
            } else if extra.first() == Some(&1) {
                let parsed = match codec {
                    VideoCodec::H264 => AvcConfig::parse(extra).ok(),
                    VideoCodec::H265 => crate::hevc::parse_hvcc(extra).ok(),
                    _ => None,
                };
                if let Some(parsed) = parsed {
                    prefix = param_sets_annex_b(&parsed);
                    config = Some(parsed);
                }
            }
            let (mut scale, mut rate) = (u64::from(stream.scale), u64::from(stream.rate));
            if scale == 0 || rate == 0 {
                (scale, rate) = if header.us_per_frame > 0 {
                    (u64::from(header.us_per_frame), 1_000_000)
                } else {
                    (1, 25)
                };
            }
            self.video = Some(VideoTrack {
                stream: i as u16,
                track: TrackId(i as u32 + 1),
                codec,
                scale,
                rate,
                start: i64::from(stream.start),
                frames: 0,
                config,
                prefix,
                poc: (codec == VideoCodec::H264).then(PocClock::default),
            });
        }
    }

    /// The duration the index, or failing it the headers, state. Gated on
    /// the seek the same way as every other container.
    fn stated_duration(&self, header: &Header) -> Option<MediaTime> {
        if !self.seekable {
            return None;
        }
        let mut longest = 0i64;
        if let Some(video) = &self.video {
            let frames = if self.indexed {
                self.index
                    .iter()
                    .filter(|e| e.stream == video.stream)
                    .count() as u64
            } else {
                let stream = &header.streams[usize::from(video.stream)];
                u64::from(
                    stream
                        .length
                        .max(header.dml_frames)
                        .max(header.total_frames),
                )
            };
            longest = longest.max(video.time(ticks(frames)).as_micros());
        }
        if let Some(audio) = &self.audio {
            let end = if self.indexed {
                let (mut chunks, mut bytes) = (0u64, 0u64);
                for e in self.index.iter().filter(|e| e.stream == audio.stream) {
                    chunks += 1;
                    bytes += u64::from(e.size);
                }
                audio.chunk_time(chunks, bytes)
            } else {
                let stream = &header.streams[usize::from(audio.stream)];
                tick_us(
                    i64::from(stream.length).saturating_add(audio.start),
                    audio.scale,
                    audio.rate,
                )
            };
            longest = longest.max(end);
        }
        (longest > 0).then(|| MediaTime::from_micros(longest))
    }

    fn wanted(&self, stream: u16) -> bool {
        self.video.as_ref().is_some_and(|v| v.stream == stream)
            || self.audio.as_ref().is_some_and(|a| a.stream == stream)
    }

    /// The next sample chunk of a selected stream, in file order: stream,
    /// chunk header offset and payload. `None` at the end of the data.
    fn next_chunk(&mut self) -> Result<Option<(u16, u64, Vec<u8>)>, DemuxError> {
        let mut skipped = 0u64;
        loop {
            let pos = self.reader.pos();
            let head = self.reader.peek(12).map_err(DemuxError::Source)?;
            if head.len() < 8 {
                return Ok(None);
            }
            let id = fourcc(head);
            let len = u64::from(le32(&head[4..]));
            let padded = len + (len & 1);
            if matches!(&id, b"RIFF" | b"LIST") {
                if head.len() < 12 {
                    return Ok(None);
                }
                if matches!(&head[8..12], b"movi" | b"rec " | b"AVIX") {
                    self.reader.consume(12);
                } else {
                    self.skip(pos, padded)?;
                }
                continue;
            }
            if let Some((stream, kind)) = stream_chunk(id) {
                if !is_sample(kind) || !self.wanted(stream) {
                    self.skip(pos, padded)?;
                    continue;
                }
                if len > self.limits.max_au_bytes {
                    return Err(DemuxError::Cap("AVI chunk size"));
                }
                let len = len as usize;
                let data = self.reader.peek(8 + len).map_err(DemuxError::Source)?;
                if data.len() < 8 + len {
                    push_note(&mut self.notes, || {
                        "dropped a truncated final AVI chunk".to_string()
                    });
                    return Ok(None);
                }
                let payload = data[8..8 + len].to_vec();
                self.skip(pos, padded)?;
                return Ok(Some((stream, pos, payload)));
            }
            if plausible_id(id) {
                self.skip(pos, padded)?;
                continue;
            }
            // Not a chunk header: a damaged stretch. Step until one shows.
            self.reader.consume(1);
            skipped += 1;
            if skipped > RESYNC_CAP {
                push_note(&mut self.notes, || {
                    format!("AVI data unreadable past offset {pos}; ended there")
                });
                return Ok(None);
            }
        }
    }

    fn skip(&mut self, pos: u64, padded: u64) -> Result<(), DemuxError> {
        let past = pos.saturating_add(8).saturating_add(padded);
        self.reader.seek_to(past).map_err(DemuxError::Source)
    }

    fn index_key(&self, offset: u64, stream: u16) -> bool {
        if !self.indexed {
            return false;
        }
        match self.index.binary_search_by_key(&offset, |e| e.offset) {
            Ok(i) => self.index[i].stream == stream && self.index[i].key,
            Err(_) => false,
        }
    }

    fn video_chunk(&mut self, offset: u64, data: Vec<u8>) -> Result<(), DemuxError> {
        let indexed_key = self
            .video
            .as_ref()
            .is_some_and(|v| self.index_key(offset, v.stream));
        let generation = self.generation;
        let Some(video) = &mut self.video else {
            return Ok(());
        };
        let slot = ticks(video.frames);
        video.frames += 1;
        if data.is_empty() {
            // A dropped frame: it holds its slot and nothing else.
            return Ok(());
        }
        let mut data = data;
        let annexb_codec = matches!(video.codec, VideoCodec::H264 | VideoCodec::H265);
        if annexb_codec
            && !starts_annex_b(&data)
            && let Some(config) = &video.config
        {
            let key = sniff_key(video.codec, &data[..data.len().min(KEY_SNIFF_BYTES)]);
            data = avc::to_annex_b(&config.sps, &config.pps, config.nal_length_size, &data, key)?;
        }
        let key = indexed_key
            || match video.codec {
                VideoCodec::H264 => media_bitstream::h264_is_keyframe(&data),
                VideoCodec::H265 => media_bitstream::h265_is_keyframe(&data),
                codec => sniff_key(codec, &data),
            };
        if key && annexb_codec && !video.prefix.is_empty() {
            let carries = nal_units(&data).any(|nal| {
                !nal.is_empty()
                    && match video.codec {
                        VideoCodec::H264 => h264_nal_type(nal[0]) == 7,
                        _ => matches!(h265_nal_type(nal[0]), 32 | 33),
                    }
            });
            if !carries {
                let mut joined = video.prefix.clone();
                joined.extend_from_slice(&data);
                data = joined;
            }
        }
        let placed = match &mut video.poc {
            Some(poc) => poc.place(&data, slot),
            None => slot,
        };
        let pts = video.time(placed);
        let dts = video.time(slot);
        self.pending.push_back(StreamEvent::Au(Au {
            track: video.track,
            data,
            pts,
            dts,
            key,
            generation,
        }));
        Ok(())
    }

    fn audio_chunk(&mut self, data: Vec<u8>) {
        let generation = self.generation;
        let Some(audio) = &mut self.audio else {
            return;
        };
        audio.chunks += 1;
        audio.bytes += data.len() as u64;
        let mut push = |audio: &mut AudioTrack, payload: Vec<u8>, samples: u64| {
            let pts = audio.pts();
            audio.samples += samples;
            self.pending.push_back(StreamEvent::Au(Au {
                track: audio.track,
                data: payload,
                pts,
                dts: pts,
                key: true,
                generation,
            }));
        };
        match audio.kind {
            AudioKind::Pcm { frame_bytes } => {
                let whole = data.len() / frame_bytes * frame_bytes;
                if whole > 0 {
                    let mut data = data;
                    data.truncate(whole);
                    push(audio, data, (whole / frame_bytes) as u64);
                }
            }
            AudioKind::Aac if !(audio.carry.is_empty() && parse_adts(&data).is_some()) => {
                if !data.is_empty() {
                    push(audio, data, 1024);
                }
            }
            AudioKind::Aac | AudioKind::Adts => {
                audio.carry.extend_from_slice(&data);
                let mut pos = 0usize;
                while pos + 7 <= audio.carry.len() {
                    match parse_adts(&audio.carry[pos..]) {
                        Some(h)
                            if h.sample_rate > 0
                                && aac_channels_from_config(h.channel_config) > 0
                                && h.frame_len > h.header_len =>
                        {
                            if pos + h.frame_len > audio.carry.len() {
                                break;
                            }
                            let frame = audio.carry[pos + h.header_len..pos + h.frame_len].to_vec();
                            pos += h.frame_len;
                            push(audio, frame, 1024);
                        }
                        _ => pos += 1,
                    }
                }
                audio.carry.drain(..pos);
                if audio.carry.len() > CARRY_CAP {
                    audio.carry.clear();
                }
            }
            AudioKind::Mp3 => {
                audio.carry.extend_from_slice(&data);
                let mut pos = 0usize;
                while pos + 4 <= audio.carry.len() {
                    match crate::mp3::frame_layout(&audio.carry[pos..]) {
                        Some((len, samples, rate, _)) if rate == audio.sample_rate => {
                            if pos + len > audio.carry.len() {
                                break;
                            }
                            let frame = audio.carry[pos..pos + len].to_vec();
                            pos += len;
                            push(audio, frame, u64::from(samples));
                        }
                        _ => pos += 1,
                    }
                }
                audio.carry.drain(..pos);
                if audio.carry.len() > CARRY_CAP {
                    audio.carry.clear();
                }
            }
        }
    }

    /// Build the index by walking the chunk headers, for a file that has
    /// none. Paid on the first seek rather than at open, so playback from
    /// the start never waits for it.
    fn walk_index(&mut self) -> Result<(), DemuxError> {
        let resume = self.reader.pos();
        self.reader.reposition(self.movi_data);
        let mut entries = Vec::new();
        let mut budget = Budget(self.limits.max_metadata_bytes);
        let video = self.video.as_ref().map(|v| (v.stream, v.codec));
        let mut skipped = 0u64;
        loop {
            let pos = self.reader.pos();
            let head = self.reader.peek(12).map_err(DemuxError::Source)?;
            if head.len() < 8 {
                break;
            }
            let id = fourcc(head);
            let len = u64::from(le32(&head[4..]));
            let padded = len + (len & 1);
            if matches!(&id, b"RIFF" | b"LIST") {
                if head.len() < 12 {
                    break;
                }
                if matches!(&head[8..12], b"movi" | b"rec " | b"AVIX") {
                    self.reader.consume(12);
                } else {
                    self.skip(pos, padded)?;
                }
                continue;
            }
            if let Some((stream, kind)) = stream_chunk(id) {
                if is_sample(kind) && self.wanted(stream) {
                    budget.charge(16, "AVI index walk")?;
                    if entries.len() >= MAX_INDEX_ENTRIES {
                        return Err(DemuxError::Cap("AVI index entries"));
                    }
                    let key = match video {
                        Some((v, codec)) if v == stream && len > 0 => {
                            let want = 8 + (len as usize).min(KEY_SNIFF_BYTES);
                            let head = self.reader.peek(want).map_err(DemuxError::Source)?;
                            let end = head.len().min(want);
                            sniff_key(codec, head.get(8..end).unwrap_or(&[]))
                        }
                        Some((v, _)) if v == stream => false,
                        _ => true,
                    };
                    entries.push(Entry {
                        offset: pos,
                        size: len as u32,
                        stream,
                        key,
                    });
                }
                self.skip(pos, padded)?;
                continue;
            }
            if plausible_id(id) {
                self.skip(pos, padded)?;
                continue;
            }
            self.reader.consume(1);
            skipped += 1;
            if skipped > RESYNC_CAP {
                break;
            }
        }
        self.index = entries;
        self.indexed = true;
        self.reader.reposition(resume);
        Ok(())
    }
}

/// Load the file's own index: the OpenDML indexes where any stream has
/// one (they reach into the `AVIX` continuations), `idx1` otherwise.
/// `None` when the file carries neither, or one that does not line up
/// with the data.
fn load_index(
    src: &mut dyn ByteSource,
    size: u64,
    header: &Header,
    movi_pos: u64,
    movi_len: u64,
    budget: &mut Budget,
    notes: &mut Vec<String>,
) -> Result<Option<Vec<Entry>>, DemuxError> {
    let mut entries = Vec::new();
    let mut odml = false;
    for (stream, info) in header.streams.iter().enumerate() {
        if info.index.len() < 24 {
            continue;
        }
        odml = true;
        read_odml_index(src, size, &info.index, stream as u16, budget, &mut entries)?;
    }
    if odml && !entries.is_empty() {
        entries.sort_by_key(|e| e.offset);
        return Ok(Some(entries));
    }

    let idx1 = movi_pos
        .saturating_add(8)
        .saturating_add(movi_len + (movi_len & 1));
    if movi_len < 4 || idx1.saturating_add(8) > size {
        return Ok(None);
    }
    let head = read_upto(src, idx1, 8)?;
    if head.len() < 8 || &head[..4] != b"idx1" {
        return Ok(None);
    }
    let len = u64::from(le32(&head[4..])).min(size - idx1 - 8);
    let count = (len / 16) as usize;
    if count > MAX_INDEX_ENTRIES {
        return Err(DemuxError::Cap("AVI index entries"));
    }
    budget.charge(len, "AVI index")?;
    let body = read_upto(src, idx1 + 8, count * 16)?;

    // Offsets count from the `movi` FourCC in most files and from the
    // start of the file in some; the first sample entry says which.
    let mut base = None;
    for raw in body.as_chunks::<16>().0 {
        let id = fourcc(raw);
        if stream_chunk(id).is_none() {
            continue;
        }
        let offset = u64::from(le32(&raw[8..]));
        for candidate in [movi_pos + 8, 0] {
            let at = candidate.saturating_add(offset);
            if read_upto(src, at, 4)?.as_slice() == id {
                base = Some(candidate);
                break;
            }
        }
        break;
    }
    let Some(base) = base else {
        push_note(notes, || {
            "AVI index does not match the data; ignored".to_string()
        });
        return Ok(None);
    };
    for raw in body.as_chunks::<16>().0 {
        let Some((stream, kind)) = stream_chunk(fourcc(raw)) else {
            continue;
        };
        if !is_sample(kind) {
            continue;
        }
        entries.push(Entry {
            offset: base.saturating_add(u64::from(le32(&raw[8..]))),
            size: le32(&raw[12..]),
            stream,
            key: le32(&raw[4..]) & AVIIF_KEYFRAME != 0,
        });
    }
    entries.sort_by_key(|e| e.offset);
    Ok((!entries.is_empty()).then_some(entries))
}

/// An OpenDML `indx`: a super index of `ix##` standard indexes, or (rarely)
/// a standard index inline.
fn read_odml_index(
    src: &mut dyn ByteSource,
    size: u64,
    indx: &[u8],
    stream: u16,
    budget: &mut Budget,
    entries: &mut Vec<Entry>,
) -> Result<(), DemuxError> {
    let longs = usize::from(le16(indx)).max(1);
    let kind = indx[3];
    let in_use = le32(&indx[4..]) as usize;
    if kind == 1 {
        return read_std_index(indx, stream, entries);
    }
    if kind != 0 || longs < 4 {
        return Ok(());
    }
    let stride = longs * 4;
    for i in 0..in_use {
        let Some(raw) = indx.get(24 + i * stride..24 + (i + 1) * stride) else {
            break;
        };
        let offset = le64(raw);
        let len = u64::from(le32(&raw[8..]));
        if offset >= size || len < 32 {
            continue;
        }
        let len = len.min(size - offset);
        budget.charge(len, "AVI OpenDML index")?;
        let chunk = read_upto(src, offset, len as usize)?;
        if chunk.len() < 32 || !(chunk[0] == b'i' && chunk[1] == b'x') {
            continue;
        }
        read_std_index(&chunk[8..], stream, entries)?;
    }
    Ok(())
}

fn read_std_index(ix: &[u8], stream: u16, entries: &mut Vec<Entry>) -> Result<(), DemuxError> {
    if ix.len() < 24 || ix[3] != 1 {
        return Ok(());
    }
    let longs = usize::from(le16(ix)).max(2);
    let in_use = le32(&ix[4..]) as usize;
    let Some((_, kind)) = stream_chunk(fourcc(&ix[8..])) else {
        return Ok(());
    };
    if !is_sample(kind) {
        return Ok(());
    }
    let base = le64(&ix[12..]);
    let stride = longs * 4;
    for i in 0..in_use {
        let Some(raw) = ix.get(24 + i * stride..24 + (i + 1) * stride) else {
            break;
        };
        if entries.len() >= MAX_INDEX_ENTRIES {
            return Err(DemuxError::Cap("AVI index entries"));
        }
        let size = le32(&raw[4..]);
        entries.push(Entry {
            // The entry points at the payload; the walk works in headers.
            offset: base.saturating_add(u64::from(le32(raw))).saturating_sub(8),
            size: size & 0x7FFF_FFFF,
            stream,
            key: size & 0x8000_0000 == 0,
        });
    }
    Ok(())
}

impl Demuxer for AviDemuxer {
    fn next_event(&mut self) -> Result<StreamEvent, DemuxError> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Ok(event);
            }
            if self.ended {
                return Ok(StreamEvent::Eos(EosReason::Natural));
            }
            let Some((stream, offset, data)) = self.next_chunk()? else {
                self.ended = true;
                continue;
            };
            if self.video.as_ref().is_some_and(|v| v.stream == stream) {
                self.video_chunk(offset, data)?;
            } else {
                self.audio_chunk(data);
            }
        }
    }

    fn seek(&mut self, target: MediaTime, generation: Generation) -> Result<MediaTime, DemuxError> {
        if !self.seekable {
            return Err(DemuxError::Unsupported("seek on a streaming AVI source"));
        }
        if !self.indexed {
            self.walk_index()?;
        }
        let target_us = target.as_micros().max(0);
        let video_stream = self.video.as_ref().map(|v| v.stream);
        let audio_stream = self.audio.as_ref().map(|a| a.stream);

        // One pass in file order: the landing entry, and how many frames,
        // chunks and bytes each selected stream has behind it there.
        let mut frames = 0u64;
        let (mut chunks, mut bytes) = (0u64, 0u64);
        let mut land: Option<(usize, u64, u64, u64)> = None;
        for (i, e) in self.index.iter().enumerate() {
            if Some(e.stream) == video_stream {
                let video = self.video.as_ref().expect("video stream selected");
                let at = video.time(ticks(frames)).as_micros();
                if at > target_us && land.is_some() {
                    break;
                }
                if e.key || land.is_none() {
                    land = Some((i, frames, chunks, bytes));
                }
                frames += 1;
            } else if Some(e.stream) == audio_stream {
                if video_stream.is_none() {
                    let audio = self.audio.as_ref().expect("audio stream selected");
                    if audio.chunk_time(chunks, bytes) > target_us && land.is_some() {
                        break;
                    }
                    land = Some((i, frames, chunks, bytes));
                }
                chunks += 1;
                bytes += u64::from(e.size);
            }
        }
        let Some((i, frames, chunks, bytes)) = land else {
            return Err(DemuxError::Unsupported("seek in an AVI without samples"));
        };

        self.reader.reposition(self.index[i].offset);
        self.generation = generation;
        self.pending.clear();
        self.ended = false;
        let mut landed = target;
        if let Some(video) = &mut self.video {
            video.frames = frames;
            if let Some(poc) = &mut video.poc {
                poc.reset();
            }
            landed = video.time(ticks(frames));
        }
        if let Some(audio) = &mut self.audio {
            audio.chunks = chunks;
            audio.bytes = bytes;
            audio.reanchor();
            if self.video.is_none() {
                landed = MediaTime::from_micros(audio.anchor_us);
            }
        }
        Ok(landed)
    }

    fn duration(&self) -> Option<MediaTime> {
        self.duration
    }

    fn video_track(&self) -> Option<TrackId> {
        self.video.as_ref().map(|v| v.track)
    }

    fn audio_track(&self) -> Option<TrackId> {
        self.audio.as_ref().map(|a| a.track)
    }

    fn audio_tracks(&self) -> Vec<AudioTrackInfo> {
        self.audio_tracks.clone()
    }

    fn take_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }

    fn take_refusals(&mut self) -> Vec<String> {
        std::mem::take(&mut self.refusals)
    }
}
