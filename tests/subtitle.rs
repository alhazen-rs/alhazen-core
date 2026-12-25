//! Public API tests for `alhazen_core::subtitle` (runs under `--no-default-features`).

use std::borrow::Cow;
use std::time::Duration;

use alhazen_core::demux::{Codec, MatroskaDemuxer};
use alhazen_core::source::MemorySource;
use alhazen_core::subtitle::{
    EmbeddedSubtitleTrack, HlsVttAssembler, SrtError, SubtitleCue, SubtitleError, SubtitleFormat,
    SubtitleTrack, SubtitleTrackInfo, VttSegment, VttTimestampMap, extract_track, extract_tracks,
    parse_vtt_segment_bytes,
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

    // BlockGroup: Track 3 bitmap packet (ignored by text decoder)
    let mut bg4 = ebml_elem(0xA1, &mkv_block(3, 0, &[0x16, 0x00, 0x01]));
    bg4.extend_from_slice(&ebml_uint(0x9B, 1000));
    cluster_body.extend_from_slice(&ebml_elem(0xA0, &bg4));

    let cluster = ebml_elem(0x1F43_B675, &cluster_body);
    let segment = ebml_elem(0x1853_8067, &[info, tracks, cluster].concat());
    [ebml_header, segment].concat()
}

#[test]
fn extracts_embedded_matroska_subtitle_tracks_end_to_end() {
    let mkv = synthetic_mkv_with_subtitles();
    let mut demuxer = MatroskaDemuxer::open(Box::new(MemorySource::new(mkv.clone(), "sub.mkv"))).unwrap();

    let tracks = extract_tracks(&mut demuxer).unwrap();
    assert_eq!(tracks.len(), 3);

    // Track 1: S_TEXT/UTF8
    assert_eq!(tracks[0].info.id, 1);
    assert_eq!(tracks[0].info.codec, Codec::SubRip);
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
    assert_eq!(tracks[1].info.codec, Codec::Ass);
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
    assert_eq!(tracks[2].info.codec, Codec::Other("S_HDMV/PGS".into()));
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
fn mp4_streams_keep_container_order_even_when_track_ids_decrease() {
    use alhazen_core::demux::{Demuxer, Mp4Demuxer};

    // Synthetic tx3g tracks with a one-second cue followed by a clearing sample.
    let bytes = include_bytes!("fixtures/text_tracks.mp4").to_vec();
    let open = || Mp4Demuxer::open(Box::new(MemorySource::new(bytes.clone(), "text.mp4"))).unwrap();
    let mut demuxer = open();
    let ids: Vec<_> = demuxer.streams().iter().map(|s| s.id).collect();
    assert_eq!(ids, [42, 7]);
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
