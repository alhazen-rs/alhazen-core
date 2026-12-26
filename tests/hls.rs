//! HLS end to end against an in-process server: VOD (TS, fMP4), separate audio on another host,
//! AES-128, discontinuities, seeking, live, errors.
#![cfg(feature = "hls")]

#[path = "support/server.rs"]
mod server;

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use alhazen_core::audio::{AudioOutputConfig, NullOutput};
use alhazen_core::backend::Registry;
use alhazen_core::demux::{Demuxer, Packet, StreamInfo, StreamKind};
use alhazen_core::hls::HlsDemuxer;
use alhazen_core::{Error, Player, PlayerConfig, PlayerState, Source};
use server::Server;
use url::Url;

fn root() -> std::path::PathBuf {
    format!("{}/tests/fixtures/hls", env!("CARGO_MANIFEST_DIR")).into()
}

fn demux(url: &str) -> HlsDemuxer {
    HlsDemuxer::open(&Url::parse(url).unwrap(), &Registry::with_defaults()).unwrap()
}

fn all(d: &mut HlsDemuxer) -> Vec<(Packet, Option<StreamInfo>)> {
    let mut out = Vec::new();
    while let Some(p) = d.next_packet().unwrap() {
        let update = d.take_stream_update();
        out.push((p, update));
    }
    out
}

fn kind_of(streams: &[StreamInfo], id: u32) -> StreamKind {
    streams.iter().find(|s| s.id == id).unwrap().kind
}

/// First video and first audio pts, and the last pts of each.
fn span(streams: &[StreamInfo], packets: &[(Packet, Option<StreamInfo>)], kind: StreamKind) -> (Duration, Duration, usize) {
    let mut pts: Vec<Duration> = packets.iter().filter(|(p, _)| kind_of(streams, p.stream) == kind).map(|(p, _)| p.pts).collect();
    pts.sort();
    (pts[0], *pts.last().unwrap(), pts.len())
}

struct Played {
    /// Frames that reached the screen, or that the player dropped because they were late: every
    /// frame decoded. The test thread only looks every few milliseconds, and on a slow machine
    /// (CI's macOS runners) its sleeps can outlast a frame, so frames it happened to see would
    /// measure the test, not the player.
    frames: usize,
    sizes: BTreeSet<(u32, u32)>,
    state: PlayerState,
}

/// Plays to the end (or `limit`) with a fake sound card consuming audio in real time.
fn play(url: &str, limit: Duration) -> Played {
    let null = NullOutput::new(48_000, 2);
    let config = PlayerConfig { audio_output: AudioOutputConfig::Null(null.clone()), decoder_threads: 2, ..Default::default() };
    let player = Player::open(Source::parse(url).unwrap(), config).unwrap();
    player.play();
    let start = Instant::now();
    let (mut pulled, mut frames, mut last, mut sizes) = (0usize, 0, None, BTreeSet::new());
    while start.elapsed() < limit && !matches!(player.state(), PlayerState::Ended | PlayerState::Error(_)) {
        if let Some(f) = player.current_frame()
            && last != Some(f.pts())
        {
            last = Some(f.pts());
            frames += 1;
            sizes.insert(f.size());
        }
        let due = (start.elapsed().as_secs_f64() * 48_000.0) as usize;
        null.pull(due - pulled);
        pulled = due;
        std::thread::sleep(Duration::from_millis(5));
    }
    Played { frames: frames + player.stats().frames_dropped as usize, sizes, state: player.state() }
}

#[test]
fn ts_vod_demuxes_in_sync_and_plays_to_the_end() {
    let server = Server::dir(root());
    let mut d = demux(&server.url("ts/index.m3u8"));
    assert!(!d.is_live());
    let streams = d.streams().to_vec();
    assert_eq!(streams.iter().map(|s| (s.id, s.kind)).collect::<Vec<_>>(), [(1, StreamKind::Video), (2, StreamKind::Audio)]);
    assert_eq!(streams[0].duration, Some(Duration::from_secs(6)));
    let packets = all(&mut d);
    let (v0, v1, vn) = span(&streams, &packets, StreamKind::Video);
    let (a0, a1, _) = span(&streams, &packets, StreamKind::Audio);
    assert!(v0 < Duration::from_millis(100) && a0 < Duration::from_millis(100), "both start at 0: {v0:?} {a0:?}");
    assert!(v0.abs_diff(a0) < Duration::from_millis(50), "in sync: {v0:?} {a0:?}");
    assert!(v1 > Duration::from_millis(5800) && a1 > Duration::from_millis(5800), "{v1:?} {a1:?}");
    assert_eq!(vn, 150);
    let played = play(&server.url("ts/index.m3u8"), Duration::from_secs(30));
    assert_eq!(played.state, PlayerState::Ended);
    assert!(played.frames >= 120, "{} frames", played.frames);
}

