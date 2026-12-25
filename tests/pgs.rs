//! Hand-built Blu-ray graphics segments. No external fixtures or decoder.

use std::time::Duration;

use alhazen_core::demux::{Packet, TimedPacket};
use alhazen_core::subtitle::pgs::{Decoder, SupReader, Track};

fn segment(kind: u8, data: &[u8]) -> Vec<u8> {
    let mut out = vec![kind];
    out.extend((data.len() as u16).to_be_bytes());
    out.extend(data);
    out
}

fn packet(data: Vec<u8>) -> TimedPacket {
    let packet = Packet { stream: 3, generation: 0, pts: Duration::from_secs(2), keyframe: false, data };
    TimedPacket { packet, duration: None }
}

const PLACE: &[u8] = &[0, 7, 0, 0, 0, 20, 0, 15];
const END: &[u8] = &[0x80, 0, 0];
const WHITE: [u8; 4] = [255; 4];
const RED: [u8; 4] = [0, 1, 255, 128];

fn pcs(state: u8, update: bool, placements: &[&[u8]]) -> Vec<u8> {
    let mut data = vec![7, 128, 4, 56, 0x10, 0, 1, state, u8::from(update) << 7, 2, placements.len() as u8];
    for item in placements {
        data.extend(*item);
    }
    segment(0x16, &data)
}

fn colors() -> Vec<u8> {
    segment(0x14, &[2, 0, 1, 235, 128, 128, 255, 2, 63, 240, 102, 128])
}

fn object(width: u16, height: u16, pixels: &[u8]) -> Vec<u8> {
    let mut data = vec![0, 7, 1, 0xc0, 0, 0, (pixels.len() + 4) as u8];
    data.extend(width.to_be_bytes());
    data.extend(height.to_be_bytes());
    data.extend(pixels);
    segment(0x15, &data)
}

fn display(image: Vec<u8>) -> TimedPacket {
    packet([pcs(0x80, false, &[PLACE]), colors(), image, END.to_vec()].concat())
}

#[test]
fn fragmented_object_is_published_only_at_end() {
    let mut decoder = Decoder::default();
    let first = segment(0x15, &[0, 7, 1, 0x80, 0, 0, 10, 0, 3, 0, 1, 1, 0, 0x82]);
    let last = segment(0x15, &[0, 7, 1, 0x40, 2, 0, 0]);
    for part in [pcs(0x80, false, &[PLACE]), colors(), first, last] {
        assert!(decoder.push(&packet(part)).unwrap().is_none());
    }
    let result = decoder.push(&packet(END.to_vec())).unwrap().unwrap();
    assert_eq!(result.end, None);
    assert_eq!(result.regions[0].bgra, [WHITE, RED, RED].concat());
    decoder.finish().unwrap();
}

#[test]
fn short_and_extended_runs_stay_on_their_row() {
    let image = object(67, 2, &[0, 3, 0, 0xc0, 64, 1, 0, 0, 0, 0x40, 64, 0, 0x83, 2, 0, 0]);
    let result = Decoder::default().push(&display(image)).unwrap().unwrap();
    let pixels = &result.regions[0].bgra;
    assert_eq!(pixels.len(), 67 * 2 * 4);
    assert_eq!(&pixels[..12], &[0; 12]);
    assert_eq!(&pixels[12..268], &WHITE.repeat(64));
    assert_eq!(&pixels[268..524], &[0; 256]);
    assert_eq!(&pixels[524..], &RED.repeat(3));
}

#[test]
fn sparse_palette_update_reuses_objects_then_empty_composition_clears() {
    let mut decoder = Decoder::default();
    let original = decoder.push(&display(object(2, 1, &[1, 2, 0, 0]))).unwrap().unwrap();
    let update = segment(0x14, &[2, 1, 1, 16, 128, 128, 64]);
    let mut change = packet([pcs(0, true, &[]), update, END.to_vec()].concat());
    change.packet.pts = Duration::from_secs(3);
    let updated = decoder.push(&change).unwrap().unwrap();
    assert_eq!(original.regions[0].bgra, [WHITE, RED].concat());
    assert_eq!(updated.start, change.packet.pts);
    assert_eq!(updated.regions[0].bgra, [[0, 0, 0, 64], RED].concat());
    let clear = packet([pcs(0, false, &[]), END.to_vec()].concat());
    assert!(decoder.push(&clear).unwrap().unwrap().regions.is_empty());
}

