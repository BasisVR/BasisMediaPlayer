//! AVI demuxer rows: sniffed routing, the committed fixtures (H.264 with
//! B-frames placed by picture order against the MP4 they were copied from,
//! MP3 cut back into frames, raw AAC, PCM), the three index forms and the
//! index-less walk, keyframe-clean seeks, refusals, and damaged input.

use media_clock::{Generation, MediaTime};
use media_demux::{
    Au, AudioCodec, AviDemuxer, ContainerKind, DemuxError, DemuxLimits, Demuxer, Format, MemSource,
    Mp4Demuxer, StreamEvent, TrackId, VideoCodec, open_auto, sniff_container,
};

fn fixture(name: &str) -> Vec<u8> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/");
    std::fs::read(format!("{path}{name}")).expect("fixture readable")
}

#[derive(Default)]
struct Run {
    formats: Vec<(TrackId, Format)>,
    video: Vec<Au>,
    audio: Vec<Au>,
}

fn drain(demuxer: &mut dyn Demuxer) -> Run {
    let mut run = Run::default();
    let video = demuxer.video_track();
    for _ in 0..1_000_000 {
        match demuxer.next_event().expect("event") {
            StreamEvent::Format(id, f) => run.formats.push((id, f)),
            StreamEvent::Au(au) if Some(au.track) == video => run.video.push(au),
            StreamEvent::Au(au) => run.audio.push(au),
            StreamEvent::Eos(_) => return run,
            _ => {}
        }
    }
    panic!("no end of stream");
}

fn open(bytes: Vec<u8>) -> Box<dyn Demuxer> {
    open_auto(
        Box::new(MemSource(bytes)),
        DemuxLimits::default(),
        Generation(0),
    )
    .expect("open")
}

/// Builds an AVI around the given chunks.
mod build {
    pub struct Stream {
        pub kind: &'static [u8; 4],
        pub scale: u32,
        pub rate: u32,
        pub sample_size: u32,
        pub format: Vec<u8>,
    }

    #[derive(Clone, Copy, PartialEq)]
    pub enum Index {
        None,
        Relative,
        Absolute,
        OpenDml,
    }

    fn chunk(id: &[u8], body: &[u8]) -> Vec<u8> {
        let mut v = id.to_vec();
        v.extend_from_slice(&(body.len() as u32).to_le_bytes());
        v.extend_from_slice(body);
        if body.len() % 2 == 1 {
            v.push(0);
        }
        v
    }

    fn list(kind: &[u8], body: &[u8]) -> Vec<u8> {
        let mut inner = kind.to_vec();
        inner.extend_from_slice(body);
        chunk(b"LIST", &inner)
    }

    pub fn pcm_format(rate: u32, channels: u16) -> Vec<u8> {
        let align = channels * 2;
        let mut f = Vec::new();
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&channels.to_le_bytes());
        f.extend_from_slice(&rate.to_le_bytes());
        f.extend_from_slice(&(rate * u32::from(align)).to_le_bytes());
        f.extend_from_slice(&align.to_le_bytes());
        f.extend_from_slice(&16u16.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f
    }

