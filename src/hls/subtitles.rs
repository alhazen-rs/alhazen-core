//! On-demand HLS WebVTT subtitle rendition fetching (`EXT-X-MEDIA:TYPE=SUBTITLES`).
//!
//! Fetching stays separate from video/audio playback so opening a stream never downloads unused
//! subtitle languages. Applications inspect [`Player::subtitle_renditions`](crate::Player::subtitle_renditions)
//! and call [`Player::fetch_subtitle_track`](crate::Player::fetch_subtitle_track) for the selected language, then query the
//! [`SubtitleTrack`] at `player.position()`.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use url::Url;

use super::crypto::{decrypt_aes128, sequence_iv};
use super::http::Fetcher;
use super::playlist::{InitSection, Key, KeyMethod, Rendition, Segment};
use crate::subtitle::{HlsVttAssembler, SubtitleTrack, VttSegment, parse_vtt_segment_bytes};
use crate::{Error, Result};

/// A WebVTT subtitle track offered by an HLS master playlist (`EXT-X-MEDIA:TYPE=SUBTITLES`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubtitleRendition {
    pub name: String,
    pub language: Option<String>,
    pub default: bool,
    pub forced: bool,
    /// Media playlist URL for this subtitle rendition.
    pub uri: Url,
}

impl SubtitleRendition {
    pub(crate) fn from_rendition(r: &Rendition) -> Option<Self> {
        Some(Self {
            name: r.name.clone(),
            language: r.language.clone(),
            default: r.default,
            forced: r.forced,
            uri: r.uri.clone()?,
        })
    }
}

/// Downloads one playlist snapshot without a player. The first timestamp map in each
/// discontinuity is anchored to playlist time. Prefer [`crate::Player::fetch_subtitle_track`]
/// when the subtitle and main media timestamp origins may differ.
pub fn fetch_subtitle_track(playlist_url: &Url) -> Result<SubtitleTrack> {
    fetch_with_offsets(playlist_url, HashMap::new())
}

pub(super) fn fetch_with_offsets(playlist_url: &Url, offsets: HashMap<u64, i128>) -> Result<SubtitleTrack> {
    let fetch = Fetcher::new(Arc::new(AtomicBool::new(false)));
    let (_, media) = super::track::load(&fetch, playlist_url)?;
    let mut reader = SegmentReader { fetch, init: None, keys: HashMap::new() };
    let mut assembler = HlsVttAssembler::new();
    for (disc, offset) in offsets {
        assembler.set_mpegts_offset(disc, offset);
    }
    let mut start = Duration::ZERO;
    for seg in &media.segments {
        assembler.push_segment(seg.discontinuity_seq, start, reader.read(seg)?);
        start += seg.duration;
    }
    Ok(assembler.finish())
}

/// Downloads are shared by the one-shot and sliding-window paths. The last initialization
/// section may outlive a reload; keys are only reused within one playlist load.
struct SegmentReader {
    fetch: Fetcher,
    init: Option<(InitSection, Vec<u8>)>,
    keys: HashMap<Url, [u8; 16]>,
}

impl SegmentReader {
    fn read(&mut self, seg: &Segment) -> Result<VttSegment> {
        let raw = self.fetch.get(&seg.uri, seg.byte_range)?;
        let bytes = match &seg.key {
            Some(Key { method: KeyMethod::Aes128, uri, iv }) => {
                let key = if let Some(&k) = self.keys.get(uri) {
                    k
                } else {
                    let fetched = self.fetch.get(uri, None)?;
                    let k: [u8; 16] = fetched.data.try_into().map_err(|_| {
                        Error::Demux(format!("AES-128 key at {uri} is not 16 bytes"))
                    })?;
                    self.keys.insert(uri.clone(), k);
                    k
                };
                let iv = iv.unwrap_or_else(|| sequence_iv(seg.sequence));
                decrypt_aes128(&raw.data, &key, &iv)?
            }
            None => raw.data,
        };
        // RFC 8216 §3.5 allows a WebVTT header in a shared initialization section.
        // Cache only the current header; adjacent segments normally share it.
        let segment = if let Some(map) = &seg.map {
            let header = match &self.init {
                Some((prev, header)) if prev == map => header,
                _ => {
                    let mut data = self.fetch.get(&map.uri, map.byte_range)?.data;
                    let parsed = parse_vtt_segment_bytes(&data);
                    if !parsed.skipped.is_empty() || !parsed.cues.is_empty() {
                        return Err(Error::Demux("invalid WebVTT initialization section".into()));
                    }
                    data.extend_from_slice(b"\n\n");
                    &self.init.insert((map.clone(), data)).1
                }
            };
            parse_vtt_segment_bytes(&[header.as_slice(), &bytes].concat())
        } else {
            parse_vtt_segment_bytes(&bytes)
        };
        Ok(segment)
    }
}

struct CachedSegment {
    segment: Segment,
    start: Duration,
    parsed: Arc<VttSegment>,
}

