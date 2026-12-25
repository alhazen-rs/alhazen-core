//! Advanced SubStation Alpha (`.ass`) and SubStation Alpha (`.ssa`) parser.
//! Use [`Track`] for positioned text and style runs or [`SubtitleTrack::from_ass`]
//! for the plain text timeline.

mod layout;
mod style;

pub use layout::{Line, Run, Track};
pub use style::{Margins, Style};

use std::time::Duration;

use super::{
    SubtitleCue, SubtitleError, SubtitleFormat, SubtitleTrack, normalize_line_endings,
    parse_fraction_millis,
};

#[derive(Clone, Copy)]
struct EventColumns {
    start: usize,
    end: usize,
    text: usize,
    count: usize,
    layout: LayoutColumns,
}

#[derive(Clone, Copy, Default)]
struct LayoutColumns {
    layer: Option<usize>,
    style: Option<usize>,
    left: Option<usize>,
    right: Option<usize>,
    vertical: Option<usize>,
}

pub(super) struct Fields<'a> {
    layer: &'a str,
    style: &'a str,
    left: &'a str,
    right: &'a str,
    vertical: &'a str,
}

impl LayoutColumns {
    fn read<'a>(self, fields: &[&'a str]) -> Fields<'a> {
        let get = |column: Option<usize>| column.map_or("", |i| fields[i].trim());
        Fields {
            layer: get(self.layer), style: get(self.style), left: get(self.left),
            right: get(self.right), vertical: get(self.vertical),
        }
    }
}

/// Standard ASS v4+ `[Events]` column layout, used when a file omits the `Format:` line:
/// `Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text`.
const DEFAULT_ASS_COLUMNS: EventColumns = EventColumns {
    start: 1, end: 2, text: 9, count: 10,
    layout: LayoutColumns { layer: Some(0), style: Some(3), left: Some(5), right: Some(6), vertical: Some(7) },
};

/// Returns true if `input` (UTF-8, optional BOM already stripped or present) looks like an
/// ASS/SSA script: its first non-empty, non-comment line is `[Script Info]`, or it starts with
/// `[Events]` followed by a `Format:` or `Dialogue:` entry.
pub(super) fn has_signature(input: &str) -> bool {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut lines = input
        .split(['\n', '\r'])
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with(';'));

    let Some(first) = lines.next() else {
        return false;
    };
    if first.eq_ignore_ascii_case("[script info]") {
        return true;
    }
    if !first.eq_ignore_ascii_case("[events]") {
        return false;
    }
    for line in lines {
        if line.starts_with('[') && line.ends_with(']') {
            return false;
        }
        if let Some((key, _)) = line.split_once(':') {
            let key = key.trim();
            if key.eq_ignore_ascii_case("dialogue") || key.eq_ignore_ascii_case("format") {
                return true;
            }
        }
    }
    false
}

pub(super) fn parse(input: &str) -> SubtitleTrack {
    let mut cues = Vec::new();
    let skipped = parse_events(input, |cue, _| cues.push(cue));
    SubtitleTrack::from_parts(Some(SubtitleFormat::Ass), cues, skipped)
}

fn parse_events(input: &str, mut emit: impl FnMut(SubtitleCue, Fields<'_>)) -> Vec<SubtitleError> {
    let normalized = normalize_line_endings(input.strip_prefix('\u{feff}').unwrap_or(input));
    let mut in_events = false;
    let mut saw_events = false;
    let mut columns: Option<EventColumns> = None;
    let mut skipped = Vec::new();

    for (idx, line) in normalized.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(';') || trimmed.starts_with("!:") {
            continue;
        }

        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_events = trimmed.eq_ignore_ascii_case("[events]");
            if in_events {
                saw_events = true;
                columns = None;
            }
            continue;
        }

        if !in_events {
            continue;
        }

        let Some((key, value)) = line.trim_start().split_once(':') else {
            skipped.push(SubtitleError::new(
                Some(SubtitleFormat::Ass),
                line_no,
                "expected an [Events] entry",
            ));
            continue;
        };
        let key = key.trim();

        if key.eq_ignore_ascii_case("format") {
            match parse_format(value) {
                Ok(parsed) => columns = Some(parsed),
                Err(reason) => {
                    skipped.push(SubtitleError::new(Some(SubtitleFormat::Ass), line_no, reason));
                }
            }
            continue;
        }

        // Standard non-dialogue `[Events]` records are ignored without errors.
        if key.eq_ignore_ascii_case("comment")
            || key.eq_ignore_ascii_case("picture")
            || key.eq_ignore_ascii_case("sound")
            || key.eq_ignore_ascii_case("movie")
            || key.eq_ignore_ascii_case("command")
        {
            continue;
        }

        if !key.eq_ignore_ascii_case("dialogue") {
            continue;
        }

        let cols = columns.unwrap_or(DEFAULT_ASS_COLUMNS);
        match parse_dialogue(value, cols) {
            DialogueResult::Cue(cue, fields) => emit(cue, fields),
            DialogueResult::NonText => {}
            DialogueResult::Error(reason) => {
                skipped.push(SubtitleError::new(Some(SubtitleFormat::Ass), line_no, reason));
            }
        }
    }

    if !saw_events {
        skipped.push(SubtitleError::new(
            Some(SubtitleFormat::Ass),
            1,
            "missing [Events] section",
        ));
    }

    skipped
}