    pub fn bitmap(width: u32, height: u32, compression: &[u8; 4]) -> Vec<u8> {
        let mut f = Vec::new();
        f.extend_from_slice(&40u32.to_le_bytes());
        f.extend_from_slice(&width.to_le_bytes());
        f.extend_from_slice(&height.to_le_bytes());
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&24u16.to_le_bytes());
        f.extend_from_slice(compression);
        f.extend_from_slice(&[0u8; 20]);
        f
    }

    /// `chunks`: stream number, keyframe, payload, in file order.
    pub fn avi(streams: &[Stream], chunks: &[(u16, bool, Vec<u8>)], index: Index) -> Vec<u8> {
        let mut hdrl = Vec::new();
        let mut avih = vec![0u8; 56];
        avih[24..28].copy_from_slice(&(streams.len() as u32).to_le_bytes());
        hdrl.extend(chunk(b"avih", &avih));
        // Placeholder super-index sizes are fixed so the movi offset is
        // known before the indexes are written.
        let super_len = 24 + 16;
        for (n, s) in streams.iter().enumerate() {
            let mine = chunks.iter().filter(|c| usize::from(c.0) == n);
            let bytes: u32 = mine.clone().map(|c| c.2.len() as u32).sum();
            let length = bytes
                .checked_div(s.sample_size)
                .unwrap_or_else(|| mine.count() as u32);
            let mut strh = vec![0u8; 56];
            strh[32..36].copy_from_slice(&length.to_le_bytes());
            strh[..4].copy_from_slice(s.kind);
            strh[20..24].copy_from_slice(&s.scale.to_le_bytes());
            strh[24..28].copy_from_slice(&s.rate.to_le_bytes());
            strh[44..48].copy_from_slice(&s.sample_size.to_le_bytes());
            let mut strl = chunk(b"strh", &strh);
            strl.extend(chunk(b"strf", &s.format));
            if index == Index::OpenDml {
                strl.extend(chunk(b"indx", &vec![0u8; super_len]));
            }
            hdrl.extend(list(b"strl", &strl));
        }
        let hdrl = list(b"hdrl", &hdrl);
        let movi_pos = 12 + hdrl.len() as u64;

        let tag =
            |stream: u16, kind: &str| -> Vec<u8> { format!("{stream:02}{kind}").into_bytes() };
        let mut movi = Vec::new();
        let mut placed = Vec::new();
        for (stream, key, payload) in chunks {
            let kind = if streams[usize::from(*stream)].kind == b"vids" {
                "dc"
            } else {
                "wb"
            };
            placed.push((
                *stream,
                *key,
                movi_pos + 12 + movi.len() as u64,
                payload.len(),
            ));
            movi.extend(chunk(&tag(*stream, kind), payload));
        }
        let mut ix_chunks = Vec::new();
        let mut supers = Vec::new();
        if index == Index::OpenDml {
            let mut at = movi_pos + 12 + movi.len() as u64;
            for (n, s) in streams.iter().enumerate() {
                let kind = if s.kind == b"vids" { "dc" } else { "wb" };
                let mine: Vec<_> = placed.iter().filter(|p| usize::from(p.0) == n).collect();
                let mut ix = Vec::new();
                ix.extend_from_slice(&2u16.to_le_bytes());
                ix.push(0);
                ix.push(1);
                ix.extend_from_slice(&(mine.len() as u32).to_le_bytes());
                ix.extend(tag(n as u16, kind));
                ix.extend_from_slice(&0u64.to_le_bytes());
                ix.extend_from_slice(&0u32.to_le_bytes());
                for (_, key, offset, len) in &mine {
                    ix.extend_from_slice(&((*offset + 8) as u32).to_le_bytes());
                    let flag = if *key { 0 } else { 0x8000_0000u32 };
                    ix.extend_from_slice(&((*len as u32) | flag).to_le_bytes());
                }
                let body = chunk(format!("ix{n:02}").as_bytes(), &ix);
                let mut sup = Vec::new();
                sup.extend_from_slice(&4u16.to_le_bytes());
                sup.push(0);
                sup.push(0);
                sup.extend_from_slice(&1u32.to_le_bytes());
                sup.extend(tag(n as u16, kind));
                sup.extend_from_slice(&[0u8; 12]);
                sup.extend_from_slice(&at.to_le_bytes());
                sup.extend_from_slice(&(body.len() as u32).to_le_bytes());
                sup.extend_from_slice(&0u32.to_le_bytes());
                at += body.len() as u64;
                ix_chunks.extend(body);
                supers.push(sup);
            }
        }
        movi.extend(ix_chunks);
        let movi = list(b"movi", &movi);

        let mut body = b"AVI ".to_vec();
        body.extend(&hdrl);
        body.extend(&movi);
        if matches!(index, Index::Relative | Index::Absolute) {
            let mut idx = Vec::new();
            for (stream, key, offset, len) in &placed {
                let kind = if streams[usize::from(*stream)].kind == b"vids" {
                    "dc"
                } else {
                    "wb"
                };
                idx.extend(tag(*stream, kind));
                idx.extend_from_slice(&(if *key { 0x10u32 } else { 0 }).to_le_bytes());
                let stated = match index {
                    Index::Relative => offset - (movi_pos + 8),
                    _ => *offset,
                };
                idx.extend_from_slice(&(stated as u32).to_le_bytes());
                idx.extend_from_slice(&(*len as u32).to_le_bytes());
            }
            body.extend(chunk(b"idx1", &idx));
        }
        let mut file = chunk(b"RIFF", &body);
        // Patch the super indexes into their placeholders.
        if index == Index::OpenDml {
            let mut search = 0usize;
            for sup in supers {
                let at = file[search..]
                    .windows(4)
                    .position(|w| w == b"indx")
                    .expect("placeholder")
                    + search;
                file[at + 8..at + 8 + sup.len()].copy_from_slice(&sup);
                search = at + 8;
            }
        }
        file
    }
}

