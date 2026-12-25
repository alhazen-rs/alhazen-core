//! Public API tests for `alhazen_core::subtitle` (runs under `--no-default-features`).

use std::borrow::Cow;
use std::time::Duration;

use alhazen_core::demux::MatroskaDemuxer;
use alhazen_core::source::MemorySource;
use alhazen_core::subtitle::{
    EmbeddedSubtitleTrack, HlsVttAssembler, SrtError, SubtitleCodec, SubtitleCue, SubtitleError, SubtitleFormat,
    SubtitleScan, SubtitleTrack, SubtitleTrackInfo, VttSegment, VttTimestampMap, extract_track, extract_tracks,
    extract_tracks_matching, parse_vtt_segment_bytes,
};

#[test]
fn subtitle_types_are_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SubtitleTrack>();
    assert_send_sync::<SubtitleCue>();
    assert_send_sync::<SubtitleError>();
    assert_send_sync::<SubtitleFormat>();
    assert_send_sync::<SubtitleTrackInfo>();
    assert_send_sync::<EmbeddedSubtitleTrack>();
    fn assert_send<T: Send>() {}
    assert_send::<SubtitleScan<'_>>();
    assert_send_sync::<VttTimestampMap>();
    assert_send_sync::<VttSegment>();
    assert_send_sync::<HlsVttAssembler>();
}

#[test]
fn parse_bytes_auto_detects_format_and_encoding() {
    let vtt = "WEBVTT - Episode 1\r\n\
               Kind: captions\r\n\
               Language: zh\r\n\r\n\
               NOTE intro\r\n\r\n\
               00:01.000 --> 00:03.500 align:center\r\n\
               <v 主角>你好，&amp;欢迎！</v>\r\n";
    let (gbk, _, lossy) = encoding_rs::GBK.encode(vtt);
    assert!(!lossy);

    let track = SubtitleTrack::parse_bytes(&gbk);
    assert_eq!(track.format(), Some(SubtitleFormat::WebVtt));
    assert!(track.skipped().is_empty());
    let cues: Vec<_> = track.active_at(Duration::from_secs(2)).collect();
    assert_eq!(cues.len(), 1);
    assert_eq!(cues[0].text, "<v 主角>你好，&amp;欢迎！</v>");
    assert_eq!(cues[0].plain_text(), "你好，&欢迎！");

    let srt = "1\n00:00:01,000 --> 00:00:02,000\nPlain line\n";
    let srt_track = SubtitleTrack::parse_bytes(srt.as_bytes());
    assert_eq!(srt_track.format(), Some(SubtitleFormat::Srt));
    let cue = srt_track.active_at(Duration::from_millis(1500)).next().unwrap();
    assert!(matches!(cue.plain_text(), Cow::Borrowed("Plain line")));
}

#[test]
fn backwards_compatible_srt_api_still_works() {
    let track = SubtitleTrack::from_srt("bad\ntext\n\n00:00:01,000 --> 00:00:02,000\nok\n");
    let skipped: &[SrtError] = track.skipped();
    assert_eq!(skipped.len(), 1);
    assert_eq!(skipped[0].line, 1);
    assert_eq!(skipped[0].to_string(), "invalid SRT at line 1: expected a timing line");
    assert_eq!(
        track.active_at(Duration::from_millis(1500)).map(|c| c.text.as_str()).collect::<Vec<_>>(),
        ["ok"]
    );
}

#[test]
fn explicit_vtt_bytes_entry_handles_utf16_and_skips_bad_blocks() {
    let vtt = "WEBVTT\n\n\
               00:02.000 --> 00:01.000\nbad reversed\n\n\
               00:03.000 --> 00:04.000\n<00:03.200>karaoke <i>line</i>\n";
    let mut bytes = vec![0xFF, 0xFE];
    bytes.extend(vtt.encode_utf16().flat_map(u16::to_le_bytes));

    let track = SubtitleTrack::from_vtt_bytes(&bytes);
    assert_eq!(track.format(), Some(SubtitleFormat::WebVtt));
    assert_eq!(track.skipped().len(), 1);
    assert_eq!(track.skipped()[0].line, 3);
    assert_eq!(track.skipped()[0].format(), Some(SubtitleFormat::WebVtt));
    let cue = track.active_at(Duration::from_millis(3500)).next().unwrap();
    assert_eq!(cue.plain_text(), "karaoke line");
}

#[test]
fn ass_auto_detection_encoding_and_plain_text_cleanup() {
    let ass = "[Script Info]\r\n\
               ScriptType: v4.00+\r\n\r\n\
               [Events]\r\n\
               Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n\
               Comment: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,ignored comment\r\n\
               Dialogue: 0,0:00:01.00,0:00:03.00,Signs,,0,0,0,,{\\p1}m 0 0 l 50 50{\\p0}\r\n\
               Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\an8}第一行\\N第二行，带逗号\r\n";
    let (gbk, _, lossy) = encoding_rs::GBK.encode(ass);
    assert!(!lossy);

    let track = SubtitleTrack::parse_bytes(&gbk);
    assert_eq!(track.format(), Some(SubtitleFormat::Ass));
    assert!(track.skipped().is_empty());
    assert_eq!(track.cues().len(), 1);
    let cue = track.active_at(Duration::from_secs(2)).next().unwrap();
    assert_eq!(cue.plain_text(), "第一行\n第二行，带逗号");
}

