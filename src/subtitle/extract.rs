//! Selection, incremental reads and final timing of embedded text tracks.
//! The caller owns the reader and decides when to stop, resume, or publish results.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use super::packet::{decode_packet, decode_until};
use super::{SubtitleCue, SubtitleFormat, SubtitleTrack};
use crate::demux::{Demuxer, PacketStep, StreamInfo, StreamKind, SubtitleCodec, SubtitleTrackInfo, TimedPacket};
use crate::{Error, Result};

impl SubtitleTrackInfo {
    /// Look up a zero-based index in the full [`Demuxer::streams`] list without reading packets.
    /// The subtitle list can have a different order. Use the returned ID for extraction.
    /// An out-of-range index or a stream without subtitles returns `Ok(None)`.
    /// Conflicting stream IDs or metadata return an error.
    ///
    /// ```
    /// use alhazen_core::{Result, demux::Demuxer, subtitle::{self, EmbeddedSubtitleTrack, SubtitleTrackInfo}};
    ///
    /// fn selected_text(reader: &mut dyn Demuxer, index: usize) -> Result<Option<EmbeddedSubtitleTrack>> {
    ///     let track = SubtitleTrackInfo::for_stream_index(reader, index)?;
    ///     let Some(id) = track.filter(|t| t.is_text()).map(|t| t.id) else { return Ok(None) };
    ///     subtitle::extract_track(reader, id)
    /// }
    /// ```
    pub fn for_stream_index(reader: &dyn Demuxer, index: usize) -> Result<Option<&Self>> {
        let Some(stream) = reader.streams().get(index) else { return Ok(None) };
        Ok(resolve_track(reader, stream.id)?.map(|(_, track)| track))
    }

    /// Whether this track's codec is a supported text subtitle format that can be decoded into
    /// [`SubtitleCue`]s (as opposed to bitmap formats such as PGS or VobSub).
    pub fn is_text(&self) -> bool {
        matches!(
            self.codec,
            SubtitleCodec::SubRip | SubtitleCodec::WebVtt | SubtitleCodec::Mp4WebVtt | SubtitleCodec::Ass | SubtitleCodec::Tx3g
        )
    }

    /// Whether packets can be passed to [`super::pgs::Decoder`].
    pub fn is_pgs(&self) -> bool {
        self.codec == SubtitleCodec::Pgs
    }

    /// Corresponding [`SubtitleFormat`] when directly representable as a text sidecar format.
    pub fn format(&self) -> Option<SubtitleFormat> {
        match self.codec {
            SubtitleCodec::SubRip => Some(SubtitleFormat::Srt),
            SubtitleCodec::WebVtt | SubtitleCodec::Mp4WebVtt => Some(SubtitleFormat::WebVtt),
            SubtitleCodec::Ass => Some(SubtitleFormat::Ass),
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

fn check_stream_kind(stream: &StreamInfo) -> Result<()> {
    if stream.kind != StreamKind::Other {
        return Err(Error::Demux(format!("subtitle track {} references an audio or video stream", stream.id)));
    }
    Ok(())
}

// Resolve a single ID without allocating the maps used for multi-track scans.
fn resolve_track(reader: &dyn Demuxer, id: u32) -> Result<Option<(&StreamInfo, &SubtitleTrackInfo)>> {
    let mut tracks = reader.subtitle_tracks().iter().filter(|t| t.id == id);
    let Some(track) = tracks.next() else { return Ok(None) };
    let mut streams = reader.streams().iter().filter(|stream| stream.id == id);
    let Some(stream) = streams.next() else {
        return Err(Error::Demux(format!("subtitle track references unknown stream {id}")));
    };
    if tracks.next().is_some() || streams.next().is_some() {
        return Err(Error::Demux(format!("ambiguous subtitle stream ID {id}")));
    }
    check_stream_kind(stream)?;
    Ok(Some((stream, track)))
}

pub(super) fn subtitle_stream(reader: &dyn Demuxer, id: u32, codec: SubtitleCodec) -> Result<Option<&StreamInfo>> {
    Ok(resolve_track(reader, id)?.and_then(|(stream, track)| (track.codec == codec).then_some(stream)))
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

    fn push(&mut self, sample: &TimedPacket) {
        let packet = &sample.packet;
        self.starts.push(packet.pts);
        if sample.duration.is_none() {
            // Only omitted durations get this internal placeholder. Explicit zeroes stay empty.
            self.cues.extend(decode_until(&self.info.codec, packet, packet.pts));
        } else {
            self.cues.extend(decode_packet(&self.info.codec, sample));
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
        let metadata = demuxer.subtitle_tracks();
        let mut selected = HashSet::new();
        for info in metadata.iter().filter(|info| select(info)) {
            selected.insert(info.id);
            if info.is_text() {
                text_by_stream.insert(info.id, tracks.len());
            }
            tracks.push(TrackBuilder::new(info.clone()));
        }

        // Even an unselected descriptor can make a selected ID ambiguous.
        let mut seen = HashSet::new();
        for track in metadata {
            if selected.contains(&track.id) && !seen.insert(track.id) {
                return Err(Error::Demux(format!("ambiguous subtitle stream ID {}", track.id)));
            }
        }
        seen.clear();
        for stream in demuxer.streams() {
            if selected.contains(&stream.id) {
                check_stream_kind(stream)?;
                if !seen.insert(stream.id) {
                    return Err(Error::Demux(format!("ambiguous subtitle stream ID {}", stream.id)));
                }
            }
        }
        if seen.len() != selected.len() {
            return Err(Error::Demux("subtitle track references an unknown stream".into()));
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
                Ok(PacketStep::Packet(sample)) => {
                    if let Some(&index) = ids.get(&sample.packet.stream) {
                        self.tracks[index].push(&sample);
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
/// no text tracks leaves the packet cursor untouched. Ambiguous or missing stream IDs are errors.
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
///
/// Use a dedicated reader. Listing tracks leaves its packet cursor untouched.
///
/// ```
/// use alhazen_core::{Result, demux::Demuxer, subtitle::{EmbeddedSubtitleTrack, extract_track}};
///
/// fn first_text(reader: &mut dyn Demuxer) -> Result<Option<EmbeddedSubtitleTrack>> {
///     let Some(track) = reader.subtitle_tracks().iter().find(|track| track.is_text()) else {
///         return Ok(None);
///     };
///     let id = track.id;
///     extract_track(reader, id)
/// }
/// ```
pub fn extract_track(demuxer: &mut dyn Demuxer, track_id: u32) -> Result<Option<EmbeddedSubtitleTrack>> {
    let Some((_, info)) = resolve_track(demuxer, track_id)? else { return Ok(None) };
    let mut builder = TrackBuilder::new(info.clone());
    if info.is_text() {
        while let Some(sample) = demuxer.next_packet_for(track_id)? {
            builder.push(&sample);
        }
    }
    Ok(Some(builder.finish()))
}