#[test]
fn crops_then_clips_to_windows_and_plane_in_composition_order() {
    let cropped = [0, 7, 0, 0xc0, 0, 20, 0, 15, 0, 1, 0, 0, 0, 2, 0, 2];
    let right = [0, 7, 1, 0, 7, 127, 0, 0];
    let windows = segment(0x17, &[2, 0, 0, 21, 0, 16, 0, 1, 0, 1, 1, 7, 127, 0, 0, 0, 1, 0, 2]);
    let image = object(3, 2, &[1, 1, 1, 0, 0, 1, 1, 2, 0, 0]);
    let data = [pcs(0x80, false, &[&cropped, &right]), windows, colors(), image, END.to_vec()].concat();
    let result = Decoder::default().push(&packet(data)).unwrap().unwrap();
    assert_eq!(result.regions.len(), 2);
    let first = &result.regions[0];
    assert!(first.forced);
    assert_eq!((first.x, first.y, first.width, first.height), (21, 16, 1, 1));
    assert_eq!(first.bgra, RED);
    let second = &result.regions[1];
    assert!(!second.forced);
    assert_eq!((second.x, second.width), (1919, 1));
    assert_eq!(second.bgra, WHITE.repeat(2));
}

#[test]
fn stream_generation_and_epoch_boundaries_discard_old_images() {
    let initial = display(object(1, 1, &[1, 0, 0]));
    for case in 0..5 {
        let mut decoder = Decoder::default();
        decoder.push(&initial).unwrap();
        let state = match case { 0 => 0x80, 1 => 0x40, _ => 0 };
        let mut reuse = packet([pcs(state, false, &[PLACE]), colors(), END.to_vec()].concat());
        match case {
            2 => reuse.packet.generation += 1,
            3 => reuse.packet.stream += 1,
            4 => decoder.reset(),
            _ => {}
        }
        assert!(decoder.push(&reuse).is_err());
        assert!(decoder.push(&initial).unwrap().is_some());
    }
}

#[test]
fn corrupt_input_fails_without_publishing_or_leaking_state() {
    let initial = display(object(1, 1, &[1, 0, 0]));
    let mut decoder = Decoder::default();
    for bad in [
        object(1, 1, &[0, 2, 0, 0]),
        object(1, 1, &[0, 0]),
        object(1, 1, &[0, 0x81]),
        object(1, 2, &[1, 1, 0, 0]),
        object(u16::MAX, u16::MAX, &[1]),
        segment(0x15, &[0, 7, 1, 0x40, 1]),
        segment(0x15, &[0, 7, 1, 0x80, 0, 0, 9, 0, 1, 0, 1, 1]),
        segment(0x15, &[0, 7, 1, 0xc0, 0, 0, 9, 0, 1, 0, 1, 1]),
        segment(0x14, &[2, 0, 1, 235]),
    ] {
        assert!(decoder.push(&initial).unwrap().is_some());
        assert!(decoder.push(&display(bad)).is_err());
        let reuse = packet([pcs(0, false, &[PLACE]), END.to_vec()].concat());
        assert!(decoder.push(&reuse).is_err());
    }
    for len in 0..initial.packet.data.len() {
        let mut decoder = Decoder::default();
        if let Ok(result) = decoder.push(&packet(initial.packet.data[..len].to_vec())) {
            assert!(result.is_none());
            assert!(decoder.finish().is_err());
        }
    }
}

fn sup(pts: u32, segment: &[u8]) -> Vec<u8> {
    let mut out = b"PG".to_vec();
    out.extend(pts.to_be_bytes());
    out.extend([0; 4]);
    out.extend(segment);
    out
}

#[test]
fn sup_reader_uses_only_composition_pts_across_rollover() {
    let bytes = [
        sup(u32::MAX - 44_999, &pcs(0x80, false, &[PLACE])),
        sup(0, &colors()),
        sup(u32::MAX, &object(1, 1, &[2, 0, 0])),
        sup(1, END),
        sup(45_000, &pcs(0, false, &[])),
        sup(45_000, END),
    ].concat();
    let mut reader = SupReader::new(bytes.as_slice());
    let image = reader.next().unwrap().unwrap();
    let clear = reader.next().unwrap().unwrap();
    assert_eq!(image.regions[0].bgra, RED);
    assert!(clear.regions.is_empty());
    assert_eq!(clear.start - image.start, Duration::from_secs(1));
    assert!(reader.next().is_none());
}

