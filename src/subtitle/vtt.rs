//! WebVTT (`.vtt`, W3C WebVTT) parser and RFC 8216 §3.5 HLS segment alignment.

use std::collections::HashMap;
use std::time::Duration;

use super::{
    SubtitleCue, SubtitleError, SubtitleFormat, SubtitleTrack, normalize_line_endings,
    parse_fraction_millis,
};

/// HLS WebVTT timestamp mapping (`X-TIMESTAMP-MAP`, RFC 8216 §3.5), linking a WebVTT local
/// cue time to a 90 kHz MPEG-TS presentation clock value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VttTimestampMap {
    /// Cue time in the WebVTT segment (`LOCAL:...`).
    pub local: Duration,
    /// Corresponding MPEG-TS 90 kHz clock value (`MPEGTS:...`).
    pub mpegts: u64,
}

impl VttTimestampMap {
    /// Converts `mpegts` from 90 kHz ticks to a `Duration` without floating-point loss.
    pub fn mpegts_duration(&self) -> Duration {
        let nanos = (self.mpegts as u128 * 1_000_000_000) / 90_000;
        Duration::from_nanos(nanos.min(u64::MAX as u128) as u64)
    }

    fn mpegts_nanos(&self) -> i128 {
        ((self.mpegts as u128 * 1_000_000_000) / 90_000) as i128
    }
}

/// One parsed WebVTT file or HLS WebVTT segment, including any `X-TIMESTAMP-MAP` header.
#[derive(Clone, Debug)]
pub struct VttSegment {
    pub timestamp_map: Option<VttTimestampMap>,
    pub cues: Vec<SubtitleCue>,
    pub skipped: Vec<SubtitleError>,
}

/// Assembles multiple HLS WebVTT segments into one synchronized [`SubtitleTrack`], aligning
/// `X-TIMESTAMP-MAP` clocks across discontinuities and deduplicating cues repeated across
/// segment boundaries (RFC 8216 §3.5).
#[derive(Debug)]
pub struct HlsVttAssembler {
    track: SubtitleTrack,
    mpegts_offsets: HashMap<u64, i128>,
}

impl HlsVttAssembler {
    /// Creates an empty assembler that anchors each discontinuity sequence to its first segment's
    /// playlist start time.
    pub fn new() -> Self {
        Self {
            track: SubtitleTrack::empty(Some(SubtitleFormat::WebVtt)),
            mpegts_offsets: HashMap::new(),
        }
    }

    /// Creates an assembler anchored to an external MPEG-TS timeline offset (in nanoseconds,
    /// `timeline_ns = mpegts_ns + offset_ns`) for discontinuity sequence 0.
    pub fn with_mpegts_offset(offset_nanos: i128) -> Self {
        let mut assembler = Self::new();
        assembler.set_mpegts_offset(0, offset_nanos);
        assembler
    }

    /// Set the main rendition's timeline offset before adding any cues for this sequence.
    pub fn set_mpegts_offset(&mut self, discontinuity_seq: u64, offset_nanos: i128) {
        self.mpegts_offsets.insert(discontinuity_seq, offset_nanos);
    }

    #[cfg(feature = "hls")]
    pub(crate) fn mpegts_offset(&self, discontinuity_seq: u64) -> Option<i128> {
        self.mpegts_offsets.get(&discontinuity_seq).copied()
    }

    /// Merges one WebVTT segment at `segment_start` in `discontinuity_seq`.
    pub fn push_segment(&mut self, discontinuity_seq: u64, segment_start: Duration, segment: VttSegment) {
        // RFC 8216 §3.5: a missing map means LOCAL zero corresponds to MPEGTS zero.
        let start_ns = segment_start.as_nanos() as i128;
        let mut shift_ns = if let Some(map) = segment.timestamp_map {
            let local_to_ts = map.mpegts_nanos() - map.local.as_nanos() as i128;
            let offset = self.mpegts_offsets.entry(discontinuity_seq).or_insert(start_ns - local_to_ts);
            local_to_ts.saturating_add(*offset)
        } else {
            self.mpegts_offsets.get(&discontinuity_seq).copied().unwrap_or(0)
        };

        // Pick the 33-bit PES epoch nearest this segment. Use an actual cue as the
        // reference: LOCAL can be outside the segment, even in a different epoch.
        const WRAP_NS: i128 = (1i128 << 33) * 1_000_000_000 / 90_000;
        if let Some(first) = segment.cues.first() {
            let expected = start_ns - first.start.as_nanos() as i128;
            let delta = shift_ns.rem_euclid(WRAP_NS) - expected.rem_euclid(WRAP_NS);
            shift_ns = expected + (delta + WRAP_NS / 2).rem_euclid(WRAP_NS) - WRAP_NS / 2;
        }

        for mut cue in segment.cues {
            if shift_ns != 0 {
                let start = (cue.start.as_nanos() as i128 + shift_ns).clamp(0, u64::MAX as i128) as u64;
                let end = (cue.end.as_nanos() as i128 + shift_ns).clamp(0, u64::MAX as i128) as u64;
                cue.start = Duration::from_nanos(start);
                cue.end = Duration::from_nanos(end);
            }
            self.track.push_cue_dedup(cue);
        }
        self.track.skipped.extend(segment.skipped);
    }

