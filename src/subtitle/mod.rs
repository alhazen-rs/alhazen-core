//! External text subtitles (SRT, WebVTT, and ASS/SSA). Query the track at
//! [`Player::position`](crate::Player::position) whenever you draw, including after a seek or a
//! playback speed change.
//!
//! ```
//! use alhazen_core::subtitle::SubtitleTrack;
//! use std::time::Duration;
//!
//! let track = SubtitleTrack::parse("WEBVTT\n\n00:01.000 --> 00:03.000\nHello!\n");
//! let mut active = track.active_at(Duration::from_secs(2));
//! assert_eq!(active.next().unwrap().text, "Hello!");
//! assert!(track.skipped().is_empty());
//! ```

mod ass;
mod packet;
mod srt;
mod vtt;

pub use packet::{EmbeddedSubtitleTrack, SubtitleTrackInfo, decode_packet, extract_track, extract_tracks};
pub use vtt::{HlsVttAssembler, VttSegment, VttTimestampMap};

/// Parses one WebVTT file or HLS WebVTT segment, returning its `X-TIMESTAMP-MAP` header (if
/// present), cues, and skipped diagnostics.
pub fn parse_vtt_segment(input: &str) -> VttSegment {
    vtt::parse_segment(input)
}

/// [`parse_vtt_segment`] on a segment's raw bytes in whatever encoding it was saved in.
pub fn parse_vtt_segment_bytes(bytes: &[u8]) -> VttSegment {
    vtt::parse_segment(&decode_text(bytes))
}

use std::borrow::Cow;
use std::fmt;
use std::time::Duration;

/// Text subtitle container format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SubtitleFormat {
    /// SubRip (`.srt`).
    Srt,
    /// Web Video Text Tracks (`.vtt`, W3C WebVTT).
    WebVtt,
    /// Advanced SubStation Alpha / SubStation Alpha (`.ass`, `.ssa`).
    Ass,
}

impl fmt::Display for SubtitleFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SubtitleFormat::Srt => f.write_str("SRT"),
            SubtitleFormat::WebVtt => f.write_str("WebVTT"),
            SubtitleFormat::Ass => f.write_str("ASS"),
        }
    }
}

impl SubtitleFormat {
    /// Detects the subtitle format from its UTF-8 content (never the file name).
    pub fn detect(input: &str) -> Option<Self> {
        let input = input.strip_prefix('\u{feff}').unwrap_or(input);
        let first_line = input.split(['\n', '\r']).next().unwrap_or("");
        if vtt::has_signature(first_line) {
            return Some(SubtitleFormat::WebVtt);
        }
        if ass::has_signature(input) {
            return Some(SubtitleFormat::Ass);
        }
        if input.split(['\n', '\r']).any(srt::looks_like_timing) {
            return Some(SubtitleFormat::Srt);
        }
        None
    }
}

/// A subtitle displayed from `start` (inclusive) to `end` (exclusive).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubtitleCue {
    pub start: Duration,
    pub end: Duration,
    /// Line breaks are normalized to `\n`. Inline markup is preserved as untrusted text.
    pub text: String,
}

impl SubtitleCue {
    /// Cue text with inline WebVTT/SRT markup tags (`<i>`, `<v>`, `<c>`, timestamps, `<font>`),
    /// ASS override blocks (`{\an8}`, `{\i1}`, `{\p1}...{\p0}` vector drawings), and HTML
    /// character references (`&amp;`, `&lt;`, `&gt;`, `&nbsp;`, `&lrm;`, `&rlm;`, numeric
    /// entities) stripped or decoded.
    ///
    /// Borrows `self.text` without allocating when no tags, override blocks, or entities are
    /// present.
    pub fn plain_text(&self) -> Cow<'_, str> {
        strip_markup_and_decode_entities(&self.text)
    }
}

/// A malformed subtitle cue or header, left out of the track. Line numbers start at one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubtitleError {
    pub line: usize,
    format: Option<SubtitleFormat>,
    reason: &'static str,
}