use build::{Index, Stream};

const IDR: [u8; 6] = [0, 0, 0, 1, 0x65, 0x88];
const NON_IDR: [u8; 6] = [0, 0, 0, 1, 0x41, 0x9A];

/// 30 frames at 10 fps, a keyframe every 10, interleaved with 8 kHz mono
/// PCM in 100 ms chunks.
fn synthetic(index: Index) -> Vec<u8> {
    let streams = [
        Stream {
            kind: b"vids",
            scale: 1,
            rate: 10,
            sample_size: 0,
            format: build::bitmap(64, 48, b"H264"),
        },
        Stream {
            kind: b"auds",
            scale: 2,
            rate: 16_000,
            sample_size: 2,
            format: build::pcm_format(8_000, 1),
        },
    ];
    let mut chunks = Vec::new();
    for i in 0..30u16 {
        let key = i % 10 == 0;
        let mut frame = if key { IDR.to_vec() } else { NON_IDR.to_vec() };
        frame.push(i as u8);
        chunks.push((0, key, frame));
        let pcm: Vec<u8> = (0..800u16).flat_map(|s| (s ^ i).to_le_bytes()).collect();
        chunks.push((1, true, pcm));
    }
    build::avi(&streams, &chunks, index)
}

#[test]
fn sniffs_avi_and_keeps_wave() {
    let avi = fixture("h264-mp3-320x180.avi");
    assert_eq!(sniff_container(&avi[..64]), Some(ContainerKind::Avi));
    let wav = fixture("sine-48k-stereo.wav");
    assert_eq!(sniff_container(&wav[..64]), Some(ContainerKind::Wav));
}

#[test]
fn h264_mp3_fixture_matches_its_mp4_source() {
    let mut demuxer = open(fixture("h264-mp3-320x180.avi"));
    let run = drain(demuxer.as_mut());
    let video = run
        .formats
        .iter()
        .find_map(|(_, f)| match f {
            Format::Video {
                codec,
                coded_width,
                coded_height,
                ..
            } => Some((*codec, *coded_width, *coded_height)),
            _ => None,
        })
        .expect("video announce");
    assert_eq!(video, (VideoCodec::H264, 320, 180));
    assert!(run.formats.iter().any(|(_, f)| matches!(
        f,
        Format::Audio {
            codec: AudioCodec::Mp3,
            ..
        }
    )));
    assert_eq!(run.video.len(), 96);
    assert!(run.video[0].key);
    assert!(
        run.video[0].data.starts_with(&[0, 0, 0, 1]) || run.video[0].data.starts_with(&[0, 0, 1])
    );

    // The pictures fill every frame slot exactly once.
    let mut slots: Vec<i64> = run.video.iter().map(|au| au.pts.as_micros()).collect();
    slots.sort_unstable();
    let expected: Vec<i64> = (0..96i64).map(|k| k * 1_000_000 / 24).collect();
    assert_eq!(slots, expected);

    // And in the order the MP4's composition times put them.
    let mut mp4 = Mp4Demuxer::open(
        Box::new(MemSource(fixture("h264-mp3-320x180.mp4"))),
        DemuxLimits::default(),
        Generation(0),
    )
    .expect("mp4 open");
    let reference = drain(&mut mp4);
    assert_eq!(reference.video.len(), run.video.len());
    let shift = reference.video[0].pts.as_micros() - run.video[0].pts.as_micros();
    for (a, m) in run.video.iter().zip(&reference.video) {
        assert!(
            (m.pts.as_micros() - a.pts.as_micros() - shift).abs() <= 1_000,
            "avi {:?} mp4 {:?}",
            a.pts,
            m.pts
        );
    }

    // MP3 comes back as whole frames on a sample-counted timeline.
    assert!(run.audio.len() >= 150);
    for au in &run.audio {
        assert_eq!(au.data[0], 0xFF);
    }
    let rate = run
        .formats
        .iter()
        .find_map(|(_, f)| match f {
            Format::Audio { sample_rate, .. } => Some(i64::from(*sample_rate)),
            _ => None,
        })
        .expect("audio announce");
    for (n, au) in run.audio.iter().enumerate() {
        assert_eq!(au.pts.as_micros(), n as i64 * 1152 * 1_000_000 / rate);
    }
    let duration = demuxer.duration().expect("duration").as_micros();
    assert!((3_900_000..=4_300_000).contains(&duration), "{duration}");
}

