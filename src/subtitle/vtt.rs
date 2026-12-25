//! WebVTT (`.vtt`, W3C WebVTT) parser.

use std::time::Duration;

use super::{
    SubtitleCue, SubtitleError, SubtitleFormat, SubtitleTrack, normalize_line_endings,
    parse_fraction_millis,
};

/// Returns true if `line` (without BOM or trailing `\r`/`\n`) is a valid W3C WebVTT signature:
/// `"WEBVTT"` followed by EOF, ASCII space, or ASCII tab.
pub(super) fn has_signature(line: &str) -> bool {
    line == "WEBVTT" || line.starts_with("WEBVTT ") || line.starts_with("WEBVTT\t")
}

pub(super) fn parse(input: &str) -> SubtitleTrack {
    let normalized = normalize_line_endings(input.strip_prefix('\u{feff}').unwrap_or(input));
    let mut lines = normalized.lines().enumerate().peekable();

    match lines.next() {
        Some((_, first)) if has_signature(first) => {}
        _ => {
            return SubtitleTrack::from_parts(
                Some(SubtitleFormat::WebVtt),
                Vec::new(),
                vec![SubtitleError::new(Some(SubtitleFormat::WebVtt), 1, "missing WEBVTT header")],
            );
        }
    }

    // Header block: optional metadata lines (e.g. `Kind:`, `Language:`, `X-TIMESTAMP-MAP=...`)
    // up to the first blank line. Per W3C WebVTT §6.1, a line containing `-->` ends the header
    // early and is parsed as a cue timing line.
    while let Some(&(_, line)) = lines.peek() {
        if line.trim().is_empty() {
            lines.next();
            break;
        }
        if line.contains("-->") {
            break;
        }
        lines.next();
    }

    let mut cues = Vec::new();
    let mut skipped = Vec::new();

    while let Some((first_idx, first_line)) = lines.find(|(_, l)| !l.trim().is_empty()) {
        if is_ignored_block(first_line) {
            skip_until_blank(&mut lines);
            continue;
        }

        // Either the first line is the timing line, or it is an optional cue identifier followed
        // by a timing line on the next non-blank line.
        let (timing_idx, timing_line) = if first_line.contains("-->") {
            (first_idx, first_line)
        } else {
            match lines.peek().copied() {
                Some((next_idx, next_line)) if !next_line.trim().is_empty() => {
                    lines.next();
                    (next_idx, next_line)
                }
                _ => {
                    skipped.push(SubtitleError::new(
                        Some(SubtitleFormat::WebVtt),
                        first_idx + 1,
                        "missing timing after cue identifier",
                    ));
                    continue;
                }
            }
        };

        // Collect payload lines until the next blank line, or until a line that starts another
        // cue (handles missing blank lines between cues per W3C WebVTT §6.1).
        let mut text = String::new();
        while let Some(&(_, line)) = lines.peek() {
            if line.trim().is_empty() {
                lines.next();
                break;
            }
            if parse_timing(line).is_ok() {
                break;
            }
            lines.next();
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(line);
        }

        match build_cue(timing_line, text) {
            Ok(cue) => cues.push(cue),
            Err(reason) => {
                skipped.push(SubtitleError::new(Some(SubtitleFormat::WebVtt), timing_idx + 1, reason));
            }
        }
    }

    SubtitleTrack::from_parts(Some(SubtitleFormat::WebVtt), cues, skipped)
}

fn is_ignored_block(line: &str) -> bool {
    let trimmed = line.trim_end_matches([' ', '\t']);
    trimmed == "STYLE"
        || trimmed == "REGION"
        || line == "NOTE"
        || line.starts_with("NOTE ")
        || line.starts_with("NOTE\t")
}

fn skip_until_blank<'a>(lines: &mut std::iter::Peekable<impl Iterator<Item = (usize, &'a str)>>) {
    while let Some(&(_, line)) = lines.peek() {
        lines.next();
        if line.trim().is_empty() {
            break;
        }
    }
}