#[test]
fn fmp4_vod_plays_to_the_end() {
    let server = Server::dir(root());
    let mut d = demux(&server.url("fmp4/index.m3u8"));
    let streams = d.streams().to_vec();
    assert_eq!(streams[0].codec, alhazen_core::demux::Codec::Hevc);
    let packets = all(&mut d);
    let (v0, _, vn) = span(&streams, &packets, StreamKind::Video);
    let (a0, _, _) = span(&streams, &packets, StreamKind::Audio);
    assert!(v0.abs_diff(a0) < Duration::from_millis(50), "{v0:?} {a0:?}");
    assert_eq!(vn, 100);
    let played = play(&server.url("fmp4/index.m3u8"), Duration::from_secs(30));
    assert_eq!(played.state, PlayerState::Ended);
    assert!(played.frames >= 80, "{} frames", played.frames);
}

/// The master playlist with its audio rendition moved to `audio_server`.
fn master_with_remote_audio(video: &Server, audio: &Server) {
    let text = std::fs::read_to_string(root().join("multi/master.m3u8")).unwrap();
    video.set_body("multi/master.m3u8", text.replace("URI=\"audio/index.m3u8\"", &format!("URI=\"{}\"", audio.url("multi/audio/index.m3u8"))));
}

#[test]
fn separate_audio_on_another_host_is_in_sync() {
    let (video, audio) = (Server::dir(root()), Server::dir(root()));
    master_with_remote_audio(&video, &audio);
    let mut d = demux(&video.url("multi/master.m3u8"));
    let streams = d.streams().to_vec();
    assert_eq!(streams.iter().map(|s| s.kind).collect::<Vec<_>>(), [StreamKind::Video, StreamKind::Audio]);
    let packets = all(&mut d);
    let (v0, v1, _) = span(&streams, &packets, StreamKind::Video);
    let (a0, a1, an) = span(&streams, &packets, StreamKind::Audio);
    assert!(v0.abs_diff(a0) < Duration::from_millis(50), "in sync: {v0:?} {a0:?}");
    assert!(v1.abs_diff(a1) < Duration::from_millis(100), "{v1:?} {a1:?}");
    assert!(an > 250, "{an} AAC frames");
    assert!(audio.hits("multi/audio/seg0.ts") >= 1, "audio came from the other host");
    assert_eq!(video.hits("multi/audio/seg0.ts"), 0);
    // Packets come out interleaved by time, not one track after the other.
    let first_audio = packets.iter().position(|(p, _)| p.stream == 2).unwrap();
    assert!(first_audio < 20, "audio starts early in the stream: {first_audio}");
    let played = play(&video.url("multi/master.m3u8"), Duration::from_secs(30));
    assert_eq!(played.state, PlayerState::Ended);
}

#[test]
fn aes128_stream_plays() {
    let server = Server::dir(root());
    let mut d = demux(&server.url("aes/index.m3u8"));
    let streams = d.streams().to_vec();
    let (_, _, vn) = span(&streams, &all(&mut d), StreamKind::Video);
    assert_eq!(vn, 75);
    assert_eq!(server.hits("aes/key.bin"), 1, "the key is fetched once");
}

#[test]
fn discontinuity_continues_the_timeline_and_reconfigures() {
    let server = Server::dir(root());
    let mut d = demux(&server.url("disc/index.m3u8"));
    let streams = d.streams().to_vec();
    let packets = all(&mut d);
    let video: Vec<_> = packets.iter().filter(|(p, _)| p.stream == 1).collect();
    let update = video.iter().position(|(_, u)| u.is_some()).expect("a stream update at the discontinuity");
    let info = video[update].1.as_ref().unwrap();
    assert_eq!((info.width, info.height), (160, 90));
    assert!(video[update].0.pts.abs_diff(Duration::from_secs(3)) < Duration::from_millis(50), "{:?}", video[update].0.pts);
    assert!(video[update].0.keyframe);
    let (_, a1, _) = span(&streams, &packets, StreamKind::Audio);
    assert!(a1 > Duration::from_millis(5800), "audio continues after the discontinuity: {a1:?}");
    let played = play(&server.url("disc/index.m3u8"), Duration::from_secs(30));
    assert_eq!(played.state, PlayerState::Ended);
    assert!(played.sizes.contains(&(320, 180)) && played.sizes.contains(&(160, 90)), "{:?}", played.sizes);
}