#[test]
fn aac_fixture_announces_its_config() {
    let mut demuxer = open(fixture("h264-aac-320x180.avi"));
    let run = drain(demuxer.as_mut());
    let audio = run
        .formats
        .iter()
        .find_map(|(_, f)| match f {
            Format::Audio {
                codec,
                codec_private,
                sample_rate,
                ..
            } => Some((*codec, codec_private.clone(), *sample_rate)),
            _ => None,
        })
        .expect("audio announce");
    assert_eq!(audio.0, AudioCodec::Aac);
    assert!(audio.1.len() >= 2);
    assert_eq!(run.video.len(), 92);
    // The index lists 145 chunks, three of them empty.
    assert_eq!(run.audio.len(), 142);
    let step = run.audio[1].pts.as_micros() - run.audio[0].pts.as_micros();
    assert_eq!(step, 1024 * 1_000_000 / i64::from(audio.2));
}

#[test]
fn pcm_fixture_counts_every_sample() {
    let mut demuxer = open(fixture("h264-pcm-320x180.avi"));
    let run = drain(demuxer.as_mut());
    assert!(run.formats.iter().any(|(_, f)| *f
        == Format::Audio {
            codec: AudioCodec::Pcm,
            sample_rate: 8_000,
            channels: 1,
            codec_private: vec![0, 1, 1],
        }));
    let samples: usize = run.audio.iter().map(|au| au.data.len() / 2).sum();
    assert_eq!(samples, 16_000);
    let last = run.audio.last().expect("audio");
    let expected = (16_000 - last.data.len() as i64 / 2) * 1_000_000 / 8_000;
    assert_eq!(last.pts.as_micros(), expected);
}

#[test]
fn fixture_seek_lands_on_a_keyframe() {
    let mut demuxer = open(fixture("h264-aac-320x180.avi"));
    drain(demuxer.as_mut());
    let landed = demuxer
        .seek(MediaTime::from_micros(2_000_000), Generation(5))
        .expect("seek");
    assert!(landed.as_micros() <= 2_000_000);
    let run = drain(demuxer.as_mut());
    let first = &run.video[0];
    assert!(first.key);
    assert_eq!(first.dts, landed);
    assert_eq!(first.generation, Generation(5));
    assert!(!run.audio.is_empty());
    assert!((run.audio[0].pts.as_micros() - landed.as_micros()).abs() < 200_000);
}

#[test]
fn every_index_form_seeks_the_same() {
    for index in [
        Index::Relative,
        Index::Absolute,
        Index::OpenDml,
        Index::None,
    ] {
        let mut demuxer = AviDemuxer::open(
            Box::new(MemSource(synthetic(index))),
            DemuxLimits::default(),
            Generation(0),
        )
        .expect("open");
        let duration = demuxer.duration().expect("duration");
        assert_eq!(
            duration,
            MediaTime::from_micros(3_000_000),
            "{:?}",
            index as u8
        );
        let run = drain(&mut demuxer);
        assert_eq!(run.video.len(), 30);
        assert_eq!(run.audio.len(), 30);
        assert_eq!(run.audio[29].pts, MediaTime::from_micros(2_900_000));
        let keys: Vec<usize> = (0..30).filter(|&i| run.video[i].key).collect();
        assert_eq!(keys, [0, 10, 20]);

        let landed = demuxer
            .seek(MediaTime::from_micros(2_500_000), Generation(1))
            .expect("seek");
        assert_eq!(
            landed,
            MediaTime::from_micros(2_000_000),
            "{:?}",
            index as u8
        );
        let run = drain(&mut demuxer);
        assert_eq!(run.video.len(), 10);
        assert_eq!(run.video[0].data.last(), Some(&20));
        assert_eq!(run.audio[0].pts, MediaTime::from_micros(2_000_000));

        let landed = demuxer
            .seek(MediaTime::from_micros(900_000), Generation(2))
            .expect("seek back");
        assert_eq!(landed, MediaTime::ZERO);
        assert_eq!(drain(&mut demuxer).video.len(), 30);
    }
}