/// Backwards-compatible alias for [`SubtitleError`].
pub type SrtError = SubtitleError;

impl SubtitleError {
    pub(crate) fn new(format: Option<SubtitleFormat>, line: usize, reason: &'static str) -> Self {
        Self { line, format, reason }
    }

    /// The format being parsed when this block was skipped, if known.
    pub fn format(&self) -> Option<SubtitleFormat> {
        self.format
    }

    /// Short description of why the block was skipped.
    pub fn reason(&self) -> &'static str {
        self.reason
    }
}

impl fmt::Display for SubtitleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.format {
            Some(format) => write!(f, "invalid {format} at line {}: {}", self.line, self.reason),
            None => write!(f, "invalid subtitle at line {}: {}", self.line, self.reason),
        }
    }
}

impl std::error::Error for SubtitleError {}

/// An in-memory subtitle track, independent of the renderer and playback state.
#[derive(Debug)]
pub struct SubtitleTrack {
    format: Option<SubtitleFormat>,
    cues: Vec<SubtitleCue>,
    // The latest end time up to and including each cue. End times themselves
    // need not be sorted: a short cue can sit inside a much longer one.
    latest_end: Vec<Duration>,
    skipped: Vec<SubtitleError>,
}

impl SubtitleTrack {
    /// Detects the subtitle format from UTF-8 text and parses it.
    ///
    /// An empty or whitespace-only input yields an empty track with no skipped errors.
    /// Unrecognized non-empty text yields an empty track with a single skipped error at line 1.
    pub fn parse(input: &str) -> Self {
        match SubtitleFormat::detect(input) {
            Some(SubtitleFormat::WebVtt) => vtt::parse(input),
            Some(SubtitleFormat::Ass) => ass::parse(input),
            Some(SubtitleFormat::Srt) => srt::parse(input),
            None => {
                let stripped = input.strip_prefix('\u{feff}').unwrap_or(input);
                if stripped.trim().is_empty() {
                    Self::from_parts(None, Vec::new(), Vec::new())
                } else {
                    Self::from_parts(
                        None,
                        Vec::new(),
                        vec![SubtitleError::new(None, 1, "unrecognized subtitle format")],
                    )
                }
            }
        }
    }

    /// [`Self::parse`] on a file's bytes in whatever encoding it was saved in: UTF-8 or UTF-16
    /// (with or without a byte order mark), or a legacy encoding such as Windows-1256 (Arabic),
    /// Windows-1251 (Cyrillic) or GBK, guessed the way Firefox guesses unlabeled pages.
    pub fn parse_bytes(bytes: &[u8]) -> Self {
        Self::parse(&decode_text(bytes))
    }

    /// Parse UTF-8 SubRip text, accepting an optional BOM and optional cue numbers.
    /// Blocks are separated by blank lines. An empty file yields an empty track.
    ///
    /// Real-world files often have a few broken cues, so a malformed block (bad timing, a
    /// nonpositive interval, no text) is left out and listed in [`Self::skipped`]; the rest of
    /// the file still plays. Timing lines may carry position data after the end time
    /// (`X1:100 X2:600 ...`), and timestamps may have one-digit fields (`0:0:1,5`).
    pub fn from_srt(input: &str) -> Self {
        srt::parse(input)
    }

    /// [`Self::from_srt`] on a file's bytes in whatever encoding it was saved in.
    pub fn from_srt_bytes(bytes: &[u8]) -> Self {
        Self::from_srt(&decode_text(bytes))
    }

    /// Parse UTF-8 WebVTT text (W3C WebVTT), accepting an optional BOM, header metadata lines
    /// (such as `X-TIMESTAMP-MAP`), optional cue identifiers, `MM:SS.mmm` and `HH:MM:SS.mmm`
    /// timestamps, and cue settings after the end timestamp.
    ///
    /// `NOTE`, `STYLE`, and `REGION` blocks are ignored. Malformed blocks are left out and listed
    /// in [`Self::skipped`]; the rest of the file still plays.
    pub fn from_vtt(input: &str) -> Self {
        vtt::parse(input)
    }

