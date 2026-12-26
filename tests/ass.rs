//! Styled ASS sidecar tests with hand-written scripts.

use std::time::Duration;

use alhazen_core::subtitle::{SubtitleTrack, ass::{Margins, Track}};

const SCRIPT: &str = r"[Script Info]
PlayResX: 1280
PlayResY: 720
[V4+ Styles]
Format: Fontname, Name, Alignment, MarginL, MarginR, MarginV, Fontsize, PrimaryColour, Bold
Style: Sans,Default,2,10,20,30,28,&H80402010,-1
Style: Serif,Sign,9,5,6,7,50,&H00FFFFFF,0
[Events]
Format: End, Layer, Start, MarginR, Style, MarginL, Text
Dialogue: 0:00:05.00,3,0:00:02.00,99,Sign,0,{\pos(70,20)\an7}招牌
Dialogue: 0:00:04.00,0,0:00:01.00,0,Default,55,Hello, world!\N{\i1}two
Dialogue: 0:00:05.00,3,0:00:01.00,0,Default,0,Last
Dialogue: broken,0,0:00:00.00,0,Default,0,invalid
";

#[test]
fn layers_keep_script_order_without_reordering_plain_cues() {
    let track = Track::parse_bytes(SCRIPT.as_bytes());
    let plain = SubtitleTrack::from_ass(SCRIPT);
    assert_eq!(track.text().cues(), plain.cues());
    assert_eq!(track.text().skipped(), plain.skipped());
    assert_eq!(track.text().skipped().len(), 1);
    assert_eq!(track.resolution(), Some((1280, 720)));
    let lines = track.active_at(Duration::from_secs(2));
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0].margins, Margins { left: 55, right: 20, vertical: 30 });
    assert_eq!(lines[0].alignment, 2);
    assert_eq!(lines[0].position, None);
    assert_eq!(lines[0].runs[0].text, "Hello, world!\n");
    assert_eq!(lines[0].runs[0].style.color, [16, 32, 64, 127]);
    assert!(lines[0].runs[0].style.bold);
    assert!(!lines[0].runs[0].style.italic);
    assert!(lines[0].runs[1].style.italic);
    assert_eq!(lines[1].runs[0].text, "招牌");
    assert_eq!(lines[1].runs[0].style.size, Some(50.0));
    assert_eq!(lines[1].runs[0].style.font.as_deref(), Some("Serif"));
    assert_eq!(lines[1].alignment, 7);
    assert_eq!(lines[1].position, Some((70.0, 20.0)));
    assert_eq!(lines[1].margins, Margins { left: 5, right: 99, vertical: 7 });
    assert_eq!(lines[2].runs[0].text, "Last");
    assert_eq!(track.active_at(Duration::from_secs(4)).len(), 2);
    assert!(track.active_at(Duration::from_secs(5)).is_empty());
}

#[test]
fn inline_styles_reset_without_leaking_across_drawings_or_transforms() {
    let script = format!(r"{SCRIPT}Dialogue: 0:00:01.00,0,0:00:00.00,0,Default,0,{{\b0\u1\fs35\fnMono\alpha&H80&\c&H0000FF&\bord3\shad4\3c&H00FF00&\3a&H00&}}A{{\rSign}}B{{\t(0,200,\fs120\c&H0&)\s1}}C{{\p1}}m 0 0 l 1 2{{\r}}D");
    let track = Track::parse(&script);
    let lines = track.active_at(Duration::ZERO);
    let runs = lines[0].runs;
    assert_eq!(runs.iter().map(|run| run.text.as_str()).collect::<String>(), "ABCD");
    assert_eq!(lines[0].cue.plain_text(), "ABCD");
    assert_eq!(runs[0].style.color, [255, 0, 0, 127]);
    assert_eq!(runs[0].style.outline_color, [0, 255, 0, 255]);
    assert_eq!(runs[0].style.shadow_color[3], 127);
    assert_eq!((runs[0].style.outline, runs[0].style.shadow), (3.0, 4.0));
    assert_eq!(runs[0].style.font.as_deref(), Some("Mono"));
    assert_eq!(runs[0].style.size, Some(35.0));
    assert!(runs[0].style.underline && !runs[0].style.bold);
    assert_eq!(runs[1].style.font.as_deref(), Some("Serif"));
    assert_eq!(runs[2].style.size, Some(50.0));
    assert_eq!(runs[2].style.color, [255; 4]);
    assert!(runs[2].style.strikeout);
    assert_eq!(runs[3].style.size, Some(28.0));
    assert!(!runs[3].style.strikeout);
}

#[test]
fn movement_is_relative_to_event_time_even_after_seeking_back() {
    let track = Track::parse(r"[Events]
Format: Start, End, Text
Dialogue: 0:00:10.00,0:00:14.00,{\move(-20,40,80,140,500,1500)}one
Dialogue: 0:00:10.00,0:00:14.00,{\move(0,0,400,200)}two
Dialogue: 0:00:10.00,0:00:14.00,{\move(0,0,400,200,0,0)}three");
    for (ms, point) in [(12_000, (80.0, 140.0)), (10_000, (-20.0, 40.0)), (11_000, (30.0, 90.0))] {
        let lines = track.active_at(Duration::from_millis(ms));
        assert_eq!(lines[0].position, Some(point));
        let x = (ms - 10_000) as f64 / 10.0;
        assert_eq!(lines[1].position, Some((x, x / 2.0)));
        assert_eq!(lines[2].position, lines[1].position);
    }
}

#[test]
fn fades_use_event_boundaries_and_leave_the_style_alpha_intact() {
    let track = Track::parse(r"[Events]
Format: Start, End, Text
Dialogue: 0:00:01.00,0:00:05.00,{\fad(1000,500)\1a&H80&}one
Dialogue: 0:00:01.00,0:00:05.00,{\fade(255,0,255,0,1000,3500,4000)}two
Dialogue: 0:00:01.00,0:00:05.00,{\fade(255,0,255,0,0,4000,4000)}three");
    for (ms, expected) in [(4750, 0.5), (1000, 0.0), (1500, 0.5), (2000, 1.0), (4500, 1.0)] {
        let lines = track.active_at(Duration::from_millis(ms));
        assert_eq!(lines[0].opacity, expected);
        assert_eq!(lines[0].runs[0].style.color[3], 127);
        assert_eq!(lines[1].opacity, expected);
        assert_eq!(lines[2].opacity, 1.0);
    }
    assert!(track.active_at(Duration::from_secs(5)).is_empty());
}

#[test]
fn legacy_alignment_and_invalid_overrides_do_not_hide_dialogue() {
    let track = Track::parse(r"[Script Info]
PlayResX: 640
[V4 Styles]
Format: Name, Alignment, PrimaryColour, Fontsize
Style: Default,6,255,20
[Events]
Dialogue: Marked=0,0:00:00.00,0:00:01.00,Unknown,,0,0,0,,{\an99\pos(NaN,0)\fsinf\1a&HFFF&}Hi
Dialogue: Marked=0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{\a10}Middle");
    assert!(track.resolution().is_none());
    let lines = track.active_at(Duration::ZERO);
    assert_eq!(lines[0].alignment, 8);
    assert_eq!(lines[0].position, None);
    assert_eq!(lines[0].runs[0].style.size, Some(20.0));
    assert_eq!(lines[0].runs[0].style.color, [255, 0, 0, 255]);
    assert_eq!(lines[1].alignment, 5);
}