fn parse_format(value: &str) -> Result<EventColumns, &'static str> {
    let mut start = None;
    let mut end = None;
    let mut text = None;
    let mut count = 0usize;
    let mut layout = LayoutColumns::default();

    for (i, col) in value.split(',').enumerate() {
        let name = col.trim();
        if name.eq_ignore_ascii_case("start") {
            start = Some(i);
        } else if name.eq_ignore_ascii_case("end") {
            end = Some(i);
        } else if name.eq_ignore_ascii_case("text") {
            text = Some(i);
        } else if name.eq_ignore_ascii_case("layer") {
            layout.layer = Some(i);
        } else if name.eq_ignore_ascii_case("style") {
            layout.style = Some(i);
        } else if name.eq_ignore_ascii_case("marginl") {
            layout.left = Some(i);
        } else if name.eq_ignore_ascii_case("marginr") {
            layout.right = Some(i);
        } else if name.eq_ignore_ascii_case("marginv") {
            layout.vertical = Some(i);
        }
        count = i + 1;
    }

    let start = start.ok_or("Format missing Start column")?;
    let end = end.ok_or("Format missing End column")?;
    let text = text.ok_or("Format missing Text column")?;
    if text + 1 != count {
        return Err("Format Text column must be last");
    }
    Ok(EventColumns { start, end, text, count, layout })
}

enum DialogueResult<'a> {
    Cue(SubtitleCue, Fields<'a>),
    /// Vector drawing (`{\p1}...`) or pure inline comment/override with no visible text.
    NonText,
    Error(&'static str),
}

fn parse_dialogue(value: &str, cols: EventColumns) -> DialogueResult<'_> {
    let fields: Vec<&str> = value.splitn(cols.count, ',').collect();
    if fields.len() < cols.count {
        return DialogueResult::Error("too few fields in Dialogue line");
    }

    let Some(start) = parse_timestamp(fields[cols.start].trim()) else {
        return DialogueResult::Error("invalid start time");
    };
    let Some(end) = parse_timestamp(fields[cols.end].trim()) else {
        return DialogueResult::Error("invalid end time");
    };
    if end <= start {
        return DialogueResult::Error("end must be after start");
    }

    match normalize_dialogue_text(fields[cols.text]) {
        DialogueText::Empty => DialogueResult::Error("missing subtitle text"),
        DialogueText::NonText => DialogueResult::NonText,
        DialogueText::Text(text) => DialogueResult::Cue(SubtitleCue { start, end, text }, cols.layout.read(&fields)),
    }
}

