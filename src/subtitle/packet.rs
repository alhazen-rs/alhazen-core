//! Container-embedded subtitle packet decoding and extraction through the [`Demuxer`] port.
//!
//! Container adapters (`MatroskaDemuxer`, `Mp4Demuxer`, …) expose subtitle [`StreamInfo`] and
//! [`Packet`]s with `pts` and `duration`, without knowing subtitle text formats. This module owns
//! decoding those packets into [`SubtitleCue`]s and populating [`SubtitleTrack`]s.

use std::borrow::Cow;
use std::collections::HashMap;

use crate::Result;
use crate::demux::{Codec, Demuxer, Packet, StreamInfo, StreamKind};

use super::ass::{self, DialogueText};
use super::{SubtitleCue, SubtitleFormat, SubtitleTrack, decode_text, normalize_line_endings};

/// Metadata describing an embedded subtitle track reported by a container [`Demuxer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubtitleTrackInfo {
    /// Container-level track id (`StreamInfo::id`).
    pub id: u32,
    pub codec: Codec,
    pub language: Option<String>,
    pub name: Option<String>,
    pub default: bool,
    pub forced: bool,
}

impl SubtitleTrackInfo {
    /// Extracts subtitle track metadata from `stream`, returning `None` for non-subtitle streams.
    pub fn from_stream(stream: &StreamInfo) -> Option<Self> {
        if stream.kind != StreamKind::Subtitle {
            return None;
        }
        Some(Self {
            id: stream.id,
            codec: stream.codec.clone(),
            language: stream.language.clone(),
            name: stream.name.clone(),
            default: stream.default,
            forced: stream.forced,
        })
    }

    /// Whether this track's codec is a supported text subtitle format that can be decoded into
    /// [`SubtitleCue`]s (as opposed to bitmap formats such as PGS or VobSub).
    pub fn is_text(&self) -> bool {
        matches!(self.codec, Codec::SubRip | Codec::WebVtt | Codec::Ass | Codec::Tx3g)
    }

    /// Corresponding [`SubtitleFormat`] when directly representable as a text sidecar format.
    pub fn format(&self) -> Option<SubtitleFormat> {
        match self.codec {
            Codec::SubRip => Some(SubtitleFormat::Srt),
            Codec::WebVtt => Some(SubtitleFormat::WebVtt),
            Codec::Ass => Some(SubtitleFormat::Ass),
            _ => None,
        }
    }
}

/// An embedded subtitle track extracted from a container, pairing its stream metadata with its
/// decoded [`SubtitleTrack`] (empty for non-text/bitmap tracks).
#[derive(Debug)]
pub struct EmbeddedSubtitleTrack {
    pub info: SubtitleTrackInfo,
    pub track: SubtitleTrack,
}

/// Decodes one container subtitle [`Packet`] into zero, one, or more [`SubtitleCue`]s.
///
/// Supported embedded encodings:
/// - Matroska `S_TEXT/UTF8` / `S_TEXT/ASCII` (`Codec::SubRip`)
/// - Matroska `S_TEXT/ASS` / `S_TEXT/SSA` (`Codec::Ass`)
/// - Matroska `S_TEXT/WEBVTT` and ISO-BMFF MP4 `wvtt` (`Codec::WebVtt`)
/// - MP4 / QuickTime 3GPP Timed Text `tx3g` / `text` (`Codec::Tx3g`)
///
/// Packets without a positive `duration`, empty clearing samples (`tx3g` length 0, MP4 `vtte`),
/// ASS vector-drawing-only packets, and unsupported bitmap codecs return an empty `Vec`.
pub fn decode_packet(codec: &Codec, packet: &Packet) -> Vec<SubtitleCue> {
    let Some(duration) = packet.duration.filter(|d| !d.is_zero()) else {
        return Vec::new();
    };
    let start = packet.pts;
    let end = start.saturating_add(duration);
    if end <= start {
        return Vec::new();
    }

    match codec {
        Codec::SubRip => decode_plain_text(&packet.data)
            .map(|text| SubtitleCue { start, end, text })
            .into_iter()
            .collect(),
        Codec::Ass => decode_matroska_ass(&packet.data)
            .map(|text| SubtitleCue { start, end, text })
            .into_iter()
            .collect(),
        Codec::WebVtt => {
            if is_mp4_wvtt_boxes(&packet.data) {
                decode_mp4_wvtt(&packet.data)
                    .into_iter()
                    .map(|text| SubtitleCue { start, end, text })
                    .collect()
            } else {
                decode_plain_text(&packet.data)
                    .map(|text| SubtitleCue { start, end, text })
                    .into_iter()
                    .collect()
            }
        }
        Codec::Tx3g => decode_tx3g(&packet.data)
            .map(|text| SubtitleCue { start, end, text })
            .into_iter()
            .collect(),
        _ => Vec::new(),
    }
}