#[test]
fn incremental_push_cue_maintains_sorted_and_nested_index() {
    let mut track = SubtitleTrack::empty(Some(SubtitleFormat::WebVtt));
    // Insert out of order with nested intervals and equal starts.
    track.push_cue(SubtitleCue { start: Duration::from_secs(2), end: Duration::from_secs(4), text: "B".into() });
    track.push_cue(SubtitleCue { start: Duration::from_secs(1), end: Duration::from_secs(8), text: "A".into() });
    track.push_cue(SubtitleCue { start: Duration::from_secs(2), end: Duration::from_secs(3), text: "C".into() });
    // Nonpositive interval is ignored.
    track.push_cue(SubtitleCue { start: Duration::from_secs(5), end: Duration::from_secs(5), text: "bad".into() });

    fn at(t: &SubtitleTrack, s: u64) -> Vec<&str> {
        t.active_at(Duration::from_secs(s)).map(|c| c.text.as_str()).collect()
    }
    assert_eq!(at(&track, 2), ["A", "B", "C"]);
    assert_eq!(at(&track, 3), ["A", "B"]);
    assert_eq!(at(&track, 5), ["A"]);
    assert!(at(&track, 8).is_empty());

    track.clear();
    assert!(track.cues().is_empty());
    assert!(at(&track, 2).is_empty());
}

// --- Minimal EBML / Matroska builder for pure-Rust embedded subtitle tests ---

fn ebml_vint_size(n: usize) -> Vec<u8> {
    if n < 0x7F {
        vec![(0x80 | n) as u8]
    } else if n < 0x3FFF {
        vec![(0x40 | (n >> 8)) as u8, (n & 0xFF) as u8]
    } else if n < 0x1F_FFFF {
        vec![0x20 | (n >> 16) as u8, (n >> 8) as u8, n as u8]
    } else {
        panic!("test element too large: {n}");
    }
}

fn ebml_elem(id: u32, body: &[u8]) -> Vec<u8> {
    let id_bytes = id.to_be_bytes();
    let first_nz = id_bytes.iter().position(|&b| b != 0).unwrap_or(3);
    let mut out = Vec::with_capacity(4 + 2 + body.len());
    out.extend_from_slice(&id_bytes[first_nz..]);
    out.extend_from_slice(&ebml_vint_size(body.len()));
    out.extend_from_slice(body);
    out
}

fn ebml_uint(id: u32, v: u64) -> Vec<u8> {
    let bytes = v.to_be_bytes();
    let first_nz = bytes.iter().position(|&b| b != 0).unwrap_or(7);
    ebml_elem(id, &bytes[first_nz..])
}

fn mkv_block(track_num: u8, rel_ts: i16, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + payload.len());
    out.push(0x80 | track_num);
    out.extend_from_slice(&rel_ts.to_be_bytes());
    out.push(0x00); // flags: no lacing
    out.extend_from_slice(payload);
    out
}

fn synthetic_mkv_with_subtitles() -> Vec<u8> {
    synthetic_mkv_with_extra_blocks(&[])
}

