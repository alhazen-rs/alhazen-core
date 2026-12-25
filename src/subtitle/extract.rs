//! Selection, incremental reads and final timing of embedded text tracks.
//! The caller owns the reader and decides when to stop, resume, or publish results.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use super::packet::{decode_packet, decode_until};
use super::{SubtitleCue, SubtitleFormat, SubtitleTrack};
use crate::demux::{Codec, Demuxer, Packet, PacketStep, StreamInfo, StreamKind};
use crate::{Error, Result};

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

    /// Whether packets can be passed to [`super::pgs::Decoder`].
    pub fn is_pgs(&self) -> bool {
        matches!(&self.codec, Codec::Other(id) if id == "S_HDMV/PGS")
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

/// Validate the requested ID before consuming any packets from a dedicated reader.
pub(super) fn subtitle_stream(reader: &dyn Demuxer, id: u32) -> Result<Option<&StreamInfo>> {
    let mut streams = reader.streams().iter().filter(|stream| stream.id == id);
    let Some(stream) = streams.next() else { return Ok(None) };
    if streams.next().is_some() {
        return Err(Error::Demux(format!("ambiguous subtitle stream ID {id}")));
    }
    Ok((stream.kind == StreamKind::Subtitle).then_some(stream))
}

/// Whole-track extraction can resolve a missing duration from the next block in display
/// order (RFC 9559 §5.1.3.5.3). Keep timestamps even for clear samples and non-text events.
struct TrackBuilder {
    info: SubtitleTrackInfo,
    starts: Vec<Duration>,
    cues: Vec<SubtitleCue>,
    batch_start: usize,
}

impl TrackBuilder {
    fn new(info: SubtitleTrackInfo) -> Self {
        Self { info, starts: Vec::new(), cues: Vec::new(), batch_start: 0 }
    }

    fn push(&mut self, packet: &Packet) {
        self.starts.push(packet.pts);
        if packet.duration.is_none() {
            // Only omitted durations get this internal placeholder. Explicit zeroes stay empty.
            self.cues.extend(decode_until(&self.info.codec, packet, packet.pts));
        } else {
            self.cues.extend(decode_packet(&self.info.codec, packet));
        }
    }

    fn finish(mut self) -> EmbeddedSubtitleTrack {
        resolve_durations(&mut self.cues, self.starts, |cue| cue);
        let track = SubtitleTrack::from_parts(self.info.format(), self.cues, Vec::new());
        EmbeddedSubtitleTrack { info: self.info, track }
    }
}

/// Keep format-specific metadata attached when an untimed final cue is dropped.
pub(super) fn resolve_durations<T>(
    items: &mut Vec<T>,
    mut starts: Vec<Duration>,
    cue: impl Fn(&mut T) -> &mut SubtitleCue,
) {
    if !items.iter_mut().map(&cue).any(|c| c.end == c.start) {
        return;
    }
    starts.sort_unstable();
    items.retain_mut(|item| {
        let c = cue(item);
        if c.end == c.start {
            let next = starts.partition_point(|&t| t <= c.start);
            let Some(&end) = starts.get(next) else { return false };
            c.end = end;
        }
        true
    });
}

/// A pull-based scan of a separate demuxer. No background work is started.
/// Drop it to cancel, leaving the demuxer at the last consumed element. A scan
/// borrows the reader exclusively so a seek cannot mix two timelines.
///
/// [`advance`](Self::advance) lets a worker check for cancellation even during a
/// long gap with no subtitles. [`finish`](Self::finish) returns complete indexed
/// tracks, including cues whose end times could only be resolved at EOF.
///
/// ```
/// use alhazen_core::{Result, demux::Demuxer, subtitle::{EmbeddedSubtitleTrack, SubtitleScan}};
///
/// fn load(reader: &mut dyn Demuxer, id: u32, cancelled: impl Fn() -> bool)
///     -> Result<Option<Vec<EmbeddedSubtitleTrack>>>
/// {
///     let mut scan = SubtitleScan::new(reader, |t| t.id == id)?;
///     while !cancelled() {
///         let done = scan.advance(256)?;
///         for cue in scan.new_cues(id) {
///             // Preview this batch on the application's existing timeline.
///             let text = cue.plain_text();
///         }
///         if done {
///             return scan.finish().map(Some);
///         }
///     }
///     Ok(None)
/// }
/// ```
pub struct SubtitleScan<'a> {
    demuxer: &'a mut dyn Demuxer,
    tracks: Vec<TrackBuilder>,
    text_by_stream: HashMap<u32, usize>,
    state: State,
}

enum State {
    Reading,
    End,
    Failed,
}