    /// [`Self::from_vtt`] on a file's bytes in whatever encoding it was saved in.
    pub fn from_vtt_bytes(bytes: &[u8]) -> Self {
        Self::from_vtt(&decode_text(bytes))
    }

    /// Parse UTF-8 ASS / SSA text (`[Script Info]` / `[Events]`), supporting dynamic `Format:`
    /// column order, `Comment:` lines, `\N`/`\n`/`\h` escapes, and ignoring vector-drawing-only
    /// (`{\p1}...`) lines. Malformed lines are left out and listed in [`Self::skipped`].
    pub fn from_ass(input: &str) -> Self {
        ass::parse(input)
    }

    /// [`Self::from_ass`] on a file's bytes in whatever encoding it was saved in.
    pub fn from_ass_bytes(bytes: &[u8]) -> Self {
        Self::from_ass(&decode_text(bytes))
    }

    /// An empty subtitle track ready for incremental [`Self::push_cue`] updates (used for
    /// container-embedded tracks and streaming subtitles).
    pub fn empty(format: Option<SubtitleFormat>) -> Self {
        Self { format, cues: Vec::new(), latest_end: Vec::new(), skipped: Vec::new() }
    }

    /// Appends or inserts a cue while keeping the timeline index sorted for [`Self::active_at`].
    /// Nonpositive intervals (`cue.end <= cue.start`) are ignored.
    pub fn push_cue(&mut self, cue: SubtitleCue) {
        if cue.end <= cue.start {
            return;
        }
        if self.cues.last().is_none_or(|last| last.start <= cue.start) {
            let latest = self.latest_end.last().copied().unwrap_or(Duration::ZERO).max(cue.end);
            self.cues.push(cue);
            self.latest_end.push(latest);
            return;
        }
        let pos = self.cues.partition_point(|existing| existing.start <= cue.start);
        self.cues.insert(pos, cue);
        let mut latest = pos.checked_sub(1).map_or(Duration::ZERO, |i| self.latest_end[i]);
        self.latest_end.insert(pos, Duration::ZERO);
        for i in pos..self.cues.len() {
            latest = latest.max(self.cues[i].end);
            self.latest_end[i] = latest;
        }
    }

    /// Like [`Self::push_cue`], but ignores an exact `(start, end, text)` duplicate already in
    /// the track (used when merging overlapping HLS WebVTT segments).
    pub fn push_cue_dedup(&mut self, cue: SubtitleCue) {
        if cue.end <= cue.start {
            return;
        }
        let lo = self.cues.partition_point(|c| c.start < cue.start);
        for existing in &self.cues[lo..] {
            if existing.start != cue.start {
                break;
            }
            if existing.end == cue.end && existing.text == cue.text {
                return;
            }
        }
        self.push_cue(cue);
    }

    /// Removes all cues and skipped diagnostics from the track.
    pub fn clear(&mut self) {
        self.cues.clear();
        self.latest_end.clear();
        self.skipped.clear();
    }

    pub(crate) fn from_parts(
        format: Option<SubtitleFormat>,
        mut cues: Vec<SubtitleCue>,
        skipped: Vec<SubtitleError>,
    ) -> Self {
        cues.sort_by_key(|cue| cue.start);
        let mut latest = Duration::ZERO;
        let latest_end = cues
            .iter()
            .map(|cue| {
                latest = latest.max(cue.end);
                latest
            })
            .collect();
        Self { format, cues, latest_end, skipped }
    }

    /// The detected or explicitly requested format, or `None` for empty/unrecognized input passed
    /// to [`Self::parse`].
    pub fn format(&self) -> Option<SubtitleFormat> {
        self.format
    }

    /// All cues in start order, preserving file order for ties.
    pub fn cues(&self) -> &[SubtitleCue] {
        &self.cues
    }

    /// The malformed blocks left out of the track, in file order.
    pub fn skipped(&self) -> &[SubtitleError] {
        &self.skipped
    }

