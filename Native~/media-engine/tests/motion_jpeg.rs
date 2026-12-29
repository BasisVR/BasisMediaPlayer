//! A camera's Motion JPEG file through the whole engine: picture and sound,
//! a seek, a second play after the end, and a picture that cannot be read.

#![cfg(not(target_os = "android"))]

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use media_clock::MediaTime;
use media_diag::{EventCode, Stage};
use media_engine::{OpenRequest, Session, State};

fn fixture(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../fixtures/mjpeg")
        .join(name)
}

fn wait_for(what: &str, mut check: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(20);
    while !check() {
        assert!(Instant::now() < until, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn state(session: &Session) -> u32 {
    session.shared().state.load(Ordering::Relaxed)
}

fn presented(session: &Session) -> u64 {
    session
        .diag()
        .stage(Stage::Present)
        .out_count
        .load(Ordering::Relaxed)
}

#[test]
fn a_camera_recording_plays_seeks_and_plays_again() {
    for (name, size, seconds) in [
        ("pcm-160x90.avi", (160, 90), 3.0),
        ("silent-90x161.avi", (90, 161), 2.0),
    ] {
        let mut session = Session::open(OpenRequest::new(
            fixture(name).to_string_lossy().into_owned(),
        ));
        let px = session.pipeline().clone();
        let mut sound = vec![0.0f32; 4096];
        let mut loud = false;
        let mut until = |session: &Session, what: &str, check: &dyn Fn() -> bool| {
            wait_for(
                &format!("{name}: {what} (state {})", state(session)),
                || {
                    let read = Session::read_audio(&px, &mut sound);
                    loud |= sound[..read.min(4096)].iter().any(|v| v.abs() > 0.1);
                    check()
                },
            );
        };
        until(&session, "never played", &|| {
            state(&session) == State::Playing as u32
        });
        let shared = session.shared().clone();
        assert_eq!(
            (
                shared.width.load(Ordering::Relaxed),
                shared.height.load(Ordering::Relaxed)
            ),
            size
        );
        let duration = shared.duration_us.load(Ordering::Relaxed) as f64 / 1e6;
        assert!((duration - seconds).abs() < 0.1, "{name}: {duration} s");

        session.seek(MediaTime::from_micros((seconds * 0.6e6) as i64));
        let before = presented(&session);
        until(&session, "never ended", &|| {
            state(&session) == State::Ended as u32
        });
        assert!(
            presented(&session) > before + 3,
            "{name}: no pictures after the seek"
        );
        let shown = session.pipeline().presented_pts_us.load(Ordering::Relaxed) as f64 / 1e6;
        assert!(
            shown > seconds - 0.2,
            "{name}: the last picture shown is at {shown}"
        );

        session.seek(MediaTime::ZERO);
        let before = presented(&session);
        until(&session, "did not play again", &|| {
            presented(&session) > before + 5
        });
        assert_eq!(loud, name.starts_with("pcm"), "{name}: sound");
        session.close();
    }
}

/// Every picture of the file is damaged: the viewer is told, the sound goes
/// on, and the session ends by itself.
#[test]
fn pictures_nobody_can_read_are_reported_and_the_sound_goes_on() {
    let mut bytes = std::fs::read(fixture("pcm-160x90.avi")).expect("fixture");
    for at in 0..bytes.len() - 1 {
        if bytes[at..at + 2] == [0xFF, 0xDA] {
            bytes[at + 1] = 0;
        }
    }
    let path = std::env::temp_dir().join(format!("bm-bad-mjpeg-{}.avi", std::process::id()));
    std::fs::write(&path, bytes).expect("write");
    let mut session = Session::open(OpenRequest::new(path.to_string_lossy().into_owned()));
    let px = session.pipeline().clone();
    let mut sound = vec![0.0f32; 4096];
    let (mut refused, mut loud) = (false, false);
    wait_for("never ended", || {
        refused |= px
            .diag
            .take_events()
            .iter()
            .any(|e| e.code == EventCode::CodecRefused);
        let read = Session::read_audio(&px, &mut sound);
        loud |= sound[..read.min(4096)].iter().any(|v| v.abs() > 0.1);
        state(&session) == State::Ended as u32
    });
    session.close();
    let _ = std::fs::remove_file(&path);
    assert!(refused && loud, "refused {refused}, sound {loud}");
}
