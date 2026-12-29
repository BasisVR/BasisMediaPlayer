//! Motion JPEG: every chroma layout a camera or a recorder writes, the order
//! of the pictures, and what a damaged or an oversized picture costs.

use std::time::{Duration, Instant};

use decode_sw::SwMjpegDecoder;
use media_decode::{Nv12Frame, SubmitOutcome, VideoDecoder, VideoFrame, YuvMatrix, YuvRange};

fn fixture(name: &str) -> Vec<u8> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/mjpeg/");
    std::fs::read(format!("{path}{name}")).expect("fixture readable")
}

fn next(decoder: &mut SwMjpegDecoder) -> Option<Nv12Frame> {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        match decoder.try_output().expect("decoder refused") {
            Some(VideoFrame::Nv12(frame)) => return Some(frame),
            Some(_) => panic!("not a CPU frame"),
            None if decoder.drain_dry() => return None,
            None => std::thread::sleep(Duration::from_millis(1)),
        }
        assert!(Instant::now() < until, "no picture came");
    }
}

fn run(width: u32, height: u32, pictures: &[Vec<u8>]) -> Vec<Nv12Frame> {
    let mut decoder = SwMjpegDecoder::new(width, height).expect("open");
    let mut frames = Vec::new();
    for (i, picture) in pictures.iter().enumerate() {
        while decoder.submit(picture, i as i64 * 1000).expect("submit") != SubmitOutcome::Accepted {
            frames.extend(next(&mut decoder));
        }
    }
    decoder.begin_drain().expect("drain");
    while let Some(frame) = next(&mut decoder) {
        frames.push(frame);
    }
    frames
}

/// Luma, blue and red at one place, in the middle of 8x8 pixels.
fn at(frame: &Nv12Frame, x: usize, y: usize) -> [i32; 3] {
    let (w, h) = (frame.width as usize, frame.height as usize);
    let chroma = w * h + y / 2 * w + (x & !1);
    [
        frame.data[y * w + x].into(),
        frame.data[chroma].into(),
        frame.data[chroma + 1].into(),
    ]
}

fn near(got: [i32; 3], want: [i32; 3], what: &str) {
    assert!(
        got.iter().zip(want).all(|(a, b)| (a - b).abs() <= 6),
        "{what}: {got:?}, expected {want:?}"
    );
}

const RED: [i32; 3] = [88, 101, 208];
const BLUE: [i32; 3] = [70, 201, 107];

#[test]
fn every_chroma_layout_gives_the_same_picture() {
    for name in ["420", "422", "444", "progressive", "no-tables"] {
        let frames = run(96, 64, &[fixture(&format!("{name}-96x64.jpg"))]);
        assert_eq!(frames.len(), 1, "{name}");
        let frame = &frames[0];
        assert_eq!((frame.width, frame.height), (96, 64));
        assert_eq!(frame.data.len(), 96 * 64 * 3 / 2);
        assert_eq!(
            (frame.color.matrix, frame.color.range),
            (YuvMatrix::Bt601, YuvRange::Full)
        );
        near(at(frame, 60, 12), RED, name);
        near(at(frame, 60, 52), BLUE, name);
    }
    let gray = run(96, 64, &[fixture("gray-96x64.jpg")]);
    near(at(&gray[0], 60, 12), [88, 128, 128], "gray");
}

#[test]
fn an_odd_size_is_filled_up_and_a_coded_edge_is_cut_off() {
    let odd = run(97, 65, &[fixture("420-97x65.jpg")]);
    assert_eq!((odd[0].width, odd[0].height), (98, 66));
    near(at(&odd[0], 97, 12), RED, "right edge");
    near(at(&odd[0], 60, 65), BLUE, "lower edge");

    let cut = run(90, 60, &[fixture("420-96x64.jpg")]);
    assert_eq!((cut[0].width, cut[0].height), (90, 60));
    near(at(&cut[0], 60, 12), RED, "cut, above");
    near(at(&cut[0], 60, 50), BLUE, "cut, below");
}

#[test]
fn pictures_come_out_in_order() {
    let picture = fixture("420-96x64.jpg");
    let times: Vec<i64> = run(96, 64, &vec![picture; 60])
        .iter()
        .map(|f| f.pts_us)
        .collect();
    assert_eq!(times, (0..60).map(|i| i * 1000).collect::<Vec<i64>>());
}

#[test]
fn a_bad_picture_is_left_out_and_the_rest_stays() {
    let good = fixture("420-96x64.jpg");
    let mut pictures = vec![good.clone(); 9];
    pictures[1].truncate(good.len() / 2);
    pictures[3] = Vec::new();
    pictures[4] = vec![0xFF, 0xD8, 0xFF, 0xD9];
    // A little larger is cut to the track's size, far too large is not read.
    pictures[6] = fixture("420-97x65.jpg");
    let sof = good
        .windows(2)
        .position(|w| w == [0xFF, 0xC0])
        .expect("a frame header");
    pictures[7][sof + 5..sof + 9].copy_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);
    let times: Vec<i64> = run(96, 64, &pictures).iter().map(|f| f.pts_us).collect();
    assert_eq!(times, [0, 2000, 5000, 6000, 8000]);
}

#[test]
fn no_readable_picture_refuses_the_track() {
    for count in [3, 40] {
        let mut decoder = SwMjpegDecoder::new(96, 64).expect("open");
        let mut refused = false;
        for i in 0..count {
            while !refused
                && decoder.submit(&[1, 2, 3], i).expect("submit") != SubmitOutcome::Accepted
            {
                refused = decoder.try_output().is_err();
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        decoder.begin_drain().expect("drain");
        let until = Instant::now() + Duration::from_secs(20);
        while !refused && Instant::now() < until {
            refused = decoder.try_output().is_err();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(refused, "{count} unreadable pictures passed");
    }
    assert!(SwMjpegDecoder::new(0, 64).is_err());
}

#[test]
fn a_reset_drops_what_was_inside() {
    let picture = fixture("420-96x64.jpg");
    let mut decoder = SwMjpegDecoder::new(96, 64).expect("open");
    for round in 1..40i64 {
        while decoder.submit(&picture, -round).expect("submit") == SubmitOutcome::Accepted {}
        decoder.reset().expect("reset");
        assert!(decoder.drain_dry());
        assert_eq!(
            decoder.submit(&picture, round).expect("submit"),
            SubmitOutcome::Accepted
        );
        assert_eq!(next(&mut decoder).expect("a picture").pts_us, round);
    }
}

/// Every cut and a spread of changed bytes end in a picture or none, never in
/// a crash, a hang or a picture of another size.
#[test]
fn damage_anywhere_ends_cleanly() {
    let mut seed = 0x2545_F491u32;
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as usize
    };
    for name in [
        "420-96x64.jpg",
        "progressive-96x64.jpg",
        "no-tables-96x64.jpg",
    ] {
        let good = fixture(name);
        let mut pictures = vec![good.clone()];
        for cut in (0..good.len()).step_by(7) {
            let mut picture = good[..cut].to_vec();
            picture.extend_from_slice(&[0xFF, 0xD9]);
            pictures.push(picture);
        }
        for _ in 0..1500 {
            let mut picture = good.clone();
            for _ in 0..1 + random() % 4 {
                let place = random() % picture.len();
                picture[place] = random() as u8;
            }
            pictures.push(picture);
        }
        let frames = run(96, 64, &pictures);
        assert_eq!(frames[0].pts_us, 0);
        assert!(frames.iter().all(|f| (f.width, f.height) == (96, 64)));
    }
}