/// Extracts all embedded subtitle tracks from the current position in a single pass.
/// This consumes packets through EOF. Use a separate demuxer for playback.
///
/// All subtitle tracks (including bitmap tracks with `info.is_text() == false` and an empty
/// [`SubtitleTrack`]) are returned in container order. When no text subtitle tracks exist, no
/// packets are read.
pub fn extract_tracks(demuxer: &mut dyn Demuxer) -> Result<Vec<EmbeddedSubtitleTrack>> {
    let mut tracks = Vec::new();
    let mut text_by_stream = HashMap::new();

    for stream in demuxer.streams() {
        if let Some(info) = SubtitleTrackInfo::from_stream(stream) {
            let idx = tracks.len();
            let format = info.format();
            if info.is_text() {
                text_by_stream.insert(info.id, idx);
            }
            tracks.push(EmbeddedSubtitleTrack { info, track: SubtitleTrack::empty(format) });
        }
    }

    if text_by_stream.is_empty() {
        return Ok(tracks);
    }

    while let Some(packet) = demuxer.next_packet()? {
        if let Some(&idx) = text_by_stream.get(&packet.stream) {
            let embedded = &mut tracks[idx];
            for cue in decode_packet(&embedded.info.codec, &packet) {
                embedded.track.push_cue(cue);
            }
        }
    }

    Ok(tracks)
}

/// Extracts a single embedded subtitle track matching `track_id` (`StreamInfo::id`).
/// Returns `Ok(None)` if no subtitle track has that id. For a text track this reads from
/// the current position through EOF, including packets on other streams.
pub fn extract_track(demuxer: &mut dyn Demuxer, track_id: u32) -> Result<Option<EmbeddedSubtitleTrack>> {
    let Some(info) = demuxer
        .streams()
        .iter()
        .find(|s| s.id == track_id)
        .and_then(SubtitleTrackInfo::from_stream)
    else {
        return Ok(None);
    };

    let mut track = SubtitleTrack::empty(info.format());
    if !info.is_text() {
        return Ok(Some(EmbeddedSubtitleTrack { info, track }));
    }

    while let Some(packet) = demuxer.next_packet()? {
        if packet.stream == track_id {
            for cue in decode_packet(&info.codec, &packet) {
                track.push_cue(cue);
            }
        }
    }

    Ok(Some(EmbeddedSubtitleTrack { info, track }))
}

// A short UTF-8 sample ending in NUL (e.g. "Yes\0") can look like BOM-less
// UTF-16 to a detector designed for whole files. tx3g UTF-16 carries a BOM.
fn packet_text(bytes: &[u8]) -> Cow<'_, str> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Cow::Borrowed(text.trim_start_matches('\u{feff}')),
        Err(_) => decode_text(bytes),
    }
}