#[test]
fn sup_reader_reports_truncation_once_and_stops() {
    let pcs = sup(90_000, &pcs(0, false, &[]));
    let complete = [pcs, sup(0, END)].concat();
    for len in 1..complete.len() {
        let mut reader = SupReader::new(&complete[..len]);
        assert!(reader.next().unwrap().is_err());
        assert!(reader.next().is_none());
    }
    let mut bad = complete.clone();
    bad[0] = 0;
    assert!(SupReader::new(bad.as_slice()).next().unwrap().is_err());
    let clear = SupReader::new(complete.as_slice()).next().unwrap().unwrap();
    assert_eq!(clear.start, Duration::from_secs(1));
}

fn sup_set(pts: u32, pcs: Vec<u8>, parts: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = sup(pts, &pcs);
    for part in parts {
        bytes.extend(sup(0, part));
    }
    bytes.extend(sup(0, END));
    bytes
}

#[test]
fn indexed_sup_seeks_rebuild_palette_and_object_state() {
    let bytes = [
        sup_set(90_000, pcs(0x80, false, &[PLACE]), &[colors(), object(1, 1, &[1, 0, 0])]),
        sup_set(180_000, pcs(0, true, &[]), &[segment(0x14, &[2, 1, 1, 16, 128, 128, 64])]),
        sup_set(270_000, pcs(0, false, &[]), &[]),
        sup_set(360_000, pcs(0, false, &[PLACE]), &[]),
        sup_set(450_000, pcs(0x40, false, &[PLACE]), &[colors(), object(1, 1, &[2, 0, 0])]),
    ].concat();
    let mut track = Track::from_sup(bytes.as_slice()).unwrap();
    let at = Duration::from_millis;
    let dark = [0, 0, 0, 64];
    for (ms, expected) in [
        (4500, Some(dark)), (3000, None), (1500, Some(WHITE)), (999, None),
        (2000, Some(dark)), (1999, Some(WHITE)), (5000, Some(RED)), (4000, Some(dark)),
        (6000, Some(RED)), (1000, Some(WHITE)),
    ] {
        let actual = track.active_at(at(ms)).unwrap().map(|d| d.regions[0].bgra.as_slice());
        assert_eq!(actual, expected.as_ref().map(|p| p.as_slice()), "at {ms} ms");
    }
    let first = track.active_at(at(1200)).unwrap().unwrap();
    assert_eq!(first.end, Some(at(2000)));
    let pixels = first.regions[0].bgra.as_ptr();
    assert_eq!(track.active_at(at(1900)).unwrap().unwrap().regions[0].bgra.as_ptr(), pixels);
    assert_eq!(track.active_at(at(5000)).unwrap().unwrap().end, None);
}

#[test]
fn indexed_sup_keeps_decode_order_at_equal_timestamps_and_unwraps_pts() {
    let first = u32::MAX - 44_999;
    let bytes = [
        sup_set(first, pcs(0x80, false, &[PLACE]), &[colors(), object(1, 1, &[1, 0, 0])]),
        sup_set(first, pcs(0, true, &[]), &[segment(0x14, &[2, 1, 1, 63, 240, 102, 128])]),
        sup_set(45_000, pcs(0, false, &[]), &[]),
    ].concat();
    let start = SupReader::new(bytes.as_slice()).next().unwrap().unwrap().start;
    let mut track = Track::from_sup(bytes.as_slice()).unwrap();
    assert_eq!(track.active_at(start).unwrap().unwrap().regions[0].bgra, RED);
    assert!(track.active_at(start + Duration::from_secs(1)).unwrap().is_none());
}