#[test]
fn vod_seek_lands_on_the_keyframe_before_the_target() {
    let server = Server::dir(root());
    let mut d = demux(&server.url("ts/index.m3u8"));
    let at = d.seek(Duration::from_millis(3500)).unwrap();
    assert!(at.abs_diff(Duration::from_secs(3)) < Duration::from_millis(50), "{at:?}");
    let p = std::iter::from_fn(|| d.next_packet().unwrap()).find(|p| p.stream == 1).unwrap();
    assert!(p.keyframe);
    assert_eq!(p.pts, at);
    let at = d.seek(Duration::ZERO).unwrap();
    assert!(at < Duration::from_millis(50));
}

#[test]
fn live_plays_and_ends_when_the_playlist_stops() {
    let server = Server::dir(root());
    server.live("ts/live.m3u8", "ts/index.m3u8", root(), 3, Duration::from_secs(1), 3);
    let null = NullOutput::new(48_000, 2);
    let config = PlayerConfig { audio_output: AudioOutputConfig::Null(null.clone()), decoder_threads: 2, ..Default::default() };
    let player = Player::open(Source::parse(&server.url("ts/live.m3u8")).unwrap(), config).unwrap();
    assert_eq!(player.duration(), None);
    drop(player);
    let played = play(&server.url("ts/live.m3u8"), Duration::from_secs(30));
    assert_eq!(played.state, PlayerState::Ended);
    assert!(played.frames >= 60, "{} frames", played.frames);
}

#[test]
fn drm_is_refused_at_open() {
    let server = Server::dir(root());
    server.set_body(
        "drm.m3u8",
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://k\",KEYFORMAT=\"com.apple.streamingkeydelivery\"\n#EXTINF:1,\nts/seg0.ts\n#EXT-X-ENDLIST\n",
    );
    let config = PlayerConfig { audio_output: AudioOutputConfig::Disabled, ..Default::default() };
    match Player::open(Source::parse(&server.url("drm.m3u8")).unwrap(), config) {
        Err(Error::Unsupported(m)) => assert!(m.contains("DRM"), "{m}"),
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("opened"),
    }
}