fn synthetic_mkv_with_extra_blocks(extra: &[u8]) -> Vec<u8> {
    let ebml_header = ebml_elem(0x1A45_DFA3, &ebml_elem(0x4282, b"matroska"));

    // Info: TimestampScale = 1_000_000 ns (1 ms per tick)
    let info = ebml_elem(0x1549_A966, &ebml_uint(0x2A_D7B1, 1_000_000));

    // Track 1: S_TEXT/UTF8 (English, LanguageBCP47 overrides Language, default)
    let mut t1 = Vec::new();
    t1.extend_from_slice(&ebml_uint(0xD7, 1)); // TrackNumber
    t1.extend_from_slice(&ebml_uint(0x83, 17)); // TrackType = Subtitle
    t1.extend_from_slice(&ebml_elem(0x86, b"S_TEXT/UTF8")); // CodecID
    t1.extend_from_slice(&ebml_elem(0x22_B59C, b"eng")); // Language
    t1.extend_from_slice(&ebml_elem(0x22_B59D, b"en-US")); // LanguageBCP47
    t1.extend_from_slice(&ebml_elem(0x536E, b"English")); // Name
    t1.extend_from_slice(&ebml_uint(0x88, 1)); // FlagDefault
    let track1 = ebml_elem(0xAE, &t1);

    // Track 2: S_TEXT/ASS (Chinese, forced)
    let mut t2 = Vec::new();
    t2.extend_from_slice(&ebml_uint(0xD7, 2));
    t2.extend_from_slice(&ebml_uint(0x83, 17));
    t2.extend_from_slice(&ebml_elem(0x86, b"S_TEXT/ASS"));
    t2.extend_from_slice(&ebml_elem(0x22_B59C, b"chi"));
    t2.extend_from_slice(&ebml_elem(0x22_B59D, b"zh-Hans"));
    t2.extend_from_slice(&ebml_elem(0x536E, "简体中文".as_bytes()));
    t2.extend_from_slice(&ebml_uint(0x88, 0)); // FlagDefault = false
    t2.extend_from_slice(&ebml_uint(0x55AA, 1)); // FlagForced = true
    let track2 = ebml_elem(0xAE, &t2);

    // Track 3: S_HDMV/PGS (Japanese bitmap track)
    let mut t3 = Vec::new();
    t3.extend_from_slice(&ebml_uint(0xD7, 3));
    t3.extend_from_slice(&ebml_uint(0x83, 17));
    t3.extend_from_slice(&ebml_elem(0x86, b"S_HDMV/PGS"));
    t3.extend_from_slice(&ebml_elem(0x22_B59C, b"jpn"));
    t3.extend_from_slice(&ebml_elem(0x536E, b"Japanese PGS"));
    t3.extend_from_slice(&ebml_uint(0x88, 0));
    let track3 = ebml_elem(0xAE, &t3);

    let tracks = ebml_elem(0x1654_AE6B, &[track1, track2, track3].concat());

    // Cluster starting at 1000 ms
    let mut cluster_body = ebml_uint(0xE7, 1000);
    // BlockGroup: Track 1 cue [1500ms, 3500ms)
    let mut bg1 = ebml_elem(0xA1, &mkv_block(1, 500, b"<i>Hello</i>\r\nworld"));
    bg1.extend_from_slice(&ebml_uint(0x9B, 2000)); // BlockDuration = 2000 ms
    cluster_body.extend_from_slice(&ebml_elem(0xA0, &bg1));

    // BlockGroup: Track 2 ASS vector drawing (must be skipped silently)
    let mut bg2 = ebml_elem(0xA1, &mkv_block(2, 500, br"0,0,Signs,,0,0,0,,{\p1}m 0 0 l 20 20{\p0}"));
    bg2.extend_from_slice(&ebml_uint(0x9B, 1000));
    cluster_body.extend_from_slice(&ebml_elem(0xA0, &bg2));

    // BlockGroup: Track 2 ASS dialogue [2000ms, 4500ms)
    let mut bg3 = ebml_elem(
        0xA1,
        &mkv_block(2, 1000, "1,0,Default,,0,0,0,,{\\an8}你好，世界\\N第二行".as_bytes()),
    );
    bg3.extend_from_slice(&ebml_uint(0x9B, 2500));
    cluster_body.extend_from_slice(&ebml_elem(0xA0, &bg3));

    // Track 3: a white pixel at (12, 8). The PCS has a duration, other
    // segments have their own timestamps and no duration.
    let pcs = [0x16, 0, 19, 7, 128, 4, 56, 0x10, 0, 0, 0x80, 0, 0, 1, 0, 1, 0, 0, 0, 12, 0, 8];
    let mut bg4 = ebml_elem(0xA1, &mkv_block(3, 0, &pcs));
    bg4.extend_from_slice(&ebml_uint(0x9B, 1000));
    cluster_body.extend_from_slice(&ebml_elem(0xA0, &bg4));
    let palette = [0x14, 0, 7, 0, 0, 1, 235, 128, 128, 255];
    let object = [0x15, 0, 14, 0, 1, 0, 0xc0, 0, 0, 7, 0, 1, 0, 1, 1, 0, 0];
    for data in [&palette[..], &object, &[0x80, 0, 0]] {
        cluster_body.extend(ebml_elem(0xA3, &mkv_block(3, 50, data)));
    }
    cluster_body.extend_from_slice(extra);

    let cluster = ebml_elem(0x1F43_B675, &cluster_body);
    let segment = ebml_elem(0x1853_8067, &[info, tracks, cluster].concat());
    [ebml_header, segment].concat()
}

#[test]
fn matroska_ass_uses_codec_private_read_order_and_inferred_end_times() {
    use alhazen_core::subtitle::ass::Track;

    let header = b"[Script Info]\nPlayResX: 640\nPlayResY: 360\n[V4+ Styles]\n\
        Format: Name, Alignment, MarginL, Fontsize\nStyle: Caption,8,12,32\n";
    let entry = [
        ebml_uint(0xD7, 3), ebml_uint(0x83, 17), ebml_elem(0x86, b"S_TEXT/ASS"), ebml_elem(0x63A2, header),
    ].concat();
    let tracks = ebml_elem(0x1654_AE6B, &ebml_elem(0xAE, &entry));
    let block = |ts, payload: &[u8]| ebml_elem(0xA3, &mkv_block(3, ts, payload));
    let blocks = [
        ebml_uint(0xE7, 0),
        block(1000, b"2,3,Caption,,0,0,0,,Second"),
        block(1000, br"1,3,Caption,,0,0,9,,{\move(0,0,100,50)}First, part"),
        block(2000, br"3,3,Caption,,0,0,0,,{\p1}m 5 5"),
        block(3000, b"4,0,Caption,,0,0,0,,No end"),
    ].concat();
    let segment = [tracks, ebml_elem(0x1F43_B675, &blocks)].concat();
    let bytes = [ebml_elem(0x1A45_DFA3, &[]), ebml_elem(0x1853_8067, &segment)].concat();
    let open = || MatroskaDemuxer::open(Box::new(MemorySource::new(bytes.clone(), "styled.mkv"))).unwrap();
    let track = Track::extract(&mut open(), 3).unwrap().unwrap();
    let plain = extract_track(&mut open(), 3).unwrap().unwrap();
    assert_eq!(track.text().cues(), plain.track.cues());
    assert_eq!(track.text().cues().len(), 2);
    assert_eq!(track.resolution(), Some((640, 360)));
    let lines = track.active_at(Duration::from_millis(1500));
    assert_eq!(lines[0].runs[0].text, "First, part");
    assert_eq!(lines[0].alignment, 8);
    assert_eq!(lines[0].position, Some((50.0, 25.0)));
    assert_eq!((lines[0].margins.left, lines[0].margins.vertical), (12, 9));
    assert_eq!(lines[1].runs[0].text, "Second");
    assert_eq!(lines[1].runs[0].style.size, Some(32.0));
    assert!(track.active_at(Duration::from_secs(2)).is_empty());
}

