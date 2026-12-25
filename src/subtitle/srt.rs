//! SubRip (`.srt`) parser.

use std::time::Duration;

use super::{
    SubtitleCue, SubtitleError, SubtitleFormat, SubtitleTrack, normalize_line_endings,
    parse_fraction_millis,
};

pub(super) fn parse(input: &str) -> SubtitleTrack {
    let normalized = normalize_line_endings(input.strip_prefix('\u{feff}').unwrap_or(input));
    let mut lines = normalized.lines().enumerate();
    let mut cues = Vec::new();
    let mut skipped = Vec::new();

    while let Some((mut i, mut timing)) = lines.find(|(_, line)| !line.trim().is_empty()) {
        if timing.trim().bytes().all(|b| b.is_ascii_digit()) {
            match lines.next() {
                Some((j, line)) if !line.trim().is_empty() => (i, timing) = (j, line),
                _ => {
                    skipped.push(SubtitleError::new(
                        Some(SubtitleFormat::Srt),
                        i + 1,
                        "missing timing after cue number",
                    ));
                    continue;
                }
            }
        }
        // The block's text runs to the next blank line, read even when the timing is bad
        // so the next block starts in the right place.
        let mut text = String::new();
        for (_, line) in lines.by_ref() {
            if line.trim().is_empty() {
                break;
            }
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(line);
        }
        match cue(timing, text) {
            Ok(cue) => cues.push(cue),
            Err(reason) => skipped.push(SubtitleError::new(Some(SubtitleFormat::Srt), i + 1, reason)),
        }
    }

    SubtitleTrack::from_parts(Some(SubtitleFormat::Srt), cues, skipped)
}

/// Returns true if `line` has the `start --> end` shape of an SRT timing line.
pub(super) fn looks_like_timing(line: &str) -> bool {
    let Some((start, end)) = line.split_once("-->") else {
        return false;
    };
    timestamp(start.trim()).is_some()
        && timestamp(end.split_whitespace().next().unwrap_or("")).is_some()
}

fn cue(timing: &str, text: String) -> Result<SubtitleCue, &'static str> {
    let (start, end) = timing.split_once("-->").ok_or("expected a timing line")?;
    let start = timestamp(start.trim()).ok_or("invalid start time")?;
    // Anything after the end time (position data) is ignored.
    let end = timestamp(end.split_whitespace().next().unwrap_or("")).ok_or("invalid end time")?;
    if end <= start {
        return Err("end must be after start");
    }
    if text.is_empty() {
        return Err("missing subtitle text");
    }
    Ok(SubtitleCue { start, end, text })
}