#[test]
fn index_rejects_truncated_sets_and_recovers_at_independent_compositions() {
    let bad = sup_set(90_000, pcs(0x80, false, &[PLACE]), &[colors(), object(1, 1, &[0, 2, 0, 0])]);
    let good = sup_set(180_000, pcs(0x40, false, &[PLACE]), &[colors(), object(1, 1, &[1, 0, 0])]);
    assert!(Track::from_sup(&good[..good.len() - 13]).is_err());
    assert!(Track::from_sup([good.clone(), bad.clone()].concat().as_slice()).is_err());
    let mut track = Track::from_sup([bad, good].concat().as_slice()).unwrap();
    for _ in 0..2 {
        assert_eq!(track.active_at(Duration::from_secs(2)).unwrap().unwrap().regions[0].bgra, WHITE);
        assert!(track.active_at(Duration::from_secs(1)).is_err());
    }
}

// Use the player's audio clock. A MockClock advances by the supplied duration
// regardless of playback speed, so it cannot exercise time-stretched playback.
#[cfg(feature = "native")]
#[test]
fn graphics_and_styled_text_follow_the_audio_clock_across_speed_changes() {
    use alhazen_core::audio::{AudioOutputConfig, NullOutput};
    use alhazen_core::demux::WavDemuxer;
    use alhazen_core::source::MemorySource;
    use alhazen_core::subtitle::ass;
    use alhazen_core::{Player, PlayerConfig};
    use std::time::Instant;

    // Three seconds of silent, mono 16-bit PCM at 48 kHz.
    let size = 3u32 * 48_000 * 2;
    let mut wav = b"RIFF".to_vec();
    wav.extend((36 + size).to_le_bytes());
    wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    wav.extend(48_000u32.to_le_bytes());
    wav.extend(96_000u32.to_le_bytes());
    wav.extend(b"\x02\0\x10\0data");
    wav.extend(size.to_le_bytes());
    wav.resize(44 + size as usize, 0);
    let reader = WavDemuxer::open(Box::new(MemorySource::new(wav, "silent.wav"))).unwrap();
    let out = NullOutput::new(48_000, 2);
    let config = PlayerConfig { audio_output: AudioOutputConfig::Null(out.clone()), ..Default::default() };
    let player = Player::open_with_demuxer(Box::new(reader), true, config).unwrap();

    let bytes = [
        sup_set(45_000, pcs(0x80, false, &[PLACE]), &[colors(), object(1, 1, &[1, 0, 0])]),
        sup_set(90_000, pcs(0, false, &[]), &[]),
    ].concat();
    let mut graphics = Track::from_sup(bytes.as_slice()).unwrap();
    let text = ass::Track::parse(r"[Events]
Format: Start, End, Text
Dialogue: 0:00:00.50,0:00:01.00,{\move(0,0,500,0)\fad(500,0)}Hello");

    let ms = Duration::from_millis;
    let play_until = |target: Duration, step: Duration| {
        player.play();
        let start = Instant::now();
        let mut saw_full_step = false;
        while player.position() < target {
            assert!(start.elapsed() < Duration::from_secs(5), "stuck at {:?}", player.position());
            let before = player.position();
            out.pull(48); // One millisecond at the output device.
            let delta = player.position() - before;
            assert!(delta <= step, "clock advanced by {delta:?}, expected at most {step:?}");
            saw_full_step |= delta == step;
            if delta.is_zero() {
                std::thread::sleep(ms(1));
            }
        }
        assert!(saw_full_step);
        player.pause();
    };

    player.set_speed(2.0);
    player.seek(Duration::ZERO); // Discard any audio already queued at normal speed.
    play_until(ms(625), ms(2));
    let position = player.position();
    assert_eq!(graphics.active_at(position).unwrap().unwrap().regions[0].bgra, WHITE);
    let line = &text.active_at(position)[0];
    let x = line.position.unwrap().0;
    assert!((125.0..127.0).contains(&x));
    assert!((0.25..0.254).contains(&line.opacity));
    out.pull(4800);
    assert_eq!(player.position(), position);

    player.set_speed(0.5);
    player.seek(ms(900));
    play_until(ms(1000), Duration::from_micros(500));
    assert!(graphics.active_at(player.position()).unwrap().is_none());
    assert!(text.active_at(player.position()).is_empty());
    player.seek(ms(750));
    assert_eq!(graphics.active_at(player.position()).unwrap().unwrap().regions[0].bgra, WHITE);
    assert_eq!(text.active_at(player.position())[0].position, Some((250.0, 0.0)));
}