#[test]
fn matroska_pgs_uses_composition_timing_across_blocks() {
    use alhazen_core::demux::Demuxer;
    use alhazen_core::subtitle::pgs::Decoder;

    let source = MemorySource::new(synthetic_mkv_with_subtitles(), "bitmap.mkv");
    let mut d = MatroskaDemuxer::open(Box::new(source)).unwrap();
    let info = d.subtitle_tracks().iter().find(|t| t.is_pgs()).unwrap();
    assert!(!info.is_text());
    let id = info.id;
    let stream = d.streams().iter().find(|s| s.id == id).unwrap();
    assert_eq!(stream.kind, alhazen_core::demux::StreamKind::Other);
    assert_eq!(stream.codec, alhazen_core::demux::Codec::Other("S_HDMV/PGS".into()));
    let mut decoder = Decoder::default();
    for _ in 0..3 {
        let packet = d.next_packet_for(id).unwrap().unwrap();
        assert!(decoder.push(&packet).unwrap().is_none());
    }
    let end = d.next_packet_for(id).unwrap().unwrap();
    let display = decoder.push(&end).unwrap().unwrap();
    assert_eq!(display.start, Duration::from_secs(1));
    assert_eq!(display.end, Some(Duration::from_secs(2)));
    assert_eq!((display.width, display.height), (1920, 1080));
    assert_eq!(display.regions.len(), 1);
    let region = &display.regions[0];
    assert_eq!((region.x, region.y, region.width, region.height), (12, 8, 1, 1));
    assert_eq!(region.bgra, [255; 4]);
    assert!(d.next_packet_for(id).unwrap().is_none());
    decoder.finish().unwrap();
}

#[test]
fn indexed_matroska_pgs_expires_at_block_duration_and_can_rewind() {
    use alhazen_core::subtitle::pgs::Track;

    let source = MemorySource::new(synthetic_mkv_with_subtitles(), "bitmap.mkv");
    let mut d = MatroskaDemuxer::open(Box::new(source)).unwrap();
    assert!(Track::extract(&mut d, 1).unwrap().is_none());
    assert!(Track::extract(&mut d, 99).unwrap().is_none());
    let mut track = Track::extract(&mut d, 3).unwrap().unwrap();
    for ms in [2000, 1500, 999, 1000, 1999, 2200, 1200] {
        let result = track.active_at(Duration::from_millis(ms)).unwrap();
        assert_eq!(result.is_some(), (1000..2000).contains(&ms));
        if let Some(display) = result {
            assert_eq!(display.regions[0].bgra, [255; 4]);
        }
    }
}

#[test]
fn short_pgs_replacement_permanently_supersedes_the_previous_display() {
    use alhazen_core::subtitle::pgs::Track;

    // Reposition the previous object at 1500 ms. PCS and END share a single block.
    let update = [0x16, 0, 19, 7, 128, 4, 56, 0x10, 0, 1, 0, 0, 0, 1, 0, 1, 0, 0, 0, 24, 0, 8, 0x80, 0, 0];
    let block = ebml_elem(0xA1, &mkv_block(3, 500, &update));
    let group = ebml_elem(0xA0, &[block, ebml_uint(0x9B, 100)].concat());
    let source = MemorySource::new(synthetic_mkv_with_extra_blocks(&group), "replacement.mkv");
    let mut d = MatroskaDemuxer::open(Box::new(source)).unwrap();
    let mut track = Track::extract(&mut d, 3).unwrap().unwrap();
    let at = Duration::from_millis;
    let first = track.active_at(at(1499)).unwrap().unwrap();
    assert_eq!(first.end, Some(at(1500)));
    assert_eq!(first.regions[0].x, 12);
    assert_eq!(track.active_at(at(1500)).unwrap().unwrap().regions[0].x, 24);
    assert!(track.active_at(at(1600)).unwrap().is_none());
    assert!(track.active_at(at(1900)).unwrap().is_none());
    assert_eq!(track.active_at(at(1450)).unwrap().unwrap().regions[0].x, 12);
}

#[test]
fn dropping_a_scan_stops_in_a_long_gap_between_subtitles() {
    use alhazen_core::demux::Demuxer;
    let entry = |id, kind, codec: &[u8]| {
        ebml_elem(0xAE, &[ebml_uint(0xD7, id), ebml_uint(0x83, kind), ebml_elem(0x86, codec)].concat())
    };
    let tracks = ebml_elem(0x1654_AE6B, &[entry(1, 1, b"V_VP9"), entry(2, 17, b"S_TEXT/UTF8")].concat());
    let blocks = [
        ebml_uint(0xE7, 0),
        ebml_elem(0xA0, &[ebml_elem(0xA1, &mkv_block(2, 0, b"first")), ebml_uint(0x9B, 500)].concat()),
        ebml_elem(0xA3, &mkv_block(1, 800, b"video")).repeat(1000),
        ebml_elem(0xA0, &[ebml_elem(0xA1, &mkv_block(2, 2000, b"last")), ebml_uint(0x9B, 500)].concat()),
    ];
    let cluster = ebml_elem(0x1F43_B675, &blocks.concat());
    let bytes = [ebml_elem(0x1A45_DFA3, &[]), ebml_elem(0x1853_8067, &[tracks, cluster].concat())].concat();
    let mut d = MatroskaDemuxer::open(Box::new(MemorySource::new(bytes, "gap.mkv"))).unwrap();
    {
        let mut scan = SubtitleScan::new(&mut d, |t| t.id == 2).unwrap();
        assert!(!scan.advance(0).unwrap());
        assert_eq!(scan.new_cues(2).count(), 0);
        assert!(!scan.advance(32).unwrap());
        assert_eq!(scan.new_cues(2).map(|c| c.text.as_str()).collect::<Vec<_>>(), ["first"]);
        assert_eq!(scan.new_cues(1).count(), 0);
        assert!(!scan.advance(32).unwrap());
        assert_eq!(scan.new_cues(2).count(), 0);
    }
    // Dropping a scan neither drains nor rewinds its reader.
    assert_eq!(d.next_packet().unwrap().unwrap().data, b"video");
    let remaining = extract_track(&mut d, 2).unwrap().unwrap();
    assert_eq!(remaining.track.cues()[0].text, "last");
}