/// Decodes a Matroska `S_TEXT/ASS` / `S_TEXT/SSA` block payload:
/// `ReadOrder,Layer,Style,Name,MarginL,MarginR,MarginV,Effect,Text`.
pub(super) fn decode_block<T>(
    bytes: &[u8],
    emit: impl FnOnce(String, Fields<'_>, &str) -> T,
) -> Option<T> {
    let decoded = super::packet::packet_text(bytes);
    let normalized = normalize_line_endings(decoded.trim_end_matches('\0'));
    let mut fields = normalized.splitn(9, ',');
    let order = fields.next()?.trim();
    let layout = Fields {
        layer: fields.next()?.trim(),
        style: fields.next()?.trim(),
        left: fields.nth(1)?.trim(), // Skip Name.
        right: fields.next()?.trim(),
        vertical: fields.next()?.trim(),
    };
    // Skip Effect. The text field can contain commas.
    match normalize_dialogue_text(fields.nth(1)?) {
        DialogueText::Text(text) => Some(emit(text, layout, order)),
        DialogueText::Empty | DialogueText::NonText => None,
    }
}

enum DialogueText {
    Empty,
    NonText,
    Text(String),
}

/// Normalizes ASS dialogue text:
/// - Converts `\N` / `\n` outside `{...}` into `\n`, and `\h` into U+00A0.
/// - Drops pure inline comments (`{comment}` with no `\`) and strips comment prefixes before `\`
///   in `{comment\tag}` so every remaining `{...}` block starts with `{\`.
/// - Tracks `\p<n>` drawing mode; lines with only vector drawings or override/comment blocks
///   return `NonText` so callers get real dialogue without spurious skipped errors.
fn normalize_dialogue_text(raw: &str) -> DialogueText {
    if raw.is_empty() {
        return DialogueText::Empty;
    }

    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    let mut drawing = false;
    let mut has_visible_text = false;
    // Once there is no closing brace left, subsequent openers are literal.
    let mut may_close = true;

    while i < bytes.len() {
        match bytes[i] {
            b'{' if may_close => {
                if let Some(rel_end) = raw[i + 1..].find('}') {
                    let body = &raw[i + 1..i + 1 + rel_end];
                    if let Some(slash) = body.find('\\') {
                        let tags = &body[slash..];
                        if let Some(scale) = drawing_scale_update(tags) {
                            drawing = scale > 0;
                        }
                        out.push('{');
                        out.push_str(tags);
                        out.push('}');
                    }
                    // Pure `{comment}` (without `\`) is dropped per ASS spec.
                    i += rel_end + 2;
                    continue;
                }
                may_close = false;
                if !drawing {
                    has_visible_text = true;
                }
                out.push('{');
                i += 1;
            }
            b'\\' if i + 1 < bytes.len() => match bytes[i + 1] {
                b'N' | b'n' => {
                    out.push('\n');
                    i += 2;
                }
                b'h' => {
                    if !drawing {
                        has_visible_text = true;
                    }
                    out.push('\u{00A0}');
                    i += 2;
                }
                _ => {
                    if !drawing {
                        has_visible_text = true;
                    }
                    out.push('\\');
                    i += 1;
                }
            },
            _ => {
                let ch = raw[i..].chars().next().unwrap();
                if !drawing && !ch.is_whitespace() {
                    has_visible_text = true;
                }
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }

    if has_visible_text {
        DialogueText::Text(out)
    } else if raw.trim().is_empty() {
        DialogueText::Empty
    } else {
        DialogueText::NonText
    }
}

// Ignore nested overrides in unsupported transforms such as \t(...\fs80).
fn tags(body: &str) -> impl Iterator<Item = &str> {
    let mut depth = 0usize;
    body.split(move |c| {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ => {}
        }
        c == '\\' && depth == 0
    }).skip(1).map(str::trim)
}

fn drawing_scale(tag: &str) -> Option<u32> {
    if tag.starts_with('r') {
        return Some(0);
    }
    let value = tag.strip_prefix('p')?;
    let end = value.bytes().take_while(u8::is_ascii_digit).count();
    if end == 0 || value.as_bytes().get(end).is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }
    Some(value[..end].parse().unwrap_or(1))
}

/// The last drawing scale or reset, ignoring other tags such as \pos and \pbo.
pub(super) fn drawing_scale_update(body: &str) -> Option<u32> {
    tags(body).filter_map(drawing_scale).last()
}

/// Parses an ASS/SSA timestamp: `H:MM:SS.cc` (hours 1..=20 digits, minutes/seconds 1..=2 digits
/// `< 60`, `.` separator, 1..=3 fractional digits).
fn parse_timestamp(s: &str) -> Option<Duration> {
    let (hours, rest) = s.split_once(':')?;
    let (minutes, rest) = rest.split_once(':')?;
    let (seconds, fraction) = rest.split_once('.')?;
    let digits = |part: &str, max: usize| {
        !part.is_empty() && part.len() <= max && part.bytes().all(|b| b.is_ascii_digit())
    };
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
    fn parses_standard_ass_v4_plus_with_commas_escapes_and_comments() {
        let ass = "\u{feff}[Script Info]\r\n\
                   Title: Sample\r\n\
                   ScriptType: v4.00+\r\n\r\n\
                   [V4+ Styles]\r\n\
                   Format: Name, Fontname, Fontsize\r\n\
                   Style: Default,Noto Sans,48\r\n\r\n\
                   [Events]\r\n\
                   Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n\
                   Comment: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,Translator note\r\n\
                   Dialogue: 0,0:00:01.05,0:00:03.50,Default,,0,0,0,,{\\an8}Hello, world!\\NSecond\\hline\r\n\
                   Dialogue: 0,0:00:04.00,0:00:05.25,Default,,0,0,0,,{note}Clean {note2\\i1}italic{\\i0}\r\n";

        let track = SubtitleTrack::from_ass(ass);
        assert_eq!(track.format(), Some(SubtitleFormat::Ass));
        assert!(track.skipped().is_empty());
        assert_eq!(track.cues().len(), 2);

        assert_eq!(track.cues()[0].start, Duration::from_millis(1050));
        assert_eq!(track.cues()[0].end, Duration::from_millis(3500));
        assert_eq!(at(&track, 1050), ["{\\an8}Hello, world!\nSecond\u{00A0}line"]);
        assert_eq!(track.cues()[0].plain_text(), "Hello, world!\nSecond\u{00A0}line");

        assert_eq!(track.cues()[1].start, Duration::from_millis(4000));
        assert_eq!(track.cues()[1].end, Duration::from_millis(5250));
        assert_eq!(at(&track, 4500), ["Clean {\\i1}italic{\\i0}"]);
        assert_eq!(track.cues()[1].plain_text(), "Clean italic");
    }

    #[test]
    fn parses_ssa_v4_and_custom_format_column_order() {
        let ssa = "[Script Info]\n\
                   ScriptType: v4.00\n\n\
                   [Events]\n\
                   Format: End, Marked, Start, Text\n\
                   Dialogue: 0:00:02.50,Marked=0,0:00:01.00,First, with comma\n";

        let track = SubtitleTrack::from_ass(ssa);
        assert!(track.skipped().is_empty());
        assert_eq!(track.cues().len(), 1);
        assert_eq!(track.cues()[0].start, Duration::from_millis(1000));
        assert_eq!(track.cues()[0].end, Duration::from_millis(2500));
        assert_eq!(at(&track, 1500), ["First, with comma"]);
    }

    #[test]
    fn skips_vector_drawings_and_comment_only_lines_without_errors() {
        let ass = "[Script Info]\n\
                   [Events]\n\
                   Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
                   Dialogue: 0,0:00:01.00,0:00:05.00,Signs,,0,0,0,,{\\pos(320,240)\\p1}m 0 0 l 100 0 100 50 0 50{\\p0}\n\
                   Dialogue: 0,0:00:01.00,0:00:05.00,Signs,,0,0,0,,{\\p2}m 0 0 l 10 10\n\
                   Dialogue: 0,0:00:01.00,0:00:05.00,Default,,0,0,0,,{only a comment}\n\
                   Dialogue: 0,0:00:02.00,0:00:04.00,Signs,,0,0,0,,{\\pos(100,200)\\pbo-5}Positioned text\n\
                   Dialogue: 0,0:00:06.00,0:00:08.00,Signs,,0,0,0,,{\\p1}m 0 0 l 10 10{\\p0}Mixed text\n";

        let track = SubtitleTrack::from_ass(ass);
        assert!(track.skipped().is_empty());
        assert_eq!(track.cues().len(), 2);
        assert_eq!(track.cues()[0].plain_text(), "Positioned text");
        assert_eq!(track.cues()[1].plain_text(), "Mixed text");
    }

    #[test]
    fn reports_missing_events_and_malformed_dialogue_lines() {
        let no_events = SubtitleTrack::from_ass("not an ass file");
        assert!(no_events.cues().is_empty());
        assert_eq!(no_events.skipped().len(), 1);
        assert_eq!(no_events.skipped()[0].line, 1);
        assert_eq!(no_events.skipped()[0].to_string(), "invalid ASS at line 1: missing [Events] section");

        let ass = "[Script Info]\n\
                   [Events]\n\
                   Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
                   Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,ok\n\
                   Dialogue: 0,0:00:03.00,0:00:02.00,Default,,0,0,0,,reversed\n\
                   Dialogue: 0,0:60:00.00,0:61:00.00,Default,,0,0,0,,bad minutes\n\
                   Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,\n\
                   Dialogue: 0,too,few\n\
                   Dialogue: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,later\n";

        let track = SubtitleTrack::from_ass(ass);
        assert_eq!(track.skipped().iter().map(|e| e.line).collect::<Vec<_>>(), [5, 6, 7, 8]);
        assert_eq!(at(&track, 1500), ["ok"]);
        assert_eq!(at(&track, 5500), ["later"]);
    }

    #[test]
    fn drawing_scale_update_distinguishes_p_from_pos_and_pbo() {
        assert_eq!(drawing_scale_update(r"\pos(100,200)\pbo-5"), None);
        assert_eq!(drawing_scale_update(r"\pos(100,200)\p1"), Some(1));
        assert_eq!(drawing_scale_update(r"\p1\p0"), Some(0));
        assert_eq!(drawing_scale_update(r"\p4\c&HFFFFFF&"), Some(4));
    }
}
