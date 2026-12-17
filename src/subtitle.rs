//! External text subtitles. Query the track at [`Player::position`](crate::Player::position)
//! whenever you draw, including after a seek or a playback speed change.
//!
//! ```
//! use alhazen_core::subtitle::SubtitleTrack;
//! use std::time::Duration;
//!
//! let track = SubtitleTrack::from_srt("1\n00:00:01,000 --> 00:00:03,000\nHello!\n");
//! let mut active = track.active_at(Duration::from_secs(2));
//! assert_eq!(active.next().unwrap().text, "Hello!");
//! assert!(track.skipped().is_empty());
//! ```

use std::time::Duration;

/// A subtitle displayed from `start` (inclusive) to `end` (exclusive).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubtitleCue {
    pub start: Duration,
    pub end: Duration,
    /// Line breaks are normalized to `\n`. Inline markup is preserved as untrusted text.
    pub text: String,
}

/// A malformed SubRip cue, left out of the track. Line numbers start at one.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid SRT at line {line}: {reason}")]
pub struct SrtError {
    pub line: usize,
    reason: &'static str,
}

/// An in-memory subtitle track, independent of the renderer and playback state.
#[derive(Debug)]
pub struct SubtitleTrack {
    cues: Vec<SubtitleCue>,
    // The latest end time up to and including each cue. End times themselves
    // need not be sorted: a short cue can sit inside a much longer one.
    latest_end: Vec<Duration>,
    skipped: Vec<SrtError>,
}

impl SubtitleTrack {
    /// Parse UTF-8 SubRip text, accepting an optional BOM and optional cue numbers.
    /// Blocks are separated by blank lines. An empty file yields an empty track.
    ///
    /// Real-world files often have a few broken cues, so a malformed block (bad timing, a
    /// nonpositive interval, no text) is left out and listed in [`Self::skipped`]; the rest of
    /// the file still plays. Timing lines may carry position data after the end time
    /// (`X1:100 X2:600 ...`), and timestamps may have one-digit fields (`0:0:1,5`).
    pub fn from_srt(input: &str) -> Self {
        let mut lines = input.strip_prefix('\u{feff}').unwrap_or(input).lines().enumerate();
        let mut cues = Vec::new();
        let mut skipped = Vec::new();
        while let Some((mut i, mut timing)) = lines.find(|(_, line)| !line.trim().is_empty()) {
            if timing.trim().bytes().all(|b| b.is_ascii_digit()) {
                match lines.next() {
                    Some((j, line)) if !line.trim().is_empty() => (i, timing) = (j, line),
                    _ => {
                        skipped.push(SrtError { line: i + 1, reason: "missing timing after cue number" });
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
                Err(reason) => skipped.push(SrtError { line: i + 1, reason }),
            }
        }

        cues.sort_by_key(|cue| cue.start);
        let mut latest = Duration::ZERO;
        let latest_end = cues
            .iter()
            .map(|cue| {
                latest = latest.max(cue.end);
                latest
            })
            .collect();
        Self { cues, latest_end, skipped }
    }

    /// All cues in start order, preserving file order for ties.
    pub fn cues(&self) -> &[SubtitleCue] {
        &self.cues
    }

    /// The malformed blocks left out of the track, in file order.
    pub fn skipped(&self) -> &[SrtError] {
        &self.skipped
    }

    /// All cues visible at this media position, in the same order as [`Self::cues`].
    /// Queries allocate nothing and can run in any order.
    pub fn active_at(&self, position: Duration) -> impl Iterator<Item = &SubtitleCue> {
        let past = self.latest_end.partition_point(|&end| end <= position);
        self.cues[past..].iter().take_while(move |cue| cue.start <= position).filter(move |cue| position < cue.end)
    }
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
    if !digits(hours, 20) || !digits(minutes, 2) || !digits(seconds, 2) || !digits(fraction, 3) {
        return None;
    }
    let minutes: u64 = minutes.parse().ok()?;
    let seconds: u64 = seconds.parse().ok()?;
    if minutes >= 60 || seconds >= 60 {
        return None;
    }
    let whole = hours.parse::<u64>().ok()?.checked_mul(3600)?.checked_add(minutes * 60 + seconds)?;
    // ",5" is half a second: the fraction's digits are its leading digits.
    let millis = fraction.parse::<u32>().ok()? * 10u32.pow(3 - fraction.len() as u32);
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