#[test]
fn a_failed_scan_cannot_publish_a_partial_track() {
    let mut bytes = synthetic_mkv_with_subtitles();
    bytes.truncate(bytes.len() - 1);
    let mut d = MatroskaDemuxer::open(Box::new(MemorySource::new(bytes, "partial.mkv"))).unwrap();
    let mut scan = SubtitleScan::new(&mut d, |t| t.id == 1).unwrap();
    assert!(scan.advance(100).is_err());
    assert_eq!(scan.new_cues(1).count(), 0);
    assert!(scan.advance(1).is_err());
    assert!(scan.finish().is_err());
}

#[test]
fn incremental_scan_matches_full_extraction_and_finishes_only_once() {
    let open = || {
        let source = MemorySource::new(synthetic_mkv_with_subtitles(), "sub.mkv");
        MatroskaDemuxer::open(Box::new(source)).unwrap()
    };
    let mut d = open();
    let mut scan = SubtitleScan::new(&mut d, |_| true).unwrap();
    let mut steps = 0;
    let mut preview = Vec::new();
    loop {
        let done = scan.advance(1).unwrap();
        for id in [1, 2, 3] {
            preview.extend(scan.new_cues(id).map(|c| c.plain_text().into_owned()));
        }
        if done {
            break;
        }
        steps += 1;
        assert!(steps < 20);
    }
    assert_eq!(preview, ["Hello\nworld", "你好，世界\n第二行"]);
    assert!(steps > 1);
    assert!(scan.advance(1).unwrap());
    let result = scan.finish().unwrap();
    let expected = extract_tracks(&mut open()).unwrap();
    assert_eq!(result.len(), expected.len());
    for (actual, expected) in result.iter().zip(expected) {
        assert_eq!(actual.info, expected.info);
        assert_eq!(actual.track.cues(), expected.track.cues());
    }
}

#[test]
fn missing_matroska_durations_follow_display_order_on_each_track() {
    let entry = |id| {
        ebml_elem(0xAE, &[ebml_uint(0xD7, id), ebml_uint(0x83, 17), ebml_elem(0x86, b"S_TEXT/UTF8")].concat())
    };
    let tracks = ebml_elem(0x1654_AE6B, &[entry(1), entry(2)].concat());
    let block = |id, ms, text: &[u8]| ebml_elem(0xA1, &mkv_block(id, ms, text));
    let cluster = ebml_elem(0x1F43_B675, &[
        ebml_uint(0xE7, 0),
        ebml_elem(0xA0, &block(1, 100, b"first")),
        ebml_elem(0xA3, &mkv_block(2, 200, b"other")),
        ebml_elem(0xA0, &[block(1, 900, b"explicit"), ebml_uint(0x9B, 800)].concat()),
        ebml_elem(0xA3, &mkv_block(1, 500, b"second")),
        ebml_elem(0xA0, &block(2, 800, b"")),
        ebml_elem(0xA0, &[block(1, 1100, b"zero"), ebml_uint(0x9B, 0)].concat()),
        ebml_elem(0xA0, &block(1, 2000, b"no end")),
    ].concat());
    let bytes = [ebml_elem(0x1A45_DFA3, &[]), ebml_elem(0x1853_8067, &[tracks, cluster].concat())].concat();
    let open = || MatroskaDemuxer::open(Box::new(MemorySource::new(bytes.clone(), "timing.mkv"))).unwrap();
    let all = extract_tracks(&mut open()).unwrap();
    let times = |track: &SubtitleTrack| {
        track.cues().iter().map(|c| (c.start.as_millis(), c.end.as_millis())).collect::<Vec<_>>()
    };
    assert_eq!(times(&all[0].track), [(100, 500), (500, 900), (900, 1700)]);
    assert_eq!(times(&all[1].track), [(200, 800)]);
    let mut reader = open();
    let mut scan = SubtitleScan::new(&mut reader, |_| true).unwrap();
    assert!(scan.advance(100).unwrap());
    assert_eq!(scan.new_cues(1).map(|c| c.text.as_str()).collect::<Vec<_>>(), ["explicit"]);
    assert_eq!(scan.new_cues(2).count(), 0);
    assert!(scan.advance(1).unwrap());
    assert_eq!(scan.new_cues(1).count(), 0);
    assert_eq!(scan.finish().unwrap()[0].track.cues(), all[0].track.cues());
    for t in all {
        let single = extract_track(&mut open(), t.info.id).unwrap().unwrap();
        assert_eq!(single.track.cues(), t.track.cues());
    }
}

