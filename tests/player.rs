//! Headless end-to-end tests of the player pipeline, driven by a `MockClock`.
#![cfg(feature = "native")]

use std::sync::Arc;
use std::time::{Duration, Instant};

use alhazen_core::audio::AudioOutputConfig;
use alhazen_core::clock::{Clock, MockClock};
use alhazen_core::{Error, Player, PlayerConfig, PlayerEvent, PlayerState, Source};

fn fixture(name: &str) -> Source {
    Source::parse(&format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

fn open(name: &str) -> (Player, Arc<MockClock>) {
    let clock = Arc::new(MockClock::new());
    let config = PlayerConfig {
        clock: Some(clock.clone()),
        decoder_threads: 2,
        // Never touch the real sound device from tests.
        audio_output: AudioOutputConfig::Disabled,
        ..Default::default()
    };
    (Player::open(fixture(name), config).unwrap(), clock)
}

/// Polls `f` until it returns `Some`, failing after 5 seconds.
fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(start.elapsed() < Duration::from_secs(5), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn opens_paused_with_metadata_and_first_frame() {
    let (player, _clock) = open("av1.webm");
    assert_eq!(player.state(), PlayerState::Paused);
    assert_eq!(player.duration(), Some(Duration::from_secs(2)));
    assert_eq!(player.video_size(), Some((320, 240)));
    let frame = wait_for("first frame", || player.current_frame());
    assert_eq!(frame.pts(), Duration::ZERO);
    assert_eq!(frame.size(), (320, 240));
}

#[test]
fn plays_through_in_order_and_ends() {
    for name in ["av1.webm", "av1.mp4"] {
        let (player, clock) = open(name);
        let events = player.events();
        player.play();
        let mut seen = Vec::new();
        let start = Instant::now();
        // The clock follows the frames: each new frame moves it to when the next one is due
        // (30 fps). No frame is ever late, however slow the machine (CI's shared runners), so
        // catch-up skipping, which this test is not about, never kicks in.
        while player.state() != PlayerState::Ended {
            assert!(start.elapsed() < Duration::from_secs(10), "{name}: never ended");
            if let Some(f) = player.current_frame()
                && seen.last() != Some(&f.pts())
            {
                seen.push(f.pts());
                clock.set(f.pts() + Duration::from_millis(34));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(seen.windows(2).all(|w| w[0] < w[1]), "{name}: frames out of order");
        assert_eq!(seen.len(), 60, "{name}: every frame shown, none skipped");
        assert!(events.try_iter().any(|e| matches!(e, PlayerEvent::Ended)));
    }
}

#[test]
fn seek_shows_frame_at_target_without_stale_frames() {
    let (player, _clock) = open("av1.webm");
    wait_for("first frame", || player.current_frame());
    player.seek(Duration::from_millis(1500));
    assert_eq!(player.position(), Duration::from_millis(1500));
    let frame = wait_for("frame after seek", || {
        player.current_frame().filter(|f| f.pts() > Duration::from_secs(1))
    });
    // The frame on screen at 1.5s is the one whose display interval contains 1.5s.
    assert!(frame.pts() <= Duration::from_millis(1500));
    assert!(frame.pts() > Duration::from_millis(1450));
}

#[test]
fn sidecar_subtitles_follow_the_player_position() {
    use alhazen_core::subtitle::{SubtitleFormat, SubtitleTrack};

    let srt = SubtitleTrack::parse(
        "00:00:00,000 --> 00:00:00,500\nfirst\n\n00:00:01,000 --> 00:00:02,000\nsecond",
    );
    let vtt = SubtitleTrack::parse(
        "WEBVTT\n\n00:00.000 --> 00:00.500\n<i>first</i>\n\n00:01.000 --> 00:02.000\n<v Alice>second &amp; end</v>",
    );
    let ass = SubtitleTrack::parse(
        "[Script Info]\n[Events]\nFormat: Start, End, Text\n\
         Dialogue: 0:00:00.00,0:00:00.50,{\\an8}first\n\
         Dialogue: 0:00:01.00,0:00:02.00,{\\i1}second{\\i0}\n",
    );
    assert_eq!(srt.format(), Some(SubtitleFormat::Srt));
    assert_eq!(vtt.format(), Some(SubtitleFormat::WebVtt));
    assert_eq!(ass.format(), Some(SubtitleFormat::Ass));

    let (player, clock) = open("av1.webm");
    wait_for("first frame", || player.current_frame());
    let srt_text = || srt.active_at(player.position()).next().map(|cue| cue.text.as_str());
    let vtt_plain = || vtt.active_at(player.position()).next().map(|cue| cue.plain_text());
    let ass_plain = || ass.active_at(player.position()).next().map(|cue| cue.plain_text());
    assert_eq!(srt_text(), Some("first"));
    assert_eq!(vtt_plain().as_deref(), Some("first"));
    assert_eq!(ass_plain().as_deref(), Some("first"));
    player.set_speed(2.0);
    clock.advance(Duration::from_secs(1)); // Still paused.
    assert_eq!(srt_text(), Some("first"));
    assert_eq!(vtt_plain().as_deref(), Some("first"));
    assert_eq!(ass_plain().as_deref(), Some("first"));
    player.seek(Duration::from_millis(1500));
    assert_eq!(srt_text(), Some("second"));
    assert_eq!(vtt_plain().as_deref(), Some("second & end"));
    assert_eq!(ass_plain().as_deref(), Some("second"));
    player.seek(Duration::from_millis(750));
    assert_eq!(srt_text(), None);
    assert_eq!(vtt_plain(), None);
    assert_eq!(ass_plain(), None);
    player.seek(Duration::ZERO);
    assert_eq!(srt_text(), Some("first"));
    assert_eq!(vtt_plain().as_deref(), Some("first"));
    assert_eq!(ass_plain().as_deref(), Some("first"));
}

#[test]
fn play_after_end_restarts() {
    let (player, clock) = open("av1.webm");
    player.play();
    player.seek(Duration::from_millis(1950));
    wait_for("ended", || {
        player.current_frame();
        clock.advance(Duration::from_millis(20));
        (player.state() == PlayerState::Ended).then_some(())
    });
    player.play();
    let f = wait_for("restart", || player.current_frame().filter(|f| f.pts() < Duration::from_millis(100)));
    assert_eq!(f.pts(), Duration::ZERO);
}

#[test]
fn disabled_audio_plays_video_only() {
    let (player, _clock) = open("av1_with_audio.webm");
    assert!(player.has_video());
    assert!(!player.has_audio());
    wait_for("first frame", || player.current_frame());
}

#[test]
fn truncated_file_ends_in_error_state() {
    let (player, clock) = open("truncated.webm");
    player.play();
    wait_for("error state", || {
        player.current_frame();
        clock.advance(Duration::from_millis(20));
        player.state().is_error().then_some(())
    });
}

#[test]
fn non_video_file_is_rejected() {
    let config = PlayerConfig { audio_output: AudioOutputConfig::Disabled, ..Default::default() };
    let err = Player::open(fixture("not_video.bin"), config).err().unwrap();
    assert!(matches!(err, Error::UnsupportedContainer));
}

#[test]
fn drop_during_playback_joins_threads() {
    let (player, clock) = open("av1.webm");
    player.play();
    clock.advance(Duration::from_millis(100));
    // Queue is full and the decode thread is blocked in push: drop must still return promptly.
    std::thread::sleep(Duration::from_millis(100));
    let start = Instant::now();
    drop(player);
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn player_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Player>();
}

/// With a display size set, frames come out scaled down to fit it (aspect kept); the size can
/// change while playing (window resized).
#[test]
fn frames_are_scaled_to_the_output_size() {
    let clock = Arc::new(MockClock::new());
    let config = PlayerConfig {
        clock: Some(clock.clone()),
        decoder_threads: 2,
        audio_output: AudioOutputConfig::Disabled,
        max_output_size: Some((160, 160)),
        ..Default::default()
    };
    let player = Player::open(fixture("av1.webm"), config).unwrap();
    let frame = wait_for("first frame", || player.current_frame());
    assert_eq!(frame.size(), (160, 120));
    assert_eq!(player.video_size(), Some((320, 240)), "the video's own size is unchanged");

    player.set_max_output_size(None);
    player.play();
    wait_for("a full-size frame", || {
        clock.advance(Duration::from_millis(10));
        player.current_frame().filter(|f| f.size() == (320, 240))
    });
}

/// DMA-BUF frames reach the app through the player, played and seeked, while it holds a few.
/// Needs a VA-API GPU (AMD or Intel, or NVIDIA's driver with `ALHAZEN_VAAPI_ANY_DRIVER=1`);
/// skipped without one.
#[cfg(all(target_os = "linux", feature = "vaapi"))]
#[test]
fn vaapi_frames_arrive_as_dmabuf_when_asked() {
    use alhazen_core::{FrameFormat, VideoFrame};
    // The process-wide cached probe: opening a second VA-API display here, while other tests
    // start NVDEC, can deadlock NVIDIA's VA-API driver against CUDA.
    if !alhazen_core::vaapi::available() {
        eprintln!("no VA-API GPU: skipped");
        return;
    }
    let clock = Arc::new(MockClock::new());
    let config = PlayerConfig {
        clock: Some(clock.clone()),
        decoder_threads: 2,
        audio_output: AudioOutputConfig::Disabled,
        frame_formats: vec![FrameFormat::DmaBuf, FrameFormat::Bgra],
        backend_order: Some(vec!["vaapi"]),
        ..Default::default()
    };
    let player = Player::open(fixture("h264_bt709.mp4"), config).unwrap();
    let first = wait_for("first frame", || player.current_frame());
    let VideoFrame::DmaBuf(d) = &first else { panic!("expected a DMA-BUF frame, got {first:?}") };
    assert_eq!(d.drm_format(), alhazen_core::dmabuf::fourcc::NV12);
    assert_eq!(d.planes().len(), 2);
    assert_eq!(player.stats().conversion, "zero-copy");
    // Hold frames as a renderer would while playing through and seeking back.
    let mut held = vec![first.clone()];
    player.play();
    for _ in 0..20 {
        clock.advance(Duration::from_millis(40));
        if let Some(f) = player.current_frame() {
            assert!(matches!(f, VideoFrame::DmaBuf(_)));
            held.push(f);
            if held.len() > 4 {
                held.remove(0);
            }
        }
    }
    player.seek(Duration::ZERO);
    let after = wait_for("frame after seek", || player.current_frame().filter(|f| f.pts() < Duration::from_millis(100)));
    assert!(matches!(after, VideoFrame::DmaBuf(_)));
}