/// A WebVTT playlist refreshed by its caller, without a timer or background thread.
/// The current window owns its parsed segments, so an overlapping segment is downloaded
/// only once and can be realigned when the main clock becomes available.
pub struct SubtitlePlaylist {
    url: Url,
    reader: SegmentReader,
    clock: Weak<super::HlsControl>,
    window: Vec<CachedSegment>,
    assembled: HlsVttAssembler,
    ended: bool,
}

impl SubtitlePlaylist {
    /// Standalone playlist. For alignment with a playing stream prefer
    /// [`crate::Player::subtitle_playlist`]. Construction does no network I/O.
    pub fn new(url: Url) -> Self {
        Self::with_clock(url, Weak::new())
    }

    pub(super) fn with_clock(url: Url, clock: Weak<super::HlsControl>) -> Self {
        let fetch = Fetcher::new(Arc::new(AtomicBool::new(false)));
        Self {
            url,
            reader: SegmentReader { fetch, init: None, keys: HashMap::new() },
            clock,
            window: Vec::new(),
            assembled: HlsVttAssembler::new(),
            ended: false,
        }
    }

    /// The last successfully loaded window, empty before the first refresh.
    pub fn track(&self) -> &SubtitleTrack {
        self.assembled.track()
    }

    /// Blocking. Returns the suggested delay before the next refresh, or `None` at
    /// ENDLIST. A failed request leaves the last complete window available for retry.
    /// After ENDLIST, refreshing only checks for newly observed playback clock offsets.
    pub fn refresh(&mut self) -> Result<Option<Duration>> {
        if self.ended {
            self.align(self.window.len(), true);
            return Ok(None);
        }
        // Always reload the original URL: a redirect may expire between updates.
        let (_, media) = super::track::load(&self.reader.fetch, &self.url)?;
        let target = media.target_duration.max(Duration::from_millis(500));
        // An empty reload has no usable timestamp to replace the current window.
        if media.segments.is_empty() {
            self.ended = media.ended;
            return Ok((!self.ended).then_some(target));
        }
        let append = media.segments.len() >= self.window.len()
            && self.window.iter().zip(&media.segments).all(|(old, new)| old.segment == *new);
        let retained = if append { self.window.len() } else { 0 };
        if retained == media.segments.len() {
            self.align(retained, true);
            self.ended = media.ended;
            return Ok((!self.ended).then_some(target / 2));
        }

        let first = media.media_sequence;
        let old_first = self.window.first().map(|c| c.segment.sequence).unwrap_or(first);
        let previous_end = self.window.last().map_or(Duration::ZERO, |c| c.start + c.segment.duration);
        // Sequence numbers are local to this rendition. Use an overlapping segment's
        // position, or continue from the last known end when the server jumps/restarts.
        let skipped = first.checked_sub(old_first).and_then(|n| usize::try_from(n).ok());
        let continuous = skipped.is_some_and(|n| n <= self.window.len());
        let mut start = if append {
            previous_end
        } else {
            skipped.and_then(|n| self.window.get(n)).map_or(previous_end, |c| c.start)
        };
        if !continuous {
            self.reader.init = None;
        }
        self.reader.keys.clear();
        let mut next = Vec::with_capacity(media.segments.len() - retained);
        for segment in media.segments.into_iter().skip(retained) {
            let old = segment.sequence.checked_sub(old_first)
                .and_then(|n| usize::try_from(n).ok())
                .and_then(|n| self.window.get(n));
            let parsed = match old {
                Some(c) if continuous && c.segment == segment => c.parsed.clone(),
                _ => Arc::new(self.reader.read(&segment)?),
            };
            let duration = segment.duration;
            next.push(CachedSegment { segment, start, parsed });
            start += duration;
        }

        // Commit only after all new segments have been read successfully.
        self.window.truncate(retained);
        self.window.extend(next);
        self.align(retained, continuous);
        self.ended = media.ended;
        Ok((!self.ended).then_some(target))
    }

    // Append in place for an event playlist. Rebuild when the window slides or the
    // player learns a more accurate mapping, keeping anchors for surviving sequences.
    fn align(&mut self, retained: usize, continuous: bool) {
        let offsets = self.clock.upgrade().map(|c| c.subtitle_clock()).unwrap_or_default();
        let remap = self.window[..retained].iter().any(|cached| {
            let disc = cached.segment.discontinuity_seq;
            offsets.get(&disc).is_some_and(|&offset| self.assembled.mpegts_offset(disc) != Some(offset))
        });
        let from = if remap { 0 } else { retained };
        let old = (from == 0).then(|| std::mem::take(&mut self.assembled));
        for cached in &self.window[from..] {
            let disc = cached.segment.discontinuity_seq;
            let anchor = old.as_ref().filter(|_| continuous).and_then(|a| a.mpegts_offset(disc));
            if let Some(offset) = offsets.get(&disc).copied().or(anchor) {
                self.assembled.set_mpegts_offset(disc, offset);
            }
            self.assembled.push_segment(disc, cached.start, (*cached.parsed).clone());
        }
    }
}
