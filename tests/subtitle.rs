//! Public API tests for `alhazen_core::subtitle` (runs under `--no-default-features`).

use std::borrow::Cow;
use std::time::Duration;

use alhazen_core::subtitle::{SrtError, SubtitleCue, SubtitleError, SubtitleFormat, SubtitleTrack};

#[test]
fn subtitle_types_are_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SubtitleTrack>();
    assert_send_sync::<SubtitleCue>();
    assert_send_sync::<SubtitleError>();
    assert_send_sync::<SubtitleFormat>();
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