#[test]
fn motion_jpeg_opens_and_every_picture_is_a_key_one() {
    let bytes = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../fixtures/mjpeg/pcm-160x90.avi"
    ))
    .expect("fixture");
    let mut demuxer = open(bytes);
    assert!(demuxer.take_refusals().is_empty());
    demuxer
        .seek(MediaTime::from_micros(1_400_000), Generation(1))
        .expect("seek");
    let run = drain(demuxer.as_mut());
    assert_eq!(run.video.len(), 45 - 21);
}

#[test]
fn an_unsupported_video_codec_is_refused_and_audio_still_plays() {
    let streams = [
        Stream {
            kind: b"vids",
            scale: 1,
            rate: 25,
            sample_size: 0,
            format: build::bitmap(64, 48, b"CVID"),
        },
        Stream {
            kind: b"auds",
            scale: 2,
            rate: 16_000,
            sample_size: 2,
            format: build::pcm_format(8_000, 1),
        },
    ];
    let chunks = vec![(0, true, vec![0xFF, 0xD8]), (1, true, vec![0; 1600])];
    let bytes = build::avi(&streams, &chunks, Index::Relative);
    let mut demuxer = open(bytes);
    let refusals = demuxer.take_refusals();
    assert!(refusals.iter().any(|r| r.contains("CVID")), "{refusals:?}");
    assert!(demuxer.video_track().is_none());
    let run = drain(demuxer.as_mut());
    assert_eq!(run.audio.len(), 1);

    let only_video = build::avi(&streams[..1], &chunks[..1], Index::Relative);
    match open_auto(
        Box::new(MemSource(only_video)),
        DemuxLimits::default(),
        Generation(0),
    ) {
        Err(DemuxError::Refused(why)) => assert!(why.contains("CVID"), "{why}"),
        Err(e) => panic!("unexpected error {e}"),
        Ok(_) => panic!("a Cinepak-only AVI opened"),
    }
}

#[test]
fn ac3_audio_is_refused_with_its_name() {
    let mut format = build::pcm_format(48_000, 2);
    format[..2].copy_from_slice(&0x2000u16.to_le_bytes());
    let streams = [Stream {
        kind: b"auds",
        scale: 1,
        rate: 48_000,
        sample_size: 0,
        format,
    }];
    let bytes = build::avi(&streams, &[(0, true, vec![0x0B, 0x77])], Index::Relative);
    match open_auto(
        Box::new(MemSource(bytes)),
        DemuxLimits::default(),
        Generation(0),
    ) {
        Err(DemuxError::Refused(why)) => assert!(why.contains("AC-3"), "{why}"),
        Err(e) => panic!("unexpected error {e}"),
        Ok(_) => panic!("an AC-3-only AVI opened"),
    }
}

/// Every truncation and a spread of corrupted bytes end in a typed error
/// or a finished walk, never a panic or a hang.
#[test]
fn damaged_files_end_cleanly() {
    let limits = DemuxLimits {
        max_metadata_bytes: 1024 * 1024,
        max_au_bytes: 1024 * 1024,
    };
    let walk = |bytes: Vec<u8>| {
        let Ok(mut demuxer) =
            AviDemuxer::open(Box::new(MemSource(bytes)), limits.clone(), Generation(0))
        else {
            return;
        };
        let _ = demuxer.duration();
        let _ = demuxer.seek(MediaTime::from_micros(1_000_000), Generation(1));
        for _ in 0..20_000 {
            match demuxer.next_event() {
                Ok(StreamEvent::Eos(_)) | Err(_) => return,
                Ok(_) => {}
            }
        }
        panic!("walk did not end");
    };
    let whole = synthetic(Index::OpenDml);
    for cut in (0..whole.len()).step_by(37) {
        walk(whole[..cut].to_vec());
    }
    let fixture = fixture("h264-mp3-320x180.avi");
    for cut in (0..fixture.len()).step_by(4099) {
        walk(fixture[..cut].to_vec());
    }
    let mut state = 0x9E37_79B9u32;
    for _ in 0..300 {
        let mut bytes = whole.clone();
        for _ in 0..8 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let at = state as usize % bytes.len();
            bytes[at] = (state >> 24) as u8;
        }
        walk(bytes);
    }
}