#[test]
fn extracting_one_matroska_track_skips_large_unrelated_blocks() {
    use alhazen_core::source::MediaSource;
    use std::io::{self, Read, Seek, SeekFrom};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counted(MemorySource, Arc<AtomicUsize>);
    impl Read for Counted {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.0.read(buf)?;
            self.1.fetch_add(n, Ordering::Relaxed);
            Ok(n)
        }
    }
    impl Seek for Counted {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.0.seek(pos)
        }
    }
    impl MediaSource for Counted {
        fn byte_len(&self) -> Option<u64> {
            self.0.byte_len()
        }
        fn is_local(&self) -> bool {
            true
        }
        fn is_seekable(&self) -> bool {
            true
        }
        fn is_live(&self) -> bool {
            false
        }
        fn description(&self) -> String {
            self.0.description()
        }
    }

    // Both forms of video block exceed the read-ahead buffer. The subtitle has a two-byte ID.
    let entry = |id, kind, codec: &[u8]| {
        ebml_elem(0xAE, &[ebml_uint(0xD7, id), ebml_uint(0x83, kind), ebml_elem(0x86, codec)].concat())
    };
    let tracks = ebml_elem(0x1654_AE6B, &[
        entry(1, 1, b"V_VP9"),
        entry(130, 17, b"S_TEXT/UTF8"),
        entry(3, 17, b"S_TEXT/UTF8"),
    ].concat());
    let video = mkv_block(1, 0, &vec![0; 512 * 1024]);
    let text = ebml_elem(0xA1, b"\x40\x82\x00\x32\x00Hello");
    let blocks = [
        ebml_uint(0xE7, 1000),
        ebml_elem(0xA3, &video),
        ebml_elem(0xA0, &ebml_elem(0xA1, &video)),
        ebml_elem(0xA0, &[text, ebml_uint(0x9B, 500)].concat()),
        // Interleaved video frames smaller than the ordinary 64 KiB read-ahead window.
        ebml_elem(0xA3, &mkv_block(1, 80, &vec![0; 24 * 1024])).repeat(32),
        ebml_elem(0xA0, &[ebml_elem(0xA1, &mkv_block(3, 90, b"Second")), ebml_uint(0x9B, 500)].concat()),
    ];
    let cluster = ebml_elem(0x1F43_B675, &blocks.concat());
    let bytes = [ebml_elem(0x1A45_DFA3, &[]), ebml_elem(0x1853_8067, &[tracks, cluster].concat())].concat();
    let read = Arc::<AtomicUsize>::default();
    let source = Counted(MemorySource::new(bytes.clone(), "large.mkv"), read.clone());
    let mut demux = MatroskaDemuxer::open(Box::new(source)).unwrap();
    let selected = extract_track(&mut demux, 130).unwrap().unwrap();
    let cues = selected.track.cues();
    assert_eq!(cues.len(), 1);
    assert_eq!(cues[0].plain_text(), "Hello");
    assert_eq!(cues[0].start, Duration::from_millis(1050));
    assert_eq!(cues[0].end, Duration::from_millis(1550));
    let total = read.load(Ordering::Relaxed);
    assert!(total < 256 * 1024, "read {total} bytes for one subtitle");

    read.store(0, Ordering::Relaxed);
    let source = Counted(MemorySource::new(bytes, "large.mkv"), read.clone());
    let mut demux = MatroskaDemuxer::open(Box::new(source)).unwrap();
    let all = extract_tracks(&mut demux).unwrap();
    assert_eq!(all[0].track.cues(), cues);
    assert_eq!(all[1].track.cues()[0].text, "Second");
    let total = read.load(Ordering::Relaxed);
    assert!(total < 256 * 1024, "read {total} bytes for all subtitles");
}

#[test]
fn matching_tracks_share_a_scan_and_metadata_only_queries_preserve_the_cursor() {
    let bytes = synthetic_mkv_with_subtitles();
    let mut d = MatroskaDemuxer::open(Box::new(MemorySource::new(bytes, "languages.mkv"))).unwrap();
    let none = extract_tracks_matching(&mut d, |t| t.id == 99).unwrap();
    assert!(none.is_empty());
    let bitmaps = extract_tracks_matching(&mut d, |t| !t.is_text()).unwrap();
    assert_eq!(bitmaps.len(), 1);
    assert_eq!(bitmaps[0].info.id, 3);
    let mut visited = Vec::new();
    let pair = extract_tracks_matching(&mut d, |t| {
        visited.push(t.id);
        matches!(t.language.as_deref(), Some("zh-Hans" | "en-US"))
    }).unwrap();
    assert_eq!(visited, [1, 2, 3]);
    assert_eq!(pair.len(), 2);
    assert_eq!(pair[0].track.cues()[0].plain_text(), "Hello\nworld");
    assert_eq!(pair[1].track.cues()[0].plain_text(), "你好，世界\n第二行");
}

#[test]
fn selecting_two_of_many_text_tracks_preserves_container_order() {
    let mut entries = Vec::new();
    let mut blocks = ebml_uint(0xE7, 1000);
    for id in (1..=34u8).rev() {
        let entry = [ebml_uint(0xD7, id.into()), ebml_uint(0x83, 17), ebml_elem(0x86, b"S_TEXT/UTF8")].concat();
        entries.extend(ebml_elem(0xAE, &entry));
        let block = mkv_block(id, 0, format!("track {id}").as_bytes());
        blocks.extend(ebml_elem(0xA0, &[ebml_elem(0xA1, &block), ebml_uint(0x9B, 1000)].concat()));
    }
    let segment = [ebml_elem(0x1654_AE6B, &entries), ebml_elem(0x1F43_B675, &blocks)].concat();
    let bytes = [ebml_elem(0x1A45_DFA3, &[]), ebml_elem(0x1853_8067, &segment)].concat();
    let mut d = MatroskaDemuxer::open(Box::new(MemorySource::new(bytes, "many.mkv"))).unwrap();
    let pair = extract_tracks_matching(&mut d, |t| matches!(t.id, 4 | 31)).unwrap();
    let lines: Vec<_> = pair.iter().flat_map(|t| t.track.cues()).map(|c| c.text.as_str()).collect();
    assert_eq!(lines, ["track 31", "track 4"]);
}