fn decode_plain_text(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    let decoded = packet_text(bytes);
    // A trailing zero byte can be part of a UTF-16 code unit. Only trim decoded NULs.
    let normalized = normalize_line_endings(decoded.trim_end_matches('\0'));
    let trimmed = normalized.trim_end_matches('\n');
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Decodes a Matroska `S_TEXT/ASS` / `S_TEXT/SSA` block payload:
/// `ReadOrder,Layer,Style,Name,MarginL,MarginR,MarginV,Effect,Text`.
fn decode_matroska_ass(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    let decoded = packet_text(bytes);
    let normalized = normalize_line_endings(decoded.trim_end_matches('\0'));
    let text_field = normalized.splitn(9, ',').nth(8)?;
    match ass::normalize_dialogue_text(text_field) {
        DialogueText::Text(text) => Some(text),
        DialogueText::Empty | DialogueText::NonText => None,
    }
}

/// Decodes a 3GPP TS 26.245 / QuickTime `tx3g` sample: 2-byte big-endian text byte length
/// followed by UTF-8 or UTF-16 (with BOM) text, then optional modifier boxes.
fn decode_tx3g(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 2 {
        return None;
    }
    let len = u16::from_be_bytes([bytes[0], bytes[1]]) as usize;
    if len == 0 || bytes.len() < 2 + len {
        return None;
    }
    decode_plain_text(&bytes[2..2 + len])
}

/// Returns true when `data` is an exact sequence of ISO-BMFF WebVTT sample boxes
/// (`vttc`, `vtte`, `vtta`) per ISO/IEC 14496-30.
fn is_mp4_wvtt_boxes(data: &[u8]) -> bool {
    if data.len() < 8 {
        return false;
    }
    let mut pos = 0usize;
    while pos < data.len() {
        let Some((kind, _, end)) = next_iso_box(data, pos) else {
            return false;
        };
        if !matches!(kind, b"vttc" | b"vtte" | b"vtta") {
            return false;
        }
        pos = end;
    }
    pos == data.len()
}

/// Extracts `payl` UTF-8 text from each `vttc` cue box in an ISO-BMFF `wvtt` sample.
fn decode_mp4_wvtt(data: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some((kind, payload, end)) = next_iso_box(data, pos) {
        if kind == b"vttc" {
            let mut inner = 0usize;
            while let Some((child_kind, child_payload, child_end)) = next_iso_box(payload, inner) {
                if child_kind == b"payl"
                    && let Some(text) = decode_plain_text(child_payload)
                {
                    out.push(text);
                }
                inner = child_end;
            }
        }
        pos = end;
    }
    out
}

/// Parses one ISO-BMFF box header at `pos`, returning `(fourcc, payload, next_pos)`.
fn next_iso_box(data: &[u8], pos: usize) -> Option<(&[u8], &[u8], usize)> {
    let head = data.get(pos..pos + 8)?;
    let size = u32::from_be_bytes(head[..4].try_into().ok()?) as usize;
    let (start, end) = match size {
        1 => {
            let big = u64::from_be_bytes(data.get(pos + 8..pos + 16)?.try_into().ok()?) as usize;
            if big < 16 {
                return None;
            }
            (pos + 16, pos.checked_add(big)?)
        }
        0 => (pos + 8, data.len()),
        n if n >= 8 => (pos + 8, pos.checked_add(n)?),
        _ => return None,
    };
    let payload = data.get(start..end)?;
    Some((&head[4..8], payload, end))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn packet(stream: u32, start_ms: u64, dur_ms: Option<u64>, data: Vec<u8>) -> Packet {
        Packet {
            stream,
            pts: Duration::from_millis(start_ms),
            duration: dur_ms.map(Duration::from_millis),
            keyframe: true,
            data,
            generation: 0,
        }
    }

    fn iso_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn tx3g_trims_whole_characters_only_after_decoding() {
        for (bytes, expected) in [
            (&[0xff, 0xfe, b'H', 0, b'i', 0][..], "Hi"),
            (&[0xfe, 0xff, 0, b'H', 0, b'i', 0, 0], "Hi"),
            (b"Yes\0", "Yes"),
        ] {
            let mut sample = (bytes.len() as u16).to_be_bytes().to_vec();
            sample.extend_from_slice(bytes);
            let cues = decode_packet(&Codec::Tx3g, &packet(3, 0, Some(1000), sample));
            assert_eq!(cues[0].text, expected);
        }
    }

    #[test]
    fn decodes_subrip_ass_tx3g_and_webvtt_packets() {
        // Matroska S_TEXT/UTF8 with trailing NUL and CRLF.
        let srt_pkt = packet(1, 1000, Some(2000), b"Line 1\r\nLine 2\0".to_vec());
        let cues = decode_packet(&Codec::SubRip, &srt_pkt);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].start, Duration::from_millis(1000));
        assert_eq!(cues[0].end, Duration::from_millis(3000));
        assert_eq!(cues[0].text, "Line 1\nLine 2");

        // Matroska S_TEXT/ASS (ReadOrder,Layer,Style,Name,MarginL,MarginR,MarginV,Effect,Text).
        let ass_pkt = packet(2, 2000, Some(1500), br"0,0,Default,,0,0,0,,{\an8}Hello, world!\NLine 2".to_vec());
        let cues = decode_packet(&Codec::Ass, &ass_pkt);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].plain_text(), "Hello, world!\nLine 2");

        // Matroska S_TEXT/ASS pure vector drawing packet yields no cue.
        let drawing_pkt = packet(2, 2000, Some(1500), br"1,0,Signs,,0,0,0,,{\p1}m 0 0 l 10 10{\p0}".to_vec());
        assert!(decode_packet(&Codec::Ass, &drawing_pkt).is_empty());

        // MP4 tx3g (2-byte BE length + UTF-8 + trailing modifier box).
        let text = "你好世界";
        let mut tx3g = (text.len() as u16).to_be_bytes().to_vec();
        tx3g.extend_from_slice(text.as_bytes());
        tx3g.extend_from_slice(&iso_box(b"styl", &[0, 0]));
        let cues = decode_packet(&Codec::Tx3g, &packet(3, 500, Some(1000), tx3g));
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "你好世界");

        // Empty tx3g clearing sample yields nothing.
        assert!(decode_packet(&Codec::Tx3g, &packet(3, 1500, Some(500), vec![0, 0])).is_empty());

        // Matroska raw S_TEXT/WEBVTT packet.
        let mkv_vtt = packet(4, 1000, Some(1000), b"<v Bob>Hi &amp; bye</v>".to_vec());
        let cues = decode_packet(&Codec::WebVtt, &mkv_vtt);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].plain_text(), "Hi & bye");

        // MP4 wvtt sample with two overlapping `vttc` boxes and a `vtte` box.
        let mut wvtt = Vec::new();
        wvtt.extend_from_slice(&iso_box(b"vttc", &iso_box(b"payl", b"<i>First</i>")));
        wvtt.extend_from_slice(&iso_box(b"vttc", &iso_box(b"payl", b"Second")));
        let cues = decode_packet(&Codec::WebVtt, &packet(5, 4000, Some(2000), wvtt));
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].plain_text(), "First");
        assert_eq!(cues[1].text, "Second");

        let empty_wvtt = iso_box(b"vtte", &[]);
        assert!(decode_packet(&Codec::WebVtt, &packet(5, 6000, Some(1000), empty_wvtt)).is_empty());

        // Bitmap subtitle codec and missing duration yield empty.
        assert!(decode_packet(&Codec::Other("S_HDMV/PGS".into()), &srt_pkt).is_empty());
        assert!(decode_packet(&Codec::SubRip, &packet(1, 0, None, b"hi".to_vec())).is_empty());
    }
}