impl<'a> SubtitleScan<'a> {
    /// Select tracks in container order, without reading any packets.
    pub fn new(demuxer: &'a mut dyn Demuxer, mut select: impl FnMut(&SubtitleTrackInfo) -> bool) -> Result<Self> {
        let mut tracks = Vec::new();
        let mut text_by_stream = HashMap::new();
        for stream in demuxer.streams() {
            if let Some(info) = SubtitleTrackInfo::from_stream(stream).filter(&mut select) {
                if info.is_text() {
                    text_by_stream.insert(info.id, tracks.len());
                }
                tracks.push(TrackBuilder::new(info));
            }
        }

        // Even an unselected track could have the same ID as a selected text stream.
        let mut seen = HashSet::new();
        for stream in demuxer.streams() {
            if text_by_stream.contains_key(&stream.id) && !seen.insert(stream.id) {
                return Err(Error::Demux(format!("ambiguous subtitle stream ID {}", stream.id)));
            }
        }
        let state = if text_by_stream.is_empty() { State::End } else { State::Reading };
        Ok(Self { demuxer, tracks, text_by_stream, state })
    }

    /// Read at most `steps` demuxer units, including skipped blocks. Returns true
    /// when complete. Zero steps only checks the status. Each step can block on I/O.
    /// After an error discard the scan: a partial track cannot be finished.
    pub fn advance(&mut self, steps: usize) -> Result<bool> {
        if steps != 0 {
            for track in &mut self.tracks {
                track.batch_start = track.cues.len();
            }
        }
        match self.state {
            State::End => return Ok(true),
            State::Failed => return Err(Error::Demux("subtitle scan already failed".into())),
            State::Reading if steps == 0 => return Ok(false),
            State::Reading => {}
        }
        let ids = &self.text_by_stream;
        let single = ids.keys().next().copied().filter(|_| ids.len() == 1);
        let accepts = |id| match single {
            Some(wanted) => id == wanted,
            None => ids.contains_key(&id),
        };
        for _ in 0..steps {
            match self.demuxer.scan_packet(&accepts) {
                Ok(PacketStep::Skipped) => {}
                Ok(PacketStep::Packet(packet)) => {
                    if let Some(&index) = ids.get(&packet.stream) {
                        self.tracks[index].push(&packet);
                    }
                }
                Ok(PacketStep::End) => {
                    self.state = State::End;
                    return Ok(true);
                }
                Err(error) => {
                    self.state = State::Failed;
                    return Err(error);
                }
            }
        }
        Ok(false)
    }

    /// Preview only the last batch, including the batch that reached EOF. Cues are in
    /// packet order and may overlap. Missing end times are resolved only by [`Self::finish`].
    pub fn new_cues(&self, track_id: u32) -> impl Iterator<Item = &SubtitleCue> {
        let cues = match self.text_by_stream.get(&track_id) {
            Some(&index) if !matches!(self.state, State::Failed) => {
                let track = &self.tracks[index];
                &track.cues[track.batch_start..]
            }
            _ => &[][..],
        };
        cues.iter().filter(|cue| cue.start < cue.end)
    }

    /// Read the remainder, resolve missing durations, and index the tracks for playback.
    pub fn finish(mut self) -> Result<Vec<EmbeddedSubtitleTrack>> {
        while !self.advance(4096)? {}
        Ok(self.tracks.into_iter().map(TrackBuilder::finish).collect())
    }
}

/// Extracts all embedded subtitle tracks from the current position in a single pass.
/// This consumes packets through EOF. Use a separate demuxer for playback.
///
/// When a duration is absent, the next later timestamp on the same stream ends the cue.
/// Without such a timestamp the cue is omitted. Explicit durations always take precedence.
///
/// All subtitle tracks (including bitmap tracks with `info.is_text() == false` and an empty
/// [`SubtitleTrack`]) are returned in container order. When no text subtitle tracks exist, no
/// packets are read.
pub fn extract_tracks(demuxer: &mut dyn Demuxer) -> Result<Vec<EmbeddedSubtitleTrack>> {
    extract_tracks_matching(demuxer, |_| true)
}

/// Extracts a selection of subtitle tracks in container order, in one pass. For example,
/// `extract_tracks_matching(demuxer, |t| matches!(t.id, 2 | 5))` reads a bilingual pair.
/// The predicate runs once per subtitle track, before any packet is consumed. Selecting
/// no text tracks leaves the packet cursor untouched. Ambiguous text stream IDs are errors.
/// Timing and bitmap handling follow [`extract_tracks`]. For partial reads see [`SubtitleScan`].
pub fn extract_tracks_matching(
    demuxer: &mut dyn Demuxer,
    select: impl FnMut(&SubtitleTrackInfo) -> bool,
) -> Result<Vec<EmbeddedSubtitleTrack>> {
    SubtitleScan::new(demuxer, select)?.finish()
}

/// Extracts a single embedded subtitle track matching `track_id` (`StreamInfo::id`).
/// Returns `Ok(None)` if no subtitle track has that id. For a text track this reads from
/// the current position through EOF. Demuxers may skip unrelated payloads.
/// Missing durations are resolved as in [`extract_tracks`].
pub fn extract_track(demuxer: &mut dyn Demuxer, track_id: u32) -> Result<Option<EmbeddedSubtitleTrack>> {
    Ok(extract_tracks_matching(demuxer, |info| info.id == track_id)?.pop())
}