    /// Current assembled track view.
    pub fn track(&self) -> &SubtitleTrack {
        &self.track
    }

    /// Consumes the assembler and returns the assembled [`SubtitleTrack`].
    pub fn finish(self) -> SubtitleTrack {
        self.track
    }
}

impl Default for HlsVttAssembler {
    fn default() -> Self {
        Self::new()
    }
}

/// Returns true if `line` (without BOM or trailing `\r`/`\n`) is a valid W3C WebVTT signature:
/// `"WEBVTT"` followed by EOF, ASCII space, or ASCII tab.
pub(super) fn has_signature(line: &str) -> bool {
    line == "WEBVTT" || line.starts_with("WEBVTT ") || line.starts_with("WEBVTT\t")
}

pub(super) fn parse(input: &str) -> SubtitleTrack {
    let seg = parse_segment(input);
    SubtitleTrack::from_parts(Some(SubtitleFormat::WebVtt), seg.cues, seg.skipped)
}

pub(super) fn parse_segment(input: &str) -> VttSegment {
    let normalized = normalize_line_endings(input.strip_prefix('\u{feff}').unwrap_or(input));
    let mut lines = normalized.lines().enumerate().peekable();

    match lines.next() {
        Some((_, first)) if has_signature(first) => {}
        _ => {
            return VttSegment {
                timestamp_map: None,
                cues: Vec::new(),
                skipped: vec![SubtitleError::new(
                    Some(SubtitleFormat::WebVtt),
                    1,
                    "missing WEBVTT header",
                )],
            };
        }
    }

    // Header block: optional metadata lines (e.g. `Kind:`, `Language:`, `X-TIMESTAMP-MAP=...`)
    // up to the first blank line. Per W3C WebVTT §6.1, a line containing `-->` ends the header
    // early and is parsed as a cue timing line.
    let mut timestamp_map = None;
    while let Some(&(_, line)) = lines.peek() {
        if line.trim().is_empty() {
            lines.next();
            break;
        }
        if line.contains("-->") {
            break;
        }
        if let Some(map) = parse_timestamp_map(line) {
            timestamp_map = Some(map);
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

    VttSegment { timestamp_map, cues, skipped }
}

/// Parses an RFC 8216 §3.5 `X-TIMESTAMP-MAP` header line, e.g.
/// `X-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000` (in either order).
fn parse_timestamp_map(line: &str) -> Option<VttTimestampMap> {
    let rest = line.trim().strip_prefix("X-TIMESTAMP-MAP=")?;
    let mut local = None;
    let mut mpegts = None;
    for part in rest.split(',') {
        let part = part.trim();
        if let Some(v) = part.strip_prefix("LOCAL:") {
            local = parse_timestamp(v.trim());
        } else if let Some(v) = part.strip_prefix("MPEGTS:") {
            mpegts = v.trim().parse::<u64>().ok();
        }
    }
    Some(VttTimestampMap { local: local?, mpegts: mpegts? })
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

    #[test]
    fn parses_x_timestamp_map_in_either_attribute_order() {
        let a = parse_segment("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000\n\n00:01.000 --> 00:02.000\nhi\n");
        assert_eq!(a.timestamp_map, Some(VttTimestampMap { local: Duration::ZERO, mpegts: 900_000 }));
        assert_eq!(a.timestamp_map.unwrap().mpegts_duration(), Duration::from_secs(10));

        let b = parse_segment("WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:05.500, MPEGTS:1350000\n\n00:06.000 --> 00:07.000\nhi\n");
        assert_eq!(
            b.timestamp_map,
            Some(VttTimestampMap { local: Duration::from_millis(5500), mpegts: 1_350_000 })
        );
        assert_eq!(b.timestamp_map.unwrap().mpegts_duration(), Duration::from_secs(15));
    }

    #[test]
    fn hls_assembler_aligns_continuous_relative_discontinuity_and_dedups() {
        // Segment 0 [0..6s): MPEGTS 900_000 (10s) == LOCAL 0s; cue spanning boundary [5..8s).
        let s0 = parse_segment(
            "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000\n\n\
             00:01.000 --> 00:03.000\nFirst\n\n\
             00:05.000 --> 00:08.000\nSpanning\n",
        );
        // Segment 1 [6..12s): continuous local timestamps, repeats the spanning cue.
        let s1 = parse_segment(
            "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000\n\n\
             00:05.000 --> 00:08.000\nSpanning\n\n\
             00:09.000 --> 00:11.000\nSecond\n",
        );
        // Segment 2 [12..18s): segment-relative local timestamps (MPEGTS = 22s = 1_980_000).
        let s2 = parse_segment(
            "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:1980000,LOCAL:00:00:00.000\n\n\
             00:01.000 --> 00:03.000\nRelative\n",
        );
        // Segment 3 [18..24s) after EXT-X-DISCONTINUITY (disc=1): MPEGTS resets to 0.
        let s3 = parse_segment(
            "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:0,LOCAL:00:00:00.000\n\n\
             00:01.000 --> 00:02.500\nAfter disc\n",
        );

        let mut asm = HlsVttAssembler::new();
        asm.push_segment(0, Duration::from_secs(0), s0);
        asm.push_segment(0, Duration::from_secs(6), s1);
        asm.push_segment(0, Duration::from_secs(12), s2);
        asm.push_segment(1, Duration::from_secs(18), s3);

        let track = asm.finish();
        assert!(track.skipped().is_empty());
        assert_eq!(track.cues().len(), 5, "spanning cue is deduplicated");
        assert_eq!(at(&track, 2000), ["First"]);
        assert_eq!(at(&track, 6500), ["Spanning"]);
        assert_eq!(at(&track, 10_000), ["Second"]);
        assert_eq!(at(&track, 14_000), ["Relative"]);
        assert_eq!(at(&track, 19_500), ["After disc"]);
        assert_eq!(track.cues()[4].start, Duration::from_secs(19));
        assert_eq!(track.cues()[4].end, Duration::from_millis(20_500));
    }

    #[test]
    fn hls_unwraps_segment_relative_maps_and_resets_at_discontinuity() {
        let mut asm = HlsVttAssembler::new();
        for (disc, start, ticks) in [(0, 0, (1u64 << 33) - 540_000), (0, 6, 0), (1, 12, 0)] {
            let text = format!("WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00.000,MPEGTS:{ticks}\n\n00:01.000 --> 00:02.000\nHi\n");
            asm.push_segment(disc, Duration::from_secs(start), parse_segment(&text));
        }
        let starts: Vec<_> = asm.track().cues().iter().map(|c| c.start).collect();
        assert_eq!(starts, [1, 7, 13].map(Duration::from_secs));
    }

    #[test]
    fn hls_missing_map_uses_zero_to_zero_with_external_clock() {
        let mut asm = HlsVttAssembler::with_mpegts_offset(-10_000_000_000);
        asm.push_segment(0, Duration::ZERO, parse_segment("WEBVTT\n\n00:11.000 --> 00:12.000\nHi\n"));
        assert_eq!(at(asm.track(), 1500), ["Hi"]);
    }

    #[test]
    fn hls_assembler_honors_external_mpegts_offset_and_cmaf_no_map() {
        // Video timeline started at MPEGTS 900_000 (10s) => offset = -10s.
        let s0 = parse_segment(
            "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:1080000,LOCAL:00:00:00.000\n\n\
             00:01.000 --> 00:02.000\nShifted\n",
        );
        let mut asm = HlsVttAssembler::with_mpegts_offset(-10_000_000_000);
        asm.push_segment(0, Duration::ZERO, s0);
        let track = asm.finish();
        // MPEGTS 12s + local 1s - 10s = 3s..4s.
        assert_eq!(track.cues()[0].start, Duration::from_secs(3));
        assert_eq!(track.cues()[0].end, Duration::from_secs(4));

        // Segments without X-TIMESTAMP-MAP keep presentation timeline directly.
        let cmaf = parse_segment("WEBVTT\n\n00:10.000 --> 00:12.000\nCMAF\n");
        let mut asm2 = HlsVttAssembler::new();
        asm2.push_segment(0, Duration::from_secs(10), cmaf);
        let track2 = asm2.finish();
        assert_eq!(at(&track2, 11_000), ["CMAF"]);
    }
}