    /// All cues visible at this media position, in the same order as [`Self::cues`].
    /// Queries allocate nothing and can run in any order.
    pub fn active_at(&self, position: Duration) -> impl Iterator<Item = &SubtitleCue> {
        let past = self.latest_end.partition_point(|&end| end <= position);
        self.cues[past..].iter().take_while(move |cue| cue.start <= position).filter(move |cue| position < cue.end)
    }
}

/// A text file's bytes as text, whatever its encoding. Bytes that don't decode become U+FFFD.
fn decode_text(bytes: &[u8]) -> Cow<'_, str> {
    use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE};
    if let Some((encoding, bom)) = Encoding::for_bom(bytes) {
        return encoding.decode_without_bom_handling(&bytes[bom..]).0;
    }
    // UTF-16 without a mark: text in it is mostly ASCII (timings, digits, line breaks), so one
    // byte of each pair is zero far more often than any 8-bit encoding has zero bytes.
    let zeros = |start: usize| bytes.iter().skip(start).step_by(2).filter(|&&b| b == 0).count();
    let pairs = bytes.len() / 2;
    if pairs > 0 && bytes.len().is_multiple_of(2) {
        if zeros(1) * 3 > pairs && zeros(0) * 10 < pairs {
            return UTF_16LE.decode_without_bom_handling(bytes).0;
        }
        if zeros(0) * 3 > pairs && zeros(1) * 10 < pairs {
            return UTF_16BE.decode_without_bom_handling(bytes).0;
        }
    }
    if let Some(text) = UTF_8.decode_without_bom_handling_and_without_replacement(bytes) {
        return text;
    }
    let mut detector = chardetng::EncodingDetector::new(chardetng::Iso2022JpDetection::Deny);
    detector.feed(bytes, true);
    detector.guess(None, chardetng::Utf8Detection::Deny).decode_without_bom_handling(bytes).0
}

/// Normalizes `\r\n` and bare `\r` line endings to `\n`, and replaces NUL bytes with U+FFFD.
/// Borrows without allocating when neither `\r` nor `\0` is present.
pub(crate) fn normalize_line_endings(input: &str) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    if !bytes.contains(&b'\r') && !bytes.contains(&0) {
        return Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                let _ = chars.next_if_eq(&'\n');
                out.push('\n');
            }
            '\0' => out.push('\u{fffd}'),
            _ => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// Parses 1..=3 fractional digits as milliseconds (e.g. `"5"` -> 500 ms, `"25"` -> 250 ms).
pub(crate) fn parse_fraction_millis(fraction: &str) -> Option<u32> {
    if fraction.is_empty() || fraction.len() > 3 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let val: u32 = fraction.parse().ok()?;
    Some(val * 10u32.pow(3 - fraction.len() as u32))
}