#[test]
fn selecting_a_duplicate_matroska_id_never_mixes_tracks() {
    let mut bytes = synthetic_mkv_with_subtitles();
    let id = bytes.windows(3).position(|b| b == [0xd7, 0x81, 2]).unwrap();
    bytes[id + 2] = 1;
    let mut d = MatroskaDemuxer::open(Box::new(MemorySource::new(bytes, "duplicate.mkv"))).unwrap();
    assert!(SubtitleTrackInfo::for_stream_index(&d, 0).is_err());
    assert!(extract_track(&mut d, 1).is_err());
    assert!(extract_tracks_matching(&mut d, |t| t.forced).is_err());
    assert!(extract_tracks(&mut d).is_err());
}

#[test]
fn extracts_embedded_matroska_subtitle_tracks_end_to_end() {
    let mkv = synthetic_mkv_with_subtitles();
    let mut demuxer = MatroskaDemuxer::open(Box::new(MemorySource::new(mkv.clone(), "sub.mkv"))).unwrap();

    let tracks = extract_tracks(&mut demuxer).unwrap();
    assert_eq!(tracks.len(), 3);

    // Track 1: S_TEXT/UTF8
    assert_eq!(tracks[0].info.id, 1);
    assert_eq!(tracks[0].info.codec, SubtitleCodec::SubRip);
    assert_eq!(tracks[0].info.language.as_deref(), Some("en-US"));
    assert_eq!(tracks[0].info.name.as_deref(), Some("English"));
    assert!(tracks[0].info.default);
    assert!(!tracks[0].info.forced);
    assert!(tracks[0].info.is_text());
    assert_eq!(tracks[0].track.cues().len(), 1);
    let cue1 = tracks[0].track.active_at(Duration::from_millis(2000)).next().unwrap();
    assert_eq!(cue1.start, Duration::from_millis(1500));
    assert_eq!(cue1.end, Duration::from_millis(3500));
    assert_eq!(cue1.plain_text(), "Hello\nworld");

    // Track 2: S_TEXT/ASS (drawing filtered out, dialogue kept)
    assert_eq!(tracks[1].info.id, 2);
    assert_eq!(tracks[1].info.codec, SubtitleCodec::Ass);
    assert_eq!(tracks[1].info.language.as_deref(), Some("zh-Hans"));
    assert_eq!(tracks[1].info.name.as_deref(), Some("简体中文"));
    assert!(!tracks[1].info.default);
    assert!(tracks[1].info.forced);
    assert!(tracks[1].info.is_text());
    assert_eq!(tracks[1].track.cues().len(), 1);
    let cue2 = tracks[1].track.active_at(Duration::from_millis(3000)).next().unwrap();
    assert_eq!(cue2.start, Duration::from_millis(2000));
    assert_eq!(cue2.end, Duration::from_millis(4500));
    assert_eq!(cue2.plain_text(), "你好，世界\n第二行");

    // Track 3: S_HDMV/PGS bitmap track surfaced with metadata and empty text track
    assert_eq!(tracks[2].info.id, 3);
    assert_eq!(tracks[2].info.codec, SubtitleCodec::Pgs);
    assert_eq!(tracks[2].info.language.as_deref(), Some("jpn"));
    assert_eq!(tracks[2].info.name.as_deref(), Some("Japanese PGS"));
    assert!(!tracks[2].info.is_text());
    assert!(tracks[2].track.cues().is_empty());

    // Single-track extraction returns only the requested track.
    let mut demuxer2 = MatroskaDemuxer::open(Box::new(MemorySource::new(mkv, "sub.mkv"))).unwrap();
    let single = extract_track(&mut demuxer2, 2).unwrap().unwrap();
    assert_eq!(single.info.id, 2);
    assert_eq!(single.track.cues().len(), 1);
    assert!(extract_track(&mut demuxer2, 99).unwrap().is_none());
}

#[test]
fn hls_vtt_assembler_public_api_handles_utf8_bom_and_dedup() {
    let seg0 = parse_vtt_segment_bytes(
        b"\xEF\xBB\xBFWEBVTT\r\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000\r\n\r\n\
          00:04.000 --> 00:07.000\r\n<v Speaker>Cross &amp; boundary</v>\r\n",
    );
    let seg1 = parse_vtt_segment_bytes(
        b"WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000\n\n\
          00:04.000 --> 00:07.000\n<v Speaker>Cross &amp; boundary</v>\n\n\
          00:08.000 --> 00:10.000\nNext\n",
    );
    let mut assembler = HlsVttAssembler::new();
    assembler.push_segment(0, Duration::ZERO, seg0);
    assembler.push_segment(0, Duration::from_secs(6), seg1);
    assert_eq!(assembler.track().cues().len(), 2);

    let track = assembler.finish();
    let cue = track.active_at(Duration::from_secs(5)).next().unwrap();
    assert_eq!(cue.plain_text(), "Cross & boundary");
    let cue2 = track.active_at(Duration::from_secs(9)).next().unwrap();
    assert_eq!(cue2.text, "Next");
}