// H:M:S,fraction, each of hours, minutes and seconds one digit or more (minutes and seconds at
// most two), the fraction one to three digits of a second. A period is accepted for the comma.
fn timestamp(s: &str) -> Option<Duration> {
    let (hours, rest) = s.split_once(':')?;
    let (minutes, rest) = rest.split_once(':')?;
    let (seconds, fraction) = rest.split_once([',', '.'])?;
    let digits = |s: &str, max: usize| !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(hours, 20) || !digits(minutes, 2) || !digits(seconds, 2) {
        return None;
    }
    let minutes: u64 = minutes.parse().ok()?;
    let seconds: u64 = seconds.parse().ok()?;
    if minutes >= 60 || seconds >= 60 {
        return None;
    }
    let whole = hours.parse::<u64>().ok()?.checked_mul(3600)?.checked_add(minutes * 60 + seconds)?;
    let millis = parse_fraction_millis(fraction)?;
    Some(Duration::new(whole, millis * 1_000_000))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(track: &SubtitleTrack, ms: u64) -> Vec<&str> {
        track.active_at(Duration::from_millis(ms)).map(|cue| cue.text.as_str()).collect()
    }

    #[test]
    fn bom_crlf_optional_numbers_and_multiline_unicode() {
        let track = SubtitleTrack::from_srt(
            "\u{feff}12\r\n00:00:00,123 --> 00:00:01,234\r\n你好\r\n<i>Hello</i>\r\n \r\n\
             100:02:03.004 --> 100:02:04.000\n最後",
        );
        assert_eq!(track.cues().len(), 2);
        assert!(track.skipped().is_empty());
        assert_eq!(at(&track, 123), ["你好\n<i>Hello</i>"]);
        assert_eq!(at(&track, 360_123_004), ["最後"]);
    }

    #[test]
    fn boundaries_gaps_and_backwards_queries() {
        let track = SubtitleTrack::from_srt(
            "00:00:00,100 --> 00:00:00,200\none\n\n\
             00:00:00,200 --> 00:00:00,300\ntwo\n\n\
             00:00:00,400 --> 00:00:00,500\nthree",
        );
        for (time, expected) in [
            (99, None),
            (100, Some("one")),
            (200, Some("two")),
            (399, None),
            (500, None),
            (499, Some("three")),
            (199, Some("one")),
        ] {
            assert_eq!(at(&track, time), expected.into_iter().collect::<Vec<_>>());
        }
        let empty = SubtitleTrack::from_srt("\n \n");
        assert!(at(&empty, 0).is_empty() && empty.skipped().is_empty());
    }

    #[test]
    fn nested_and_unsorted_cues_keep_file_order_for_equal_starts() {
        let track = SubtitleTrack::from_srt(
            "00:00:02,000 --> 00:00:04,000\nB\n\n\
             00:00:01,000 --> 00:00:08,000\nA\n\n\
             00:00:02,000 --> 00:00:03,000\nC",
        );
        assert_eq!(at(&track, 2000), ["A", "B", "C"]);
        assert_eq!(at(&track, 3000), ["A", "B"]);
        assert_eq!(at(&track, 5000), ["A"]);
        assert!(at(&track, 8000).is_empty());
    }

    #[test]
    fn malformed_blocks_are_skipped_and_reported_at_the_timing_line() {
        for block in [
            "2",
            "bad timing\ntext",
            "00:00:00,000 --> 00:00:01,000\n",
            "00:00:02,000 --> 00:00:01,000\ntext",
            "00:00:01,000 --> 00:00:01,000\ntext",
            "00:60:00,000 --> 01:00:01,000\ntext",
            "00:00:00,000 --> 00:00:60,000\ntext",
            "00:00:00,000 --> 00:00:01,1234\ntext",
            "00:00:00,000 --> 18446744073709551615:00:00,000\ntext",
        ] {
            let input = format!("00:00:00,000 --> 00:00:01,000\nok\n\n{block}\n\n00:00:05,000 --> 00:00:06,000\nlater");
            let track = SubtitleTrack::from_srt(&input);
            assert_eq!(track.skipped().iter().map(|e| e.line).collect::<Vec<_>>(), [4], "{block}");
            // The cues around the broken one still play.
            assert_eq!(at(&track, 500), ["ok"], "{block}");
            assert_eq!(at(&track, 5500), ["later"], "{block}");
        }
    }

    #[test]
    fn files_in_any_encoding_read_the_same() {
        let srt = "1\r\n00:00:01,000 --> 00:00:02,000\r\nمرحبا بكم في الفيلم، هذه ترجمة عربية\r\n\r\n\
                   2\r\n00:00:03,000 --> 00:00:04,000\r\nكيف حالك اليوم؟ أنا بخير والحمد لله\r\n";
        let utf16 = |le: bool| -> Vec<u8> {
            srt.encode_utf16().flat_map(|u| if le { u.to_le_bytes() } else { u.to_be_bytes() }).collect()
        };
        let mut bom_le = vec![0xFF, 0xFE];
        bom_le.extend(utf16(true));
        let mut bom_be = vec![0xFE, 0xFF];
        bom_be.extend(utf16(false));
        let mut bom_utf8 = b"\xEF\xBB\xBF".to_vec();
        bom_utf8.extend(srt.as_bytes());
        let (windows_1256, _, lossy) = encoding_rs::WINDOWS_1256.encode(srt);
        assert!(!lossy);
        for (name, bytes) in [
            ("UTF-8", srt.as_bytes().to_vec()),
            ("UTF-8 with BOM", bom_utf8),
            ("UTF-16LE with BOM", bom_le),
            ("UTF-16BE with BOM", bom_be),
            ("UTF-16LE", utf16(true)),
            ("UTF-16BE", utf16(false)),
            ("Windows-1256", windows_1256.into_owned()),
        ] {
            let track = SubtitleTrack::from_srt_bytes(&bytes);
            assert!(track.skipped().is_empty(), "{name}");
            assert_eq!(at(&track, 1500), ["مرحبا بكم في الفيلم، هذه ترجمة عربية"], "{name}");
            assert_eq!(at(&track, 3500), ["كيف حالك اليوم؟ أنا بخير والحمد لله"], "{name}");
        }
    }

    #[test]
    fn short_legacy_files_are_guessed_too() {
        for (encoding, line) in [(encoding_rs::WINDOWS_1256, "مرحبا"), (encoding_rs::WINDOWS_1251, "Привет, мир")] {
            let srt = format!("1\n00:00:01,000 --> 00:00:02,000\n{line}\n");
            let track = SubtitleTrack::from_srt_bytes(&encoding.encode(&srt).0);
            assert_eq!(at(&track, 1500), [line], "{}", encoding.name());
        }
    }

    #[test]
    fn position_data_and_short_fields_are_accepted() {
        let track = SubtitleTrack::from_srt(
            "00:00:01,000 --> 00:00:02,000 X1:100 X2:600 Y1:50 Y2:80\npositioned\n\n\
             0:0:3,5 --> 0:0:4,25\nshort",
        );
        assert!(track.skipped().is_empty());
        assert_eq!(at(&track, 1500), ["positioned"]);
        assert_eq!(track.cues()[1].start, Duration::from_millis(3500));
        assert_eq!(track.cues()[1].end, Duration::from_millis(4250));
    }
}
