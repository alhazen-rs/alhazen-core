//! Compressed display sets indexed by presentation time. Seeking must replay
//! dependent palette and object updates, even across clears and expired sets.

use std::io::BufRead;
use std::time::Duration;

use super::{Decoder, Display, END, Header, PCS, invalid, sup::Segments, take_segment};
use crate::demux::Demuxer;
use crate::subtitle::SubtitleTrackInfo;
use crate::subtitle::extract::subtitle_stream;
use crate::Result;

/// Random access to a single PGS track. Stores compressed segments in memory
/// and caches one decoded display and its graphics state. For sequential reads
/// with bounded memory, use [`super::SupReader`] or [`Decoder`].
///
/// ```
/// use alhazen_core::subtitle::pgs::Track;
/// # fn read(bytes: &[u8], position: std::time::Duration) -> alhazen_core::Result<()> {
/// let mut track = Track::from_sup(bytes)?;
/// if let Some(display) = track.active_at(position)? {
///     // Draw display.regions in order.
/// }
/// # Ok(()) }
/// ```
pub struct Track {
    sets: Vec<Set>,
    cache: Option<Cache>,
}

struct Set {
    start: Duration,
    end: Option<Duration>,
    // Index of the nearest preceding independent composition (or this set).
    anchor: usize,
    data: Vec<u8>,
}

struct Cache {
    index: usize,
    decoder: Decoder,
    display: Display,
}

impl Track {
    /// Index a `.sup` sidecar in one pass. Composition timestamps must be in
    /// nondecreasing order after unwrapping. Pixel data is decoded on demand.
    pub fn from_sup(reader: impl BufRead) -> Result<Self> {
        let mut segments = Segments::new(reader);
        let mut index = Index::default();
        while let Some((start, data)) = segments.read()? {
            index.push(data, start, None)?;
        }
        index.finish()
    }

    /// Read one embedded PGS track through EOF on a separate demuxer.
    /// Missing or non-PGS IDs return `None` without reading any packets.
    pub fn extract(reader: &mut dyn Demuxer, id: u32) -> Result<Option<Self>> {
        let Some(stream) = subtitle_stream(reader, id)? else { return Ok(None) };
        if !SubtitleTrackInfo::from_stream(stream).is_some_and(|info| info.is_pgs()) {
            return Ok(None);
        }
        let mut index = Index::default();
        while let Some(packet) = reader.next_packet_for(id)? {
            index.push(&packet.data, packet.pts, packet.duration)?;
        }
        index.finish().map(Some)
    }

    /// The visible display at `position`, or `None` before the first display,
    /// after a clear or in a gap. A replacement always wins, even after it expires.
    /// On a cache miss this may decode from the last independent composition.
    /// A malformed object can fail the query without affecting later epochs.
    pub fn active_at(&mut self, position: Duration) -> Result<Option<&Display>> {
        let next = self.sets.partition_point(|set| set.start <= position);
        let Some(index) = next.checked_sub(1) else { return Ok(None) };
        let set = &self.sets[index];
        if set.end.is_some_and(|end| end <= position) {
            return Ok(None);
        }
        if self.cache.as_ref().is_none_or(|cache| cache.index != index) {
            self.seek(index)?;
        }
        Ok(self.cache.as_ref().map(|cache| &cache.display).filter(|d| !d.regions.is_empty()))
    }

    fn seek(&mut self, index: usize) -> Result<()> {
        let target = &self.sets[index];
        // Take ownership so an error can never leave a partially advanced cache.
        let (mut decoder, first) = match self.cache.take() {
            Some(cache) if (target.anchor..index).contains(&cache.index) => (cache.decoder, cache.index + 1),
            _ => (Decoder::default(), target.anchor),
        };
        for set in &self.sets[first..index] {
            decoder.block(&set.data, set.start, None)?;
        }
        let duration = target.end.map(|end| end - target.start);
        let display = decoder.decode(&target.data, target.start, duration)?.ok_or_else(|| invalid("missing END"))?;
        self.cache = Some(Cache { index, decoder, display });
        Ok(())
    }
}

#[derive(Default)]
struct Index {
    sets: Vec<Set>,
    pending: Option<Set>,
}

impl Index {
    fn push(&mut self, block: &[u8], start: Duration, duration: Option<Duration>) -> Result<()> {
        let mut data = block;
        let (mut kind, mut body) = take_segment(&mut data)?;
        let mut set = match (self.pending.take(), kind) {
            (None, PCS) => self.begin(Header::read(&mut body)?, start, duration)?,
            (None, _) => return Err(invalid("missing PCS")),
            (Some(_), PCS) => return Err(invalid("missing END segment")),
            (Some(set), _) => set,
        };
        // Matroska blocks may pack multiple segments from one display set.
        while kind != END && !data.is_empty() {
            (kind, body) = take_segment(&mut data)?;
            if kind == PCS {
                return Err(invalid("unexpected PCS inside block"));
            }
        }
        set.data.extend_from_slice(block);
        if kind == END {
            if !body.is_empty() || !data.is_empty() {
                return Err(invalid("invalid END or trailing data"));
            }
            self.sets.push(set);
        } else {
            self.pending = Some(set);
        }
        Ok(())
    }

    fn begin(&mut self, header: Header, start: Duration, duration: Option<Duration>) -> Result<Set> {
        let mut anchor = self.sets.len();
        if let Some(previous) = self.sets.last_mut() {
            if start < previous.start {
                return Err(invalid("composition timestamps out of order"));
            }
            previous.end = Some(previous.end.unwrap_or(start).min(start));
            if !header.independent {
                anchor = previous.anchor;
            }
        }
        let end = duration.map(|d| start.saturating_add(d));
        Ok(Set { start, end, anchor, data: Vec::new() })
    }

    fn finish(self) -> Result<Track> {
        if self.pending.is_some() {
            return Err(invalid("missing END segment"));
        }
        Ok(Track { sets: self.sets, cache: None })
    }
}