#[cfg(feature = "native")]
#[test]
fn mp4_subtitles_keep_container_order_without_reordering_the_general_stream_list() {
    use alhazen_core::demux::{Demuxer, Mp4Demuxer};

    // Synthetic tx3g tracks with a one-second cue followed by a clearing sample.
    let bytes = include_bytes!("fixtures/text_tracks.mp4").to_vec();
    let open = || Mp4Demuxer::open(Box::new(MemorySource::new(bytes.clone(), "text.mp4"))).unwrap();
    let mut demuxer = open();
    let ids: Vec<_> = demuxer.streams().iter().map(|s| s.id).collect();
    assert_eq!(ids, [7, 42]);
    let subtitle_ids: Vec<_> = demuxer.subtitle_tracks().iter().map(|t| t.id).collect();
    assert_eq!(subtitle_ids, [42, 7]);
    let selected = SubtitleTrackInfo::for_stream_index(&demuxer, 0).unwrap().unwrap();
    assert_eq!(selected.id, 7);
    let id = selected.id;
    let track = extract_track(&mut open(), id).unwrap().unwrap();
    assert_eq!(track.track.cues()[0].text, "Second");
    for (id, text) in [(42, "First"), (7, "Second")] {
        let track = extract_track(&mut open(), id).unwrap().unwrap().track;
        assert_eq!(track.cues().len(), 1);
        assert_eq!(track.cues()[0].text, text);
        assert_eq!(track.cues()[0].end, Duration::from_secs(1));
    }
    let tracks = extract_tracks(&mut demuxer).unwrap();
    assert_eq!(tracks[0].info.id, 42);
    assert_eq!(tracks[1].info.id, 7);
}

#[cfg(feature = "native")]
#[test]
fn mp4_extraction_skips_unrelated_payloads() {
    use alhazen_core::demux::Mp4Demuxer;

    let mut bytes = include_bytes!("fixtures/text_tracks.mp4").to_vec();
    // Put the first track's only chunk beyond EOF. Reading the second track must
    // not touch its sibling's payload, even when their timestamps coincide.
    let offset = bytes.windows(4).position(|s| s == b"stco").unwrap() + 12;
    bytes[offset..offset + 4].copy_from_slice(&1_000_000u32.to_be_bytes());
    let open = || Mp4Demuxer::open(Box::new(MemorySource::new(bytes.clone(), "text.mp4"))).unwrap();
    assert!(extract_track(&mut open(), 42).is_err());
    let mut reader = open();
    let mut scan = SubtitleScan::new(&mut reader, |t| t.id == 7).unwrap();
    assert!(!scan.advance(1).unwrap());
    let mut lines: Vec<String> = scan.new_cues(7).map(|c| c.text.clone()).collect();
    assert!(scan.advance(10).unwrap());
    lines.extend(scan.new_cues(7).map(|c| c.text.clone()));
    assert_eq!(lines, ["Second"]);
    assert_eq!(scan.finish().unwrap()[0].track.cues().len(), 1);
    let second = extract_track(&mut open(), 7).unwrap().unwrap();
    assert_eq!(second.track.cues()[0].text, "Second");
}

#[cfg(feature = "native")]
#[test]
fn mp4_duplicate_track_ids_are_ambiguous() {
    use alhazen_core::demux::Mp4Demuxer;

    let mut bytes = include_bytes!("fixtures/text_tracks.mp4").to_vec();
    let id = bytes.windows(4).rposition(|s| s == b"tkhd").unwrap() + 16;
    bytes[id..id + 4].copy_from_slice(&42u32.to_be_bytes());
    assert!(Mp4Demuxer::open(Box::new(MemorySource::new(bytes, "duplicate.mp4"))).is_err());
}

#[cfg(feature = "native")]
#[test]
fn mp4_audio_handlers_are_never_advertised_as_subtitles() {
    use alhazen_core::demux::{Demuxer, Mp4Demuxer, StreamKind};

    // A conflicting tx3g entry must not put the same track in both lists.
    let mut bytes = include_bytes!("fixtures/text_tracks.mp4").to_vec();
    let handler = bytes.windows(4).position(|s| s == b"sbtl").unwrap();
    bytes[handler..handler + 4].copy_from_slice(b"soun");
    let d = Mp4Demuxer::open(Box::new(MemorySource::new(bytes, "conflict.mp4"))).unwrap();
    assert_eq!(d.streams().iter().find(|s| s.id == 42).unwrap().kind, StreamKind::Audio);
    assert_eq!(d.subtitle_tracks().len(), 1);
    assert_eq!(d.subtitle_tracks()[0].id, 7);
}

#[cfg(feature = "native")]
#[test]
fn mp4_default_streams_keep_their_pre_subtitle_order() {
    use alhazen_core::demux::{Demuxer, Mp4Demuxer, StreamKind};

    // Only inspect metadata. Keep the two track IDs in descending file order.
    for (handler, kind) in [(b"soun", StreamKind::Audio), (b"vide", StreamKind::Video)] {
        let mut bytes = include_bytes!("fixtures/text_tracks.mp4").to_vec();
        while let Some(at) = bytes.windows(4).position(|s| s == b"sbtl") {
            bytes[at..at + 4].copy_from_slice(handler);
        }
        let d = Mp4Demuxer::open(Box::new(MemorySource::new(bytes, "tracks.mp4"))).unwrap();
        assert!(d.subtitle_tracks().is_empty());
        assert!(SubtitleTrackInfo::for_stream_index(&d, 0).unwrap().is_none());
        let first = d.streams().iter().find(|s| s.kind == kind && s.default).unwrap();
        assert_eq!(first.id, 7);
    }
}