#[test]
fn a_missing_segment_fails_clearly() {
    let server = Server::dir(root());
    server.fail("ts/seg2.ts", 404, usize::MAX);
    let played = play(&server.url("ts/index.m3u8"), Duration::from_secs(30));
    match played.state {
        PlayerState::Error(e) => assert!(e.to_string().contains("404") && e.to_string().contains("seg2.ts"), "{e}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn dropping_during_a_stalled_download_is_quick() {
    let server = Server::dir(root());
    server.stall("ts/seg2.ts", Duration::from_secs(30));
    let config = PlayerConfig { audio_output: AudioOutputConfig::Disabled, decoder_threads: 2, ..Default::default() };
    let player = Player::open(Source::parse(&server.url("ts/index.m3u8")).unwrap(), config).unwrap();
    player.play();
    std::thread::sleep(Duration::from_millis(2500));
    let t = Instant::now();
    drop(player);
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
}

#[test]
fn dash_is_still_unsupported() {
    let config = PlayerConfig { audio_output: AudioOutputConfig::Disabled, ..Default::default() };
    assert!(matches!(Player::open(Source::parse("https://example.com/a.mpd").unwrap(), config), Err(Error::Unsupported(_))));
}

#[test]
fn throttling_switches_down_through_a_resolution_change() {
    let (video, audio) = (Server::dir(root()), Server::dir(root()));
    master_with_remote_audio(&video, &audio);
    // About 240 kb/s from the start: the 433 kb/s variant does not fit, the 143 kb/s one does.
    video.throttle(Some(30_000));
    let null = NullOutput::new(48_000, 2);
    let config = PlayerConfig { audio_output: AudioOutputConfig::Null(null.clone()), decoder_threads: 2, ..Default::default() };
    let player = Player::open(Source::parse(&video.url("multi/master.m3u8")).unwrap(), config).unwrap();
    let variants = player.variants();
    assert_eq!(variants.iter().map(|v| v.resolution).collect::<Vec<_>>(), [Some((640, 360)), Some((320, 180))]);
    assert_eq!(player.current_variant(), Some(0), "the higher one first (no measurement yet)");
    let events = player.events();
    player.play();
    let start = Instant::now();
    let (mut pulled, mut sizes) = (0usize, Vec::new());
    while start.elapsed() < Duration::from_secs(40) && !matches!(player.state(), PlayerState::Ended | PlayerState::Error(_)) {
        if let Some(f) = player.current_frame()
            && sizes.last() != Some(&f.size())
        {
            sizes.push(f.size());
        }
        let due = (start.elapsed().as_secs_f64() * 48_000.0) as usize;
        null.pull(due - pulled);
        pulled = due;
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(player.state(), PlayerState::Ended, "{:?}", player.state());
    assert_eq!(sizes.first(), Some(&(640, 360)));
    assert_eq!(sizes.last(), Some(&(320, 180)), "switched down: {sizes:?}");
    assert!(events.try_iter().any(|e| matches!(e, alhazen_core::PlayerEvent::VariantChanged(1))));
    assert_eq!(player.current_variant(), Some(1));
}

#[test]
fn manual_variant_then_auto() {
    let (video, audio) = (Server::dir(root()), Server::dir(root()));
    master_with_remote_audio(&video, &audio);
    // A switch takes effect at the next segment not yet fetched, and segments are fetched a few
    // ahead: on a fast machine all six 640x360 ones could be in before the switch is seen. Slow
    // them down so the 320x180 ones are still to come when it is.
    for i in 1..6 {
        video.stall(&format!("multi/hi/seg{i}.ts"), Duration::from_millis(300));
    }
    let config = PlayerConfig { audio_output: AudioOutputConfig::Disabled, decoder_threads: 2, ..Default::default() };
    let player = Player::open(Source::parse(&video.url("multi/master.m3u8")).unwrap(), config).unwrap();
    player.set_variant(alhazen_core::hls::Variant::Index(1));
    player.play();
    let start = Instant::now();
    let mut sizes = BTreeSet::new();
    while start.elapsed() < Duration::from_secs(30) && !matches!(player.state(), PlayerState::Ended | PlayerState::Error(_)) {
        if let Some(f) = player.current_frame() {
            sizes.insert(f.size());
            if f.size() == (320, 180) {
                player.set_variant(alhazen_core::hls::Variant::Auto);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(player.state(), PlayerState::Ended);
    assert!(sizes.contains(&(320, 180)), "{sizes:?}");
}

#[test]
fn non_hls_media_has_no_variants() {
    let config = PlayerConfig { audio_output: AudioOutputConfig::Disabled, ..Default::default() };
    let player = Player::open(Source::parse(&format!("{}/tests/fixtures/av1.webm", env!("CARGO_MANIFEST_DIR"))).unwrap(), config).unwrap();
    assert!(player.variants().is_empty());
    assert_eq!(player.current_variant(), None);
    player.set_variant(alhazen_core::hls::Variant::Index(3)); // ignored
}

#[test]
fn switching_audio_rendition_keeps_playing() {
    let (video, audio) = (Server::dir(root()), Server::dir(root()));
    let text = std::fs::read_to_string(root().join("multi/master.m3u8")).unwrap();
    let remote = audio.url("multi/audio/index.m3u8");
    let second = format!("#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"group_aud\",NAME=\"Second\",LANGUAGE=\"fr\",URI=\"{remote}?second\"\n");
    // (Not tied to line endings: Windows checkouts may turn the fixture's into CRLF.)
    let text = text.replace("URI=\"audio/index.m3u8\"", &format!("URI=\"{remote}\""));
    let at = text.find("#EXT-X-STREAM-INF").unwrap();
    let text = format!("{}{second}{}", &text[..at], &text[at..]);
    video.set_body("multi/master.m3u8", text);
    let null = NullOutput::new(48_000, 2);
    let config = PlayerConfig { audio_output: AudioOutputConfig::Null(null.clone()), decoder_threads: 2, ..Default::default() };
    let player = Player::open(Source::parse(&video.url("multi/master.m3u8")).unwrap(), config).unwrap();
    let names: Vec<_> = player.audio_renditions().into_iter().map(|r| (r.name, r.language)).collect();
    assert_eq!(names, [("audio_2".to_owned(), Some("en".to_owned())), ("Second".to_owned(), Some("fr".to_owned()))]);
    player.play();
    let start = Instant::now();
    let (mut pulled, mut switched) = (0usize, false);
    while start.elapsed() < Duration::from_secs(30) && !matches!(player.state(), PlayerState::Ended | PlayerState::Error(_)) {
        player.current_frame(); // a UI drawing
        // Late in the stream: everything is downloaded and read by then, so the switch must not
        // wait for the reading position.
        if !switched && start.elapsed() > Duration::from_millis(4500) {
            player.set_audio_rendition(1);
            switched = true;
        }
        let due = (start.elapsed().as_secs_f64() * 48_000.0) as usize;
        null.pull(due - pulled);
        pulled = due;
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(player.state(), PlayerState::Ended, "{:?}", player.debug_snapshot());
    assert!(audio.hits("multi/audio/seg5.ts") >= 2, "the second rendition was fetched too");
}

#[test]
fn seeking_back_after_everything_was_downloaded_plays_again() {
    let server = Server::dir(root());
    let mut d = demux(&server.url("fmp4/index.m3u8"));
    // Two segments: both, and the end of the playlist, are downloaded and waiting.
    std::thread::sleep(Duration::from_millis(1500));
    d.seek(Duration::ZERO).unwrap();
    let streams = d.streams().to_vec();
    let (_, _, vn) = span(&streams, &all(&mut d), StreamKind::Video);
    assert_eq!(vn, 100, "a stale end-of-playlist from before the seek does not end playback");
}

#[test]
fn a_jump_to_the_live_edge_leaves_no_gap_in_playback_time() {
    let server = Server::dir(root());
    server.live("ts/live.m3u8", "ts/index.m3u8", root(), 2, Duration::from_millis(300), 4);
    let mut d = demux(&server.url("ts/live.m3u8"));
    std::thread::sleep(Duration::from_millis(2000)); // nobody reads: the window moves on
    let packets = all(&mut d);
    let video: Vec<Duration> = packets.iter().filter(|(p, _)| p.stream == 1 && p.keyframe).map(|(p, _)| p.pts).collect();
    let gaps: Vec<Duration> = video.windows(2).map(|w| w[1].saturating_sub(w[0])).collect();
    assert!(video.len() >= 3, "{video:?}");
    assert!(gaps.iter().all(|g| *g < Duration::from_millis(1100)), "keyframes 1 s apart, a skipped segment leaves no hole: {video:?}");
}


#[test]
fn formats_are_announced_again_after_a_seek() {
    // A format change in flight when a seek happens may never reach the decoder (the player drops
    // stale messages): after a seek the demuxer announces both formats again.
    let server = Server::dir(root());
    let mut d = demux(&server.url("ts/index.m3u8"));
    for _ in 0..10 {
        d.next_packet().unwrap();
        assert!(d.take_stream_update().is_none(), "nothing changes while playing");
    }
    d.seek(Duration::from_secs(3)).unwrap();
    let mut announced = BTreeSet::new();
    for _ in 0..40 {
        let p = d.next_packet().unwrap().unwrap();
        if let Some(u) = d.take_stream_update() {
            assert_eq!(u.id, p.stream);
            announced.insert(u.id);
        }
    }
    assert_eq!(announced, BTreeSet::from([1, 2]));
}

#[test]
fn the_player_seeks_in_a_vod_stream_and_plays_on() {
    let server = Server::dir(root());
    let null = NullOutput::new(48_000, 2);
    let config = PlayerConfig { audio_output: AudioOutputConfig::Null(null.clone()), decoder_threads: 2, ..Default::default() };
    let player = Player::open(Source::parse(&server.url("ts/index.m3u8")).unwrap(), config).unwrap();
    assert!(player.is_seekable());
    player.play();
    let start = Instant::now();
    let (mut pulled, mut seeked, mut after) = (0usize, false, Vec::new());
    while start.elapsed() < Duration::from_secs(30) && !matches!(player.state(), PlayerState::Ended | PlayerState::Error(_)) {
        if let Some(f) = player.current_frame()
            && seeked
            && after.last() != Some(&f.pts())
        {
            after.push(f.pts());
        }
        if !seeked && start.elapsed() > Duration::from_secs(1) {
            player.seek(Duration::from_secs(4));
            seeked = true;
        }
        let due = (start.elapsed().as_secs_f64() * 48_000.0) as usize;
        null.pull(due - pulled);
        pulled = due;
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(player.state(), PlayerState::Ended, "{:?}", player.debug_snapshot());
    assert!(after.iter().any(|p| *p >= Duration::from_secs(5)), "played on after the seek: {after:?}");
}

#[test]
fn a_ts_clock_that_wraps_plays_and_seeks() {
    let server = Server::dir(root());
    let mut d = demux(&server.url("wrap/index.m3u8"));
    let streams = d.streams().to_vec();
    let (v0, v1, vn) = span(&streams, &all(&mut d), StreamKind::Video);
    assert!(v0 < Duration::from_millis(100) && v1 > Duration::from_millis(5800), "{v0:?}..{v1:?}");
    assert_eq!(vn, 150);
    // Seek past the wrap from the start: the TS demuxer starts over without the
    // previous segment's clock.
    let mut d = demux(&server.url("wrap/index.m3u8"));
    let at = d.seek(Duration::from_millis(4500)).unwrap();
    assert!(at.abs_diff(Duration::from_secs(4)) < Duration::from_millis(50), "{at:?}");
    let p = std::iter::from_fn(|| d.next_packet().unwrap()).find(|p| p.stream == 1).unwrap();
    assert_eq!(p.pts, at);
}

#[test]
fn a_muxed_default_rendition_plays_the_variants_own_audio() {
    let (video, audio) = (Server::dir(root()), Server::dir(root()));
    video.set_body(
        "muxed.m3u8",
        format!(
            "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Main\",DEFAULT=YES\n\
             #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Commentary\",URI=\"{}\"\n\
             #EXT-X-STREAM-INF:BANDWIDTH=300000,AUDIO=\"aud\"\nts/index.m3u8\n",
            audio.url("multi/audio/index.m3u8")
        ),
    );
    let mut d = demux(&video.url("muxed.m3u8"));
    let names: Vec<String> = d.control().audio_renditions().into_iter().map(|r| r.name).collect();
    assert_eq!(names, ["Main", "Commentary"]);
    let streams = d.streams().to_vec();
    let (_, a1, an) = span(&streams, &all(&mut d), StreamKind::Audio);
    assert!(an > 250 && a1 > Duration::from_millis(5800), "the muxed audio plays: {an} frames to {a1:?}");
    assert_eq!(audio.hits("multi/audio/index.m3u8"), 0, "the commentary is not fetched");
}

#[test]
fn subtitle_renditions_are_listed_and_fetched_on_demand() {
    let server = Server::dir(root());
    server.set_body(
        "master_subs.m3u8",
        "#EXTM3U\n\
         #EXT-X-MEDIA:TYPE=SUBTITLES,NAME=\"Missing group\",URI=\"bad.m3u8\"\n\
         #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"Bad URI\",URI=\"https://[\"\n\
         #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"subs/en.m3u8\"\n\
         #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"Chinese\",LANGUAGE=\"zh\",FORCED=YES,URI=\"subs/zh.m3u8\"\n\
         #EXT-X-STREAM-INF:BANDWIDTH=300000,SUBTITLES=\"subs\"\n\
         ts/index.m3u8\n",
    );
    server.set_body(
        "subs/en.m3u8",
        "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-PLAYLIST-TYPE:VOD\n\
         #EXTINF:6.000,\nseg0.vtt\n\
         #EXTINF:6.000,\nseg1.vtt\n\
         #EXT-X-DISCONTINUITY\n\
         #EXTINF:4.000,\nseg2.vtt\n\
         #EXT-X-ENDLIST\n",
    );
    server.set_body(
        "subs/seg0.vtt",
        "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000\n\n\
         00:01.000 --> 00:03.000\nHello HLS\n\n\
         00:05.000 --> 00:08.000\nSpanning\n",
    );
    server.set_body(
        "subs/seg1.vtt",
        "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000\n\n\
         00:05.000 --> 00:08.000\nSpanning\n",
    );
    server.set_body(
        "subs/seg2.vtt",
        "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:0,LOCAL:00:00:00.000\n\n\
         00:01.000 --> 00:03.000\nAfter break\n",
    );

    let d = demux(&server.url("master_subs.m3u8"));
    let subs = d.control().subtitle_renditions();
    assert_eq!(subs.len(), 2);
    assert_eq!((subs[0].name.as_str(), subs[0].language.as_deref(), subs[0].default, subs[0].forced), ("English", Some("en"), true, false));
    assert_eq!((subs[1].name.as_str(), subs[1].language.as_deref(), subs[1].default, subs[1].forced), ("Chinese", Some("zh"), false, true));
    assert_eq!(server.hits("subs/en.m3u8"), 0, "subtitles are not downloaded until requested");

    let track = alhazen_core::hls::fetch_subtitle_track(&subs[0].uri).unwrap();
    assert_eq!(track.cues().len(), 3);
    assert_eq!(track.active_at(Duration::from_secs(2)).next().unwrap().text, "Hello HLS");
    assert_eq!(track.active_at(Duration::from_secs(6)).next().unwrap().text, "Spanning");
    assert_eq!(track.active_at(Duration::from_secs(14)).next().unwrap().text, "After break");
}

#[test]
fn subtitle_map_supplies_a_shared_webvtt_header() {
    let server = Server::dir(root());
    server.set_body(
        "captions.m3u8",
        "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:6\n\
         #EXT-X-MAP:URI=\"init.vtt\",BYTERANGE=\"6@2\"\n\
         #EXTINF:6,\n0.vtt\n#EXTINF:6,\n1.vtt\n#EXT-X-ENDLIST\n",
    );
    server.set_body("init.vtt", "--WEBVTT--");
    server.set_body("0.vtt", "00:01.000 --> 00:02.000\nOne\n");
    server.set_body("1.vtt", "00:07.000 --> 00:08.000\nTwo\n");
    let url = Url::parse(&server.url("captions.m3u8")).unwrap();
    let track = alhazen_core::hls::fetch_subtitle_track(&url).unwrap();
    assert_eq!(server.hits("init.vtt"), 1);
    assert!(track.skipped().is_empty());
    assert_eq!(track.cues().iter().map(|c| c.text.as_str()).collect::<Vec<_>>(), ["One", "Two"]);
}

#[test]
fn subtitle_fetch_uses_the_main_raw_clock_even_with_nonzero_discontinuity_sequence() {
    let server = Server::dir(root());
    // The packed audio fixture starts at 900000 ticks (10 s). This subtitle's
    // LOCAL zero maps to 12 s, so its first cue belongs at 3 s of playback.
    server.set_body(
        "clock.m3u8",
        "#EXTM3U\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"English\",URI=\"captions.m3u8\"\n\
         #EXT-X-STREAM-INF:BANDWIDTH=128000,SUBTITLES=\"s\"\nmain.m3u8\n",
    );
    for (playlist, segment) in [("main.m3u8", "packed/seg0.aac"), ("captions.m3u8", "body.vtt")] {
        server.set_body(
            playlist,
            format!("#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:7\n#EXTINF:4,\n{segment}\n#EXT-X-ENDLIST\n"),
        );
    }
    server.set_body(
        "body.vtt",
        "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:1080000,LOCAL:00:00:00.000\n\n00:01.000 --> 00:02.000\nShifted\n",
    );
    let d = demux(&server.url("clock.m3u8"));
    let control = d.control();
    let rendition = &control.subtitle_renditions()[0];
    assert_eq!(server.hits("body.vtt"), 0);
    let track = control.fetch_subtitle_track(rendition).unwrap();
    assert_eq!(track.cues()[0].start, Duration::from_secs(3));
    assert!(track.active_at(Duration::from_secs(1)).next().is_none());

    let mut live = control.subtitle_playlist(rendition);
    assert_eq!(live.refresh().unwrap(), None);
    assert_eq!(live.track().cues(), track.cues());
}

#[test]
fn subtitle_follows_the_ts_clock_after_seeking_past_a_wrap() {
    let server = Server::dir(root());
    server.set_body(
        "clock.m3u8",
        "#EXTM3U\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"English\",URI=\"captions.m3u8\"\n\
         #EXT-X-STREAM-INF:BANDWIDTH=300000,SUBTITLES=\"s\"\nwrap/index.m3u8\n",
    );
    server.set_body("captions.m3u8", "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\nbody.vtt\n#EXT-X-ENDLIST\n");
    // The first video PTS in wrap/seg4.ts is 241408 ticks, four seconds
    // after seg0.ts's 8589816000 ticks modulo 2^33. Map LOCAL zero to it.
    server.set_body("body.vtt", "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00.000,MPEGTS:241408\n\n00:00.000 --> 00:01.000\nAfter wrap\n");
    let mut d = demux(&server.url("clock.m3u8"));
    let at = d.seek(Duration::from_millis(4500)).unwrap();
    let control = d.control();
    let track = control.fetch_subtitle_track(&control.subtitle_renditions()[0]).unwrap();
    assert_eq!(track.cues().len(), 1);
    // Converting the wrapped timestamp and its epoch separately can lose a nanosecond.
    assert!(track.cues()[0].start.abs_diff(at) <= Duration::from_nanos(1), "{:?} vs {at:?}", track.cues()[0]);
    assert!(track.active_at(Duration::from_millis(500)).next().is_none());
    assert_eq!(track.active_at(Duration::from_millis(4500)).next().unwrap().text, "After wrap");
}

#[test]
fn subtitle_live_window_reuses_segments_and_keeps_the_clock_when_it_slides() {
    let server = Server::dir(root());
    server.redirect("stable.m3u8", "live/subs.m3u8");
    let playlist = |start, body: &str| format!(
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:{start}\n#EXT-X-MAP:URI=\"init.vtt\"\n{body}"
    );
    server.set_body("live/init.vtt", "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00.000,MPEGTS:900000");
    server.set_body("live/subs.m3u8", playlist(30, "#EXTINF:4,\na.vtt\n#EXTINF:4,\nb.vtt\n"));
    server.set_body("live/a.vtt", "00:01.000 --> 00:02.000\nOld\n\n00:03.000 --> 00:05.000\nAcross\n");
    server.set_body("live/b.vtt", "00:03.000 --> 00:05.000\nAcross\n\n00:07.000 --> 00:09.000\nBridge\n");
    server.set_body("live/c.vtt", "00:07.000 --> 00:09.000\nBridge\n\n00:10.000 --> 00:11.000\nNew\n");
    let mut live = alhazen_core::hls::SubtitlePlaylist::new(Url::parse(&server.url("stable.m3u8")).unwrap());
    assert_eq!(server.hits("stable.m3u8"), 0);
    assert_eq!(live.refresh().unwrap(), Some(Duration::from_secs(4)));
    assert_eq!(live.track().cues().len(), 3);
    assert_eq!(live.refresh().unwrap(), Some(Duration::from_secs(2)));
    server.set_body("live/subs.m3u8", playlist(31, "#EXTINF:4,\nb.vtt\n#EXTINF:4,\nc.vtt\n#EXT-X-ENDLIST\n"));
    server.fail("live/c.vtt", 400, 1);
    assert!(live.refresh().is_err());
    assert_eq!(live.track().cues()[0].text, "Old");
    assert_eq!(live.refresh().unwrap(), None);
    let cues = live.track().cues();
    assert_eq!(cues.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(), ["Across", "Bridge", "New"]);
    assert_eq!(cues[0].start, Duration::from_secs(3));
    assert_eq!(cues[2].start, Duration::from_secs(10));
    assert_eq!(live.track().active_at(Duration::from_secs(8)).count(), 1);
    assert_eq!(live.refresh().unwrap(), None);
    assert_eq!(server.hits("stable.m3u8"), 4);
    assert_eq!(server.hits("live/init.vtt"), 1);
    assert_eq!(server.hits("live/a.vtt"), 1);
    assert_eq!(server.hits("live/b.vtt"), 1);
    assert_eq!(server.hits("live/c.vtt"), 2);
}

#[test]
fn subtitle_event_append_and_byte_range_replacement() {
    let server = Server::dir(root());
    let header = "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXT-X-TARGETDURATION:4\n";
    let one = "WEBVTT\n\n00:01.000 --> 00:03.000\nOne\n";
    let two = "WEBVTT\n\n00:05.000 --> 00:07.000\nTwo\n";
    let three = "WEBVTT\n\n00:05.000 --> 00:07.000\nThree\n";
    server.set_body("data.vtt", format!("{one}{two}{three}"));
    let range = |len, offset| format!("#EXTINF:4,\n#EXT-X-BYTERANGE:{len}@{offset}\ndata.vtt\n");
    let first = range(one.len(), 0);
    let second = range(two.len(), one.len());
    let replacement = range(three.len(), one.len() + two.len());
    let mut live = alhazen_core::hls::SubtitlePlaylist::new(Url::parse(&server.url("event.m3u8")).unwrap());
    server.set_body("event.m3u8", format!("{header}{first}"));
    assert!(live.refresh().unwrap().is_some());
    server.set_body("event.m3u8", header);
    assert!(live.refresh().unwrap().is_some());
    assert_eq!(live.track().cues()[0].text, "One");
    server.set_body("event.m3u8", format!("{header}{first}{second}"));
    assert!(live.refresh().unwrap().is_some());
    assert_eq!(live.track().cues().len(), 2);
    assert_eq!(live.track().cues()[1].text, "Two");
    server.set_body("event.m3u8", format!("{header}{first}{replacement}#EXT-X-ENDLIST\n"));
    assert_eq!(live.refresh().unwrap(), None);
    assert_eq!(live.track().cues()[1].text, "Three");
    assert_eq!(server.hits("data.vtt"), 3);
}

#[test]
fn subtitle_live_restart_and_discontinuity_reanchor_new_segments() {
    let server = Server::dir(root());
    let set = |seq, disc, file: &str, ticks, text: &str| {
        server.set_body("live.m3u8", format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:5\n#EXT-X-MEDIA-SEQUENCE:{seq}\n#EXT-X-DISCONTINUITY-SEQUENCE:{disc}\n#EXTINF:5,\n{file}\n"
        ));
        server.set_body(file, format!(
            "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00.000,MPEGTS:{ticks}\n\n00:01.000 --> 00:02.000\n{text}\n"
        ));
    };
    let mut live = alhazen_core::hls::SubtitlePlaylist::new(Url::parse(&server.url("live.m3u8")).unwrap());
    for (seq, disc, file, ticks, text, at) in [
        (99, 3, "a.vtt", 900000, "First", 1),
        (100, 4, "b.vtt", 90000, "Break", 6),
        (0, 4, "b.vtt", 0, "Restart", 11),
        (1, 4, "c.vtt", 450000, "Next", 16),
    ] {
        set(seq, disc, file, ticks, text);
        assert!(live.refresh().unwrap().is_some());
        assert_eq!(live.track().cues().len(), 1);
        assert_eq!(live.track().cues()[0].text, text);
        assert_eq!(live.track().cues()[0].start, Duration::from_secs(at));
    }
}