/// Strips recognized WebVTT/SRT markup tags, ASS `{\...}` override blocks (including `{\p1}...`
/// vector drawing payloads), and decodes character references in a single pass, so decoded
/// `&lt;i&gt;` stays literal text and is never re-parsed as a tag.
fn strip_markup_and_decode_entities(input: &str) -> Cow<'_, str> {
    if !input.contains(['<', '&', '{']) {
        return Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut changed = false;
    let mut drawing = false;

    while i < bytes.len() {
        match bytes[i] {
            b'{' if bytes.get(i + 1) == Some(&b'\\') => {
                if let Some((block_len, scale)) = match_ass_override(&input[i..]) {
                    if let Some(s) = scale {
                        drawing = s > 0;
                    }
                    i += block_len;
                    changed = true;
                    continue;
                }
                if !drawing {
                    out.push('{');
                } else {
                    changed = true;
                }
                i += 1;
            }
            _ if drawing => {
                let ch = input[i..].chars().next().unwrap();
                i += ch.len_utf8();
                changed = true;
            }
            b'<' => {
                if let Some((tag_len, replacement)) = match_markup_tag(&input[i..]) {
                    if let Some(ch) = replacement {
                        out.push(ch);
                    }
                    i += tag_len;
                    changed = true;
                    continue;
                }
                out.push('<');
                i += 1;
            }
            b'&' => {
                if let Some((entity_len, ch)) = decode_entity(&input[i..]) {
                    out.push(ch);
                    i += entity_len;
                    changed = true;
                    continue;
                }
                out.push('&');
                i += 1;
            }
            _ => {
                let ch = input[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }

    if changed { Cow::Owned(out) } else { Cow::Borrowed(input) }
}

/// Matches an ASS override tag block starting with `{\` up to its closing `}` (no newline inside).
/// Returns `(byte_len, drawing_scale_update)`.
fn match_ass_override(s: &str) -> Option<(usize, Option<u32>)> {
    let close = 1 + s[1..].find(['{', '}', '\n'])?;
    if s.as_bytes()[close] != b'}' {
        return None;
    }
    Some((close + 1, ass::drawing_scale_update(&s[1..close])))
}

/// Matches a WebVTT or SRT tag starting at `s` (`s` starts with `<`).
/// Returns `(byte_len, optional_replacement_char)`.
fn match_markup_tag(s: &str) -> Option<(usize, Option<char>)> {
    // Stop on the next opener as well, so a run of '<' is scanned only once.
    let close = 1 + s[1..].find(['<', '>', '\n'])?;
    if close == 1 || s.as_bytes()[close] != b'>' {
        return None;
    }
    let inner = &s[1..close];

    // WebVTT karaoke timestamp tag, e.g. `<00:01:02.500>` or `<01:02.500>`.
    if vtt::parse_timestamp(inner).is_some() {
        return Some((close + 1, None));
    }

    let closing = inner.starts_with('/');
    let rest = if closing { &inner[1..] } else { inner };
    let name_end = rest.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(rest.len());
    let name = &rest[..name_end];
    let after = &rest[name_end..];

    // Known WebVTT cue span tags + common SRT HTML tags.
    let known = name.eq_ignore_ascii_case("i")
        || name.eq_ignore_ascii_case("b")
        || name.eq_ignore_ascii_case("u")
        || name.eq_ignore_ascii_case("s")
        || name.eq_ignore_ascii_case("c")
        || name.eq_ignore_ascii_case("v")
        || name.eq_ignore_ascii_case("lang")
        || name.eq_ignore_ascii_case("ruby")
        || name.eq_ignore_ascii_case("rt")
        || name.eq_ignore_ascii_case("font")
        || name.eq_ignore_ascii_case("br");
    if !known {
        return None;
    }

    if closing {
        if after.trim().is_empty() {
            return Some((close + 1, None));
        }
        return None;
    }

    // Opening tag: `<br>` allows optional self-closing `/`; other tags allow empty, `.` (WebVTT
    // class), or whitespace (annotation / HTML attribute).
    if name.eq_ignore_ascii_case("br") {
        if after.is_empty() || after.trim() == "/" {
            return Some((close + 1, Some('\n')));
        }
        return None;
    }

    if after.is_empty() || after.starts_with(['.', ' ', '\t']) {
        return Some((close + 1, None));
    }
    None
}

/// Decodes a named or numeric HTML/WebVTT character reference starting at `s` (`&...;`).
fn decode_entity(s: &str) -> Option<(usize, char)> {
    // Bound the search itself, including when the semicolon is missing.
    let semi = s.bytes().take(13).position(|b| b == b';')?;
    if semi < 2 {
        return None;
    }
    let body = &s[1..semi];
    let ch = match body {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "nbsp" => '\u{00A0}',
        "lrm" => '\u{200E}',
        "rlm" => '\u{200F}',
        "quot" => '"',
        "apos" => '\'',
        _ if body.starts_with('#') => {
            let num = &body[1..];
            let code = if let Some(hex) = num.strip_prefix(['x', 'X']) {
                if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return None;
                }
                u32::from_str_radix(hex, 16).ok()?
            } else {
                if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                num.parse::<u32>().ok()?
            };
            if code == 0 {
                return None;
            }
            char::from_u32(code)?
        }
        _ => return None,
    };
    Some((semi + 1, ch))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(track: &SubtitleTrack, ms: u64) -> Vec<&str> {
        track.active_at(Duration::from_millis(ms)).map(|cue| cue.text.as_str()).collect()
    }

    #[test]
    fn auto_detects_srt_and_webvtt_from_content() {
        let srt = "1\n00:00:01,000 --> 00:00:02,000\nHello SRT\n";
        let vtt = "WEBVTT\n\n00:01.000 --> 00:02.000\nHello VTT\n";
        let vtt_bom = "\u{feff}WEBVTT - Intro\r\n\r\n00:01.000 --> 00:02.000\r\nHi\r\n";
        let ass = "[Script Info]\nTitle: Demo\n\n[Events]\nFormat: Start, End, Text\nDialogue: 0:00:01.00,0:00:02.00,Hello ASS\n";
        let ass_events_only = "[Events]\nFormat: Start, End, Text\nDialogue: 0:00:01.00,0:00:02.00,Excerpt\n";
        // An SRT whose dialogue happens to mention `[Events]` / `Dialogue:` must stay SRT.
        let srt_with_brackets = "1\n00:00:01,000 --> 00:00:02,000\n[Events]\nDialogue: not ass\n";

        assert_eq!(SubtitleFormat::detect(srt), Some(SubtitleFormat::Srt));
        assert_eq!(SubtitleFormat::detect(srt_with_brackets), Some(SubtitleFormat::Srt));
        assert_eq!(SubtitleFormat::detect(vtt), Some(SubtitleFormat::WebVtt));
        assert_eq!(SubtitleFormat::detect(vtt_bom), Some(SubtitleFormat::WebVtt));
        assert_eq!(SubtitleFormat::detect(ass), Some(SubtitleFormat::Ass));
        assert_eq!(SubtitleFormat::detect(ass_events_only), Some(SubtitleFormat::Ass));
        assert_eq!(SubtitleFormat::detect("WEBVTTX\n\n00:01.000 --> 00:02.000\nHi"), None);
        assert_eq!(SubtitleFormat::detect("<html>not subtitles</html>"), None);
        assert_eq!(SubtitleFormat::detect(""), None);

        let t_srt = SubtitleTrack::parse(srt);
        assert_eq!(t_srt.format(), Some(SubtitleFormat::Srt));
        assert_eq!(at(&t_srt, 1500), ["Hello SRT"]);

        let t_vtt = SubtitleTrack::parse(vtt);
        assert_eq!(t_vtt.format(), Some(SubtitleFormat::WebVtt));
        assert_eq!(at(&t_vtt, 1500), ["Hello VTT"]);

        let t_ass = SubtitleTrack::parse(ass);
        assert_eq!(t_ass.format(), Some(SubtitleFormat::Ass));
        assert_eq!(at(&t_ass, 1500), ["Hello ASS"]);

        let t_empty = SubtitleTrack::parse("\u{feff}\n \r\n");
        assert_eq!(t_empty.format(), None);
        assert!(t_empty.cues().is_empty());
        assert!(t_empty.skipped().is_empty());

        let t_garbage = SubtitleTrack::parse("<html>not subtitles</html>");
        assert_eq!(t_garbage.format(), None);
        assert!(t_garbage.cues().is_empty());
        assert_eq!(t_garbage.skipped().len(), 1);
        assert_eq!(t_garbage.skipped()[0].line, 1);
        assert_eq!(t_garbage.skipped()[0].format(), None);
        assert_eq!(
            t_garbage.skipped()[0].to_string(),
            "invalid subtitle at line 1: unrecognized subtitle format"
        );
    }

    #[test]
    fn parse_bytes_handles_encodings_for_both_formats() {
        let vtt = "WEBVTT\r\n\r\n00:01.000 --> 00:02.000\r\nمرحبا بكم في الفيلم، هذه ترجمة عربية\r\n";
        let (windows_1256, _, lossy) = encoding_rs::WINDOWS_1256.encode(vtt);
        assert!(!lossy);
        let track = SubtitleTrack::parse_bytes(&windows_1256);
        assert_eq!(track.format(), Some(SubtitleFormat::WebVtt));
        assert!(track.skipped().is_empty());
        assert_eq!(at(&track, 1500), ["مرحبا بكم في الفيلم، هذه ترجمة عربية"]);

        let utf16_le: Vec<u8> = vtt.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let track = SubtitleTrack::parse_bytes(&utf16_le);
        assert_eq!(track.format(), Some(SubtitleFormat::WebVtt));
        assert_eq!(at(&track, 1500), ["مرحبا بكم في الفيلم، هذه ترجمة عربية"]);
    }

    #[test]
    fn plain_text_strips_tags_decodes_entities_and_borrows_clean_text() {
        let plain = SubtitleCue {
            start: Duration::ZERO,
            end: Duration::from_secs(1),
            text: "Plain dialogue".into(),
        };
        assert!(matches!(plain.plain_text(), Cow::Borrowed("Plain dialogue")));

        let rich = SubtitleCue {
            start: Duration::ZERO,
            end: Duration::from_secs(1),
            text: "<v.loud Roger Bingham><i>Tom &amp; Jerry</i> <00:00:00.500><c.yellow>1 &lt; 2</c></v>"
                .into(),
        };
        assert_eq!(rich.plain_text(), "Tom & Jerry 1 < 2");

        // Escaped tags stay literal and are never stripped in a second pass.
        let escaped = SubtitleCue {
            start: Duration::ZERO,
            end: Duration::from_secs(1),
            text: "&lt;i&gt;literal&lt;/i&gt; &nbsp; &#65; &#x42; &quot;hi&quot;".into(),
        };
        assert_eq!(escaped.plain_text(), "<i>literal</i> \u{00A0} A B \"hi\"");

        // Math and non-tag angle brackets are preserved; SRT <font> and <br/> work too.
        let mixed = SubtitleCue {
            start: Duration::ZERO,
            end: Duration::from_secs(1),
            text: "<font color=\"#fff\">1 < 2 and x<y>z</font><br/>R&D".into(),
        };
        assert_eq!(mixed.plain_text(), "1 < 2 and x<y>z\nR&D");

        // Loose `<` before a real tag, double-escaped entities, and RTL marks.
        let tricky = SubtitleCue {
            start: Duration::ZERO,
            end: Duration::from_secs(1),
            text: "a < b <i>hi</i> &amp;lt; &lrm;abc&rlm;".into(),
        };
        assert_eq!(tricky.plain_text(), "a < b hi &lt; \u{200E}abc\u{200F}");

        // ASS override blocks & vector drawing payloads are stripped, while normal code braces stay.
        let ass_cue = SubtitleCue {
            start: Duration::ZERO,
            end: Duration::from_secs(1),
            text: r"{\an8\t(0,500,\fscx120)}{\k50}Ka{\k50}ra{\p1}m 0 0 l 10 10{\p0}oke".into(),
        };
        assert_eq!(ass_cue.plain_text(), "Karaoke");

        let code = SubtitleCue {
            start: Duration::ZERO,
            end: Duration::from_secs(1),
            text: r#"fn main() { println!("hi\n"); }"#.into(),
        };
        assert!(matches!(code.plain_text(), Cow::Borrowed(r#"fn main() { println!("hi\n"); }"#)));
    }

    #[test]
    fn malformed_markup_does_not_hide_later_text() {
        let prefix = "<&".repeat(4096);
        let text = format!("{prefix}<i>字幕</i>&amp;");
        assert_eq!(strip_markup_and_decode_entities(&text), format!("{prefix}字幕&"));
    }

    #[test]
    fn srt_error_alias_and_display_stay_backwards_compatible() {
        let track = SubtitleTrack::from_srt("bad timing\ntext");
        let skipped: &[SrtError] = track.skipped();
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].line, 1);
        assert_eq!(skipped[0].format(), Some(SubtitleFormat::Srt));
        assert_eq!(skipped[0].to_string(), "invalid SRT at line 1: expected a timing line");
    }
}