fn build_cue(timing: &str, text: String) -> Result<SubtitleCue, &'static str> {
    let (start, end) = parse_timing(timing)?;
    if end <= start {
        return Err("end must be after start");
    }
    if text.is_empty() {
        return Err("missing subtitle text");
    }
    Ok(SubtitleCue { start, end, text })
}

fn parse_timing(timing: &str) -> Result<(Duration, Duration), &'static str> {
    let (start, rest) = timing.split_once("-->").ok_or("expected a timing line")?;
    // Per W3C WebVTT §6.1, cue settings after the end timestamp must not contain `-->`.
    if rest.contains("-->") {
        return Err("invalid timing line");
    }
    let start = parse_timestamp(start.trim()).ok_or("invalid start time")?;
    // Cue settings (align, position, line, size, vertical, region) follow the end timestamp.
    let end_token = rest.split_whitespace().next().unwrap_or("");
    let end = parse_timestamp(end_token).ok_or("invalid end time")?;
    Ok((start, end))
}

/// Parses a WebVTT timestamp: `MM:SS.mmm` or `HH:MM:SS.mmm` (`.` separator, 1..=3 fractional
/// digits, hours 1..=20 digits, minutes/seconds `< 60`).
pub(super) fn parse_timestamp(s: &str) -> Option<Duration> {
    let (first, rest) = s.split_once(':')?;
    let digits = |part: &str, min: usize, max: usize| {
        (min..=max).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit())
    };

    let (hours, minutes, seconds, fraction) = match rest.split_once(':') {
        Some((minutes, sec_frac)) => {
            let (seconds, fraction) = sec_frac.split_once('.')?;
            if !digits(first, 1, 20) || !digits(minutes, 2, 2) || !digits(seconds, 2, 2) {
                return None;
            }
            (first.parse::<u64>().ok()?, minutes.parse::<u64>().ok()?, seconds.parse::<u64>().ok()?, fraction)
        }
        None => {
            let (seconds, fraction) = rest.split_once('.')?;
            if !digits(first, 2, 2) || !digits(seconds, 2, 2) {
                return None;
            }
            (0, first.parse::<u64>().ok()?, seconds.parse::<u64>().ok()?, fraction)
        }
    };

    if minutes >= 60 || seconds >= 60 {
        return None;
    }
    let whole = hours.checked_mul(3600)?.checked_add(minutes * 60 + seconds)?;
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
    fn basic_vtt_short_and_long_timestamps_identifiers_and_settings() {
        let track = SubtitleTrack::from_vtt(
            "\u{feff}WEBVTT - Sample File\r\n\
             Kind: captions\r\n\
             Language: en\r\n\
             X-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000\r\n\r\n\
             intro-1\r\n\
             00:01.500 --> 00:03.250 align:start position:10% line:0\r\n\
             First line\r\n\
             Second line\r\n\r\n\
             01:02:03.456 --> 100:00:00.5\r\n\
             <v Alice>Long hour cue &amp; more</v>\r\n",
        );
        assert_eq!(track.format(), Some(SubtitleFormat::WebVtt));
        assert!(track.skipped().is_empty());
        assert_eq!(track.cues().len(), 2);
        assert_eq!(at(&track, 1500), ["First line\nSecond line"]);
        assert_eq!(track.cues()[0].end, Duration::from_millis(3250));
        assert_eq!(at(&track, 3_723_456), ["<v Alice>Long hour cue &amp; more</v>"]);
        assert_eq!(track.cues()[1].plain_text(), "Long hour cue & more");
        assert_eq!(track.cues()[1].end, Duration::new(360_000, 500_000_000));
    }

    #[test]
    fn note_style_and_region_blocks_are_ignored_without_errors() {
        let track = SubtitleTrack::from_vtt(
            "WEBVTT\n\n\
             NOTE single line comment\n\n\
             NOTE\n\
             multi-line comment\n\
             even with 00:01.000 --> 00:02.000 inside\n\n\
             STYLE  \n\
             ::cue {\n\
               color: yellow;\n\
             }\n\n\
             REGION\t\n\
             id:top\n\
             width:40%\n\n\
             NOTE-1\n\
             00:01.000 --> 00:02.000\n\
             Cue whose id starts with NOTE\n",
        );
        assert!(track.skipped().is_empty());
        assert_eq!(track.cues().len(), 1);
        assert_eq!(at(&track, 1500), ["Cue whose id starts with NOTE"]);
    }

    #[test]
    fn empty_vtt_bare_cr_nul_and_missing_blank_lines() {
        let empty = SubtitleTrack::from_vtt("WEBVTT");
        assert!(empty.cues().is_empty() && empty.skipped().is_empty());

        // Bare CR line endings and NUL replacement per W3C WebVTT §6.1.
        let bare_cr = SubtitleTrack::from_vtt("WEBVTT\r\r00:01.000 --> 00:02.000\rHello\0World");
        assert!(bare_cr.skipped().is_empty());
        assert_eq!(at(&bare_cr, 1500), ["Hello\u{fffd}World"]);

        // Missing blank line right after WEBVTT and between cues.
        let compact = SubtitleTrack::from_vtt(
            "WEBVTT\n\
             00:01.000 --> 00:02.000\n\
             One\n\
             00:02.000 --> 00:03.000\n\
             Two\n",
        );
        assert!(compact.skipped().is_empty());
        assert_eq!(at(&compact, 1500), ["One"]);
        assert_eq!(at(&compact, 2500), ["Two"]);
    }

    #[test]
    fn invalid_header_is_reported_at_line_one() {
        for bad in ["", "not webvtt", "WEBVTTX\n\n00:01.000 --> 00:02.000\nhi", "webvtt\n"] {
            let track = SubtitleTrack::from_vtt(bad);
            assert!(track.cues().is_empty(), "{bad:?}");
            assert_eq!(track.skipped().len(), 1, "{bad:?}");
            assert_eq!(track.skipped()[0].line, 1, "{bad:?}");
            assert_eq!(track.skipped()[0].format(), Some(SubtitleFormat::WebVtt));
            assert_eq!(track.skipped()[0].to_string(), "invalid WebVTT at line 1: missing WEBVTT header");
        }
    }

    #[test]
    fn malformed_vtt_blocks_are_skipped_while_valid_cues_play() {
        for (block, expected_line) in [
            ("orphan-id", 6),
            ("cue-id\nnot a timing\ntext", 7),
            ("00:01.000 --> 00:02.000\n", 6),
            ("00:02.000 --> 00:01.000\nreversed", 6),
            ("00:01.000 --> 00:01.000\nzero length", 6),
            ("60:00.000 --> 60:01.000\nminutes out of range", 6),
            ("00:60.000 --> 01:00.000\nseconds out of range", 6),
            ("00:00:01,000 --> 00:00:02,000\ncomma not allowed in vtt", 6),
            ("00:01.000 --> 00:02.1234\nfour fraction digits", 6),
            ("00:01.000 --> 00:02.000 --> 00:03.000\nextra arrow", 6),
            ("00:00:00.000 --> 18446744073709551615:00:00.000\noverflow", 6),
        ] {
            let input = format!(
                "WEBVTT\n\n\
                 00:00.000 --> 00:00.500\n\
                 ok\n\n\
                 {block}\n\n\
                 00:05.000 --> 00:06.000\n\
                 later\n"
            );
            let track = SubtitleTrack::from_vtt(&input);
            assert_eq!(
                track.skipped().iter().map(|e| e.line).collect::<Vec<_>>(),
                [expected_line],
                "{block}"
            );
            assert_eq!(at(&track, 200), ["ok"], "{block}");
            assert_eq!(at(&track, 5500), ["later"], "{block}");
        }
    }

    #[test]
    fn nested_unsorted_and_overlapping_vtt_cues() {
        let track = SubtitleTrack::from_vtt(
            "WEBVTT\n\n\
             00:02.000 --> 00:04.000\nB\n\n\
             00:01.000 --> 00:08.000\nA\n\n\
             00:02.000 --> 00:03.000\nC\n",
        );
        assert!(track.skipped().is_empty());
        assert_eq!(at(&track, 2000), ["A", "B", "C"]);
        assert_eq!(at(&track, 3000), ["A", "B"]);
        assert_eq!(at(&track, 5000), ["A"]);
        assert!(at(&track, 8000).is_empty());
    }
}
