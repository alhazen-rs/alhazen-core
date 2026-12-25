//! MP4 / ISO-BMFF demuxer (indexes all samples up front via `re_mp4`).

use std::io::{BufReader, Read, Seek, SeekFrom};
use std::time::Duration;

use super::{Codec, Demuxer, Metadata, Packet, PacketStep, PcmFormat, StreamInfo, StreamKind, SubtitleCodec, SubtitleTrackInfo, TimedPacket};
use crate::source::{CachedSource, MediaSource, cache};
use crate::{Error, Result};

struct SampleRef {
    stream: u32,
    offset: u64,
    size: u64,
    pts: Duration,
    // Store decode time and duration in the index's native nanoseconds. This keeps
    // the per-sample footprint unchanged on 64-bit targets when adding durations.
    dts_ns: u64,
    duration_ns: u64,
    keyframe: bool,
}

/// Tracks whose samples are stored further apart than this (in bytes, at the same decode time)
/// are read through one connection each instead of a shared read window this large.
const MAX_SHARED_WINDOW: u64 = 32 << 20;

/// Where samples are read from: one reader for all tracks, or one per track.
struct Reader {
    /// The track this reader serves; `None` serves every track.
    stream: Option<u32>,
    src: Box<dyn MediaSource>,
}

pub struct Mp4Demuxer {
    readers: Vec<Reader>,
    streams: Vec<StreamInfo>,
    subtitles: Vec<SubtitleTrackInfo>,
    /// All samples of all tracks in decode-time order.
    samples: Vec<SampleRef>,
    cursor: usize,
    video_track: Option<u32>,
    metadata: Option<Metadata>,
}

impl Mp4Demuxer {
    pub fn open(src: Box<dyn MediaSource>) -> Result<Self> {
        Self::open_with(src, MAX_SHARED_WINDOW)
    }

    fn open_with(mut src: Box<dyn MediaSource>, max_shared_window: u64) -> Result<Self> {
        if !src.is_seekable() {
            return Err(Error::Unsupported("MP4 from a non-seekable source"));
        }
        let size = src.byte_len().ok_or(Error::Unsupported("MP4 from a source of unknown length"))?;
        // The index (`moov`) is wherever the writer put it: first (`faststart`) or after the media
        // data (phones, recorders, OBS). Walking the top-level box headers finds it either way
        // without reading the media data. re_mp4 keeps only three fields of the AAC config, so
        // its raw bytes are needed anyway.
        let index = read_index(src.as_mut(), size);
        let (moov_start, moov) = index.as_ref().map(|i| (i.moov_start, i.moov.clone())).unwrap_or_default();
        let mut meta = Metadata::default();
        super::tags::mp4::parse_moov_tags(&moov, &mut meta);
        // re_mp4 rejects iTunes tag data it doesn't know (a PNG cover, type 14): it never sees
        // `moov/udta`, whose tags were just read above.
        let mp4 = match index.as_ref().and_then(Index::standalone) {
            // The index is already in memory: parse it there instead of walking the file again
            // (with the index at the end, that is two more requests over HTTP).
            Some(bytes) => re_mp4::Mp4::read_bytes(&bytes),
            // Fragmented files (their samples are listed in `moof`s through the whole file), or
            // a file whose boxes `read_index` could not follow.
            None => {
                let hide = udta_offset(&moov).map(|at| moov_start + at + 4);
                src.seek(SeekFrom::Start(0))?;
                re_mp4::Mp4::read(BufReader::new(HideBox { src: src.as_mut(), hide, pos: 0 }), size)
            }
        }
        .map_err(|e| Error::Demux(format!("mp4: {e}")))?;

        let mut streams = Vec::new();
        let mut subtitles = Vec::new();
        let mut samples = Vec::new();
        // The part of a video edit list's skip that re_mp4 doesn't apply (a stream-copy cut): audio
        // skips it too, and only the audio's skip beyond it is encoder priming.
        let mut video_unapplied_skip = Duration::ZERO;
        // Collect subtitle descriptors in the order of the trak boxes.
        if mp4.moov.traks.len() != mp4.tracks().len() {
            return Err(Error::Demux("mp4: duplicate track id".into()));
        }
        for trak in &mp4.moov.traks {
            let track = mp4.tracks().get(&trak.tkhd.track_id).ok_or_else(|| Error::Demux("mp4: missing track".into()))?;
            let kind = match track.kind {
                Some(re_mp4::TrackKind::Video) => StreamKind::Video,
                Some(re_mp4::TrackKind::Audio) => StreamKind::Audio,
                _ => StreamKind::Other,
            };
            let codec = track
                .codec_string(&mp4)
                .map(|s| Codec::from_mp4_codec_string(&s))
                .unwrap_or_else(|| Codec::Other("unknown".into()));
            let timescale = track.timescale.max(1);
            let edit_skip = trak.edts.as_ref().and_then(|e| e.elst.as_ref()).and_then(|elst| {
                leading_skip(elst.entries.iter().map(|e| e.media_time))
            });
            // Fragmented files (fMP4, HLS/DASH segments): re_mp4 does not normalise fragment
            // times, so a video edit list (the B-frame delay) is applied here, to every sample.
            let fragmented = trak.mdia.minf.stbl.stsz.sample_count == 0 && !track.samples.is_empty();
            // Nothing plays on this track until its leading empty edits end (a recording's audio
            // often starts late); re_mp4 does not apply them. Fragments keep the timing their
            // `tfdt` gives them (HLS lines segments up by it).
            let start_delay = trak.edts.as_ref().and_then(|e| e.elst.as_ref()).filter(|_| !fragmented).map_or(Duration::ZERO, |elst| {
                leading_empty_edits(elst.entries.iter().map(|e| (e.segment_duration, e.media_time)), mp4.moov.mvhd.timescale)
            });
            let shift = match (kind, edit_skip) {
                (StreamKind::Video, Some(skip)) if fragmented => skip as i64,
                _ => 0,
            };
            if kind == StreamKind::Video
                && !fragmented
                && let Some(skip) = edit_skip
            {
                let stbl = &trak.mdia.minf.stbl;
                let stts: Vec<(u32, u32)> = stbl.stts.entries.iter().map(|e| (e.sample_count, e.sample_delta)).collect();
                let ctts: Vec<(u32, i32)> =
                    stbl.ctts.iter().flat_map(|c| &c.entries).map(|e| (e.sample_count, e.sample_offset)).collect();
                let unapplied = skip as i64 - min_composition(&stts, &ctts);
                if unapplied > 0 {
                    video_unapplied_skip = video_unapplied_skip.max(ticks(unapplied, timescale));
                }
            }
            let mut info = StreamInfo::new(track.track_id, kind, codec);
            info.width = track.width as u32;
            info.height = track.height as u32;
            info.duration = Some(ticks(track.duration as i64, timescale) + start_delay);
            info.extradata = track.raw_codec_config(&mp4);
            if let re_mp4::StsdBoxContent::Mp4a(mp4a) = &track.trak(&mp4).mdia.minf.stbl.stsd.contents {
                // re_mp4 gives no codec string for mp4a; the esds object type tells AAC from MP3.
                let object_type = mp4a_esds(&moov, track.track_id).and_then(parse_esds).map(|(t, _)| t);
                info.codec = match object_type {
                    Some(0x69 | 0x6B) => Codec::Mp3,
                    _ => Codec::Aac,
                };
                info.sample_rate = mp4a.samplerate.value() as u32;
                info.channels = mp4a.channelcount;
                info.extradata = raw_audio_specific_config(&moov, track.track_id).or_else(|| {
                    mp4a.esds.as_ref().map(|esds| {
                        let d = &esds.es_desc.dec_config.dec_specific;
                        audio_specific_config(d.profile, d.freq_index, d.chan_conf)
                    })
                });
                // Encoder priming (AAC: 1024 frames, HE-AAC: more): the edit list says where the
                // presentation starts, which is what Matroska calls CodecDelay. Adjusted for the
                // video's own skip after the loop.
                if let Some(skip) = edit_skip {
                    info.codec_delay = ticks(skip as i64, timescale);
                }
            }
            // re_mp4 only knows a few sample entries; QuickTime ProRes tracks come out as
            // "unknown" with no kind, so read the sample entry's FourCC ourselves.
            let fourcc = sample_entry_fourcc(&moov, track.track_id);
            if matches!(info.codec, Codec::Other(_))
                && let Some(code) = fourcc
                && let Codec::ProRes = Codec::from_mp4_codec_string(&String::from_utf8_lossy(&code))
            {
                info.codec = Codec::ProRes;
                info.kind = StreamKind::Video;
            }
            if matches!(info.codec, Codec::Other(_))
                && let Some((fourcc, entry)) = sample_entry(&moov, track.track_id)
                && let Some((codec, extradata)) = compressed_audio_entry(fourcc, entry)
            {
                info.codec = codec;
                info.kind = StreamKind::Audio;
                info.extradata = extradata;
                // AudioSampleEntry: channelcount at 16, samplerate (16.16) at 24.
                let u16_at = |at: usize| entry.get(at..at + 2).map(|b| u16::from_be_bytes([b[0], b[1]]));
                info.channels = u16_at(16).unwrap_or(0);
                info.sample_rate = u16_at(24).unwrap_or(0) as u32;
            }
            if matches!(info.codec, Codec::Other(_))
                && let Some((fourcc, entry)) = sample_entry(&moov, track.track_id)
                && let Some((format, channels, rate)) = pcm_entry(fourcc, entry)
            {
                info.codec = Codec::Pcm(format);
                info.kind = StreamKind::Audio;
                (info.channels, info.sample_rate) = (channels, rate);
            }
            // Tracks re_mp4 has no codec for still have a handler type: an audio track we cannot
            // decode should be reported as such, not silently ignored.
            if info.kind == StreamKind::Other {
                let handler = handler_type(&moov, track.track_id);
                info.kind = match handler {
                    Some(b"soun") => StreamKind::Audio,
                    Some(b"vide") => StreamKind::Video,
                    _ => StreamKind::Other,
                };
                if matches!(handler, Some(b"sbtl" | b"text" | b"subt")) {
                    let codec = match fourcc.as_ref() {
                        Some(b"tx3g" | b"text") => SubtitleCodec::Tx3g,
                        Some(b"wvtt") => SubtitleCodec::Mp4WebVtt,
                        _ => {
                            let id = fourcc.map(|code| String::from_utf8_lossy(&code).into_owned());
                            SubtitleCodec::Other(id.unwrap_or_else(|| info.codec.to_string()))
                        }
                    };
                    subtitles.push(SubtitleTrackInfo {
                        id: info.id, codec, default: info.default, forced: false,
                        language: track_language(&moov, info.id), name: track_name(&moov, info.id),
                    });
                }
            }
            if info.kind == StreamKind::Video
                && let Some((_, entry)) = sample_entry(&moov, track.track_id)
            {
                // VisualSampleEntry: 78 bytes of fields before its child boxes.
                visual_colour(entry.get(78..).unwrap_or_default(), &mut info);
            }
            let delay_ns = start_delay.as_nanos() as u64;
            let track_samples = track.samples.iter().map(|s| SampleRef {
                stream: track.track_id,
                offset: s.offset,
                size: s.size,
                pts: ticks(s.composition_timestamp - shift, s.timescale.max(1)) + start_delay,
                dts_ns: ticks_ns(s.decode_timestamp - shift, s.timescale.max(1)).saturating_add(delay_ns),
                duration_ns: ticks_ns(s.duration as i64, s.timescale.max(1)),
                keyframe: s.is_sync,
            });
            match info.codec {
                // QuickTime stores PCM as one "sample" per audio frame (6 bytes for 24-bit stereo):
                // merge contiguous ones into packets of up to PCM_PACKET_FRAMES frames.
                Codec::Pcm(f) => {
                    let frame = (f.bits as u64 / 8 * info.channels as u64).max(1);
                    samples.extend(merge_contiguous(track_samples, frame * PCM_PACKET_FRAMES));
                }
                _ => samples.extend(track_samples),
            }
            streams.push(info);
        }
        // Preserve the track-ID order of mp4.tracks().values() for the player's
        // first video, default audio, and existing consumers of streams().
        streams.sort_unstable_by_key(|s| s.id);
        for s in streams.iter_mut().filter(|s| s.kind == StreamKind::Audio) {
            s.codec_delay = s.codec_delay.saturating_sub(video_unapplied_skip);
        }
        let samples = interleave_by_time(samples);
        let video_track = streams.iter().find(|s| s.kind == StreamKind::Video).map(|s| s.id);
        let readers = plan_readers(src, &samples, max_shared_window);
        Ok(Self { readers, streams, subtitles, samples, cursor: 0, video_track, metadata: (!meta.is_empty()).then_some(meta) })
    }
}

impl Demuxer for Mp4Demuxer {
    fn streams(&self) -> &[StreamInfo] {
        &self.streams
    }

    fn subtitle_tracks(&self) -> &[SubtitleTrackInfo] {
        &self.subtitles
    }

    fn metadata(&self) -> Option<&Metadata> {
        self.metadata.as_ref()
    }

    fn scan_packet(&mut self, accepts: &dyn Fn(u32) -> bool) -> Result<PacketStep> {
        // The index is in memory. Avoid reading every video frame for a subtitle scan.
        let Some(sample) = self.samples.get(self.cursor) else { return Ok(PacketStep::End) };
        if !accepts(sample.stream) {
            self.cursor += 1;
            return Ok(PacketStep::Skipped);
        }
        let duration = Some(Duration::from_nanos(sample.duration_ns));
        Ok(self.next_packet()?.map_or(PacketStep::End, |packet| {
            PacketStep::Packet(TimedPacket { packet, duration })
        }))
    }

    fn next_packet(&mut self) -> Result<Option<Packet>> {
        let Some(s) = self.samples.get(self.cursor) else {
            return Ok(None);
        };
        self.cursor += 1;
        let mut data = vec![0u8; s.size as usize];
        let reader = match self.readers.iter_mut().position(|r| r.stream.is_none_or(|id| id == s.stream)) {
            Some(i) => &mut self.readers[i].src,
            None => &mut self.readers[0].src,
        };
        reader.seek(SeekFrom::Start(s.offset))?;
        reader.read_exact(&mut data)?;
        Ok(Some(Packet { stream: s.stream, pts: s.pts, keyframe: s.keyframe, data, generation: 0 }))
    }

    fn seek(&mut self, target: Duration) -> Result<Duration> {
        let video = self.video_track;
        let is_video_key = |s: &SampleRef| Some(s.stream) == video && s.keyframe;
        let key = self
            .samples
            .iter()
            .enumerate()
            .filter(|(_, s)| is_video_key(s) && s.pts <= target)
            .max_by_key(|(_, s)| s.pts)
            .or_else(|| self.samples.iter().enumerate().find(|(_, s)| is_video_key(s)))
            .map(|(i, _)| i)
            .unwrap_or(0);
        // Samples of other tracks with the keyframe's decode time sort before it (by track id).
        let mut index = key;
        while index > 0 && self.samples[index - 1].dts_ns == self.samples[key].dts_ns {
            index -= 1;
        }
        self.cursor = index;
        Ok(self.samples.get(key).map(|s| s.pts).unwrap_or_default())
    }
}

/// Audio frames per merged PCM packet.
const PCM_PACKET_FRAMES: u64 = 2048;

/// Merges runs of samples stored back to back into samples of at most `max_bytes`.
fn merge_contiguous(samples: impl Iterator<Item = SampleRef>, max_bytes: u64) -> Vec<SampleRef> {
    let mut out: Vec<SampleRef> = Vec::new();
    for s in samples {
        if let Some(last) = out.last_mut()
            && last.offset + last.size == s.offset
            && last.size + s.size <= max_bytes
        {
            last.size += s.size;
            last.duration_ns = last.duration_ns.saturating_add(s.duration_ns);
            continue;
        }
        out.push(s);
    }
    out
}

/// All samples of all tracks in decode-time order. Files usually store tracks interleaved, but
/// one that stores all video before all audio would otherwise starve the audio clock while video
/// back-pressure blocks demuxing.
fn interleave_by_time(mut samples: Vec<SampleRef>) -> Vec<SampleRef> {
    samples.sort_by_key(|s| (s.dts_ns, s.stream));
    samples
}

/// Offset, within `moov`'s body, of its `udta` child box.
fn udta_offset(moov: &[u8]) -> Option<u64> {
    let mut at = 0usize;
    while at + 8 <= moov.len() {
        let size = match u32::from_be_bytes(moov[at..at + 4].try_into().ok()?) as usize {
            1 => u64::from_be_bytes(moov.get(at + 8..at + 16)?.try_into().ok()?) as usize,
            0 => moov.len() - at,
            s => s,
        };
        if &moov[at + 4..at + 8] == b"udta" {
            return Some(at as u64);
        }
        if size < 8 || size > moov.len() - at {
            return None;
        }
        at += size;
    }
    None
}

/// A reader over the file with the 4 bytes at `hide` (a box type) read as `free`.
struct HideBox<'a> {
    src: &'a mut dyn MediaSource,
    hide: Option<u64>,
    pos: u64,
}

impl Read for HideBox<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.src.read(buf)?;
        if let Some(hide) = self.hide {
            for (i, &b) in b"free".iter().enumerate() {
                let at = hide + i as u64;
                if (self.pos..self.pos + n as u64).contains(&at) {
                    buf[(at - self.pos) as usize] = b;
                }
            }
        }
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for HideBox<'_> {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        self.pos = self.src.seek(to)?;
        Ok(self.pos)
    }
}

/// The top-level boxes needed to parse a non-fragmented file without its media data.
struct Index {
    /// The whole `ftyp` box, if it came before `moov`.
    ftyp: Option<Vec<u8>>,
    /// File offset of `moov`'s body.
    moov_start: u64,
    /// The body of `moov`.
    moov: Vec<u8>,
}

impl Index {
    /// `ftyp` followed by `moov`: a complete file for re_mp4 to parse, without the media data.
    /// Sample offsets in `moov` are absolute file offsets, so they stay valid. `None` for
    /// fragmented files, whose samples are listed in `moof` boxes elsewhere in the file.
    fn standalone(&self) -> Option<Vec<u8>> {
        let ftyp = self.ftyp.as_ref()?;
        if child(&self.moov, b"mvex").is_some() {
            return None;
        }
        let mut out = Vec::with_capacity(ftyp.len() + 16 + self.moov.len());
        out.extend_from_slice(ftyp);
        match u32::try_from(self.moov.len() + 8) {
            Ok(len) => {
                out.extend_from_slice(&len.to_be_bytes());
                out.extend_from_slice(b"moov");
            }
            Err(_) => {
                out.extend_from_slice(&1u32.to_be_bytes());
                out.extend_from_slice(b"moov");
                out.extend_from_slice(&(self.moov.len() as u64 + 16).to_be_bytes());
            }
        }
        let body = out.len();
        out.extend_from_slice(&self.moov);
        if let Some(at) = udta_offset(&self.moov) {
            // See `HideBox`: re_mp4 must not see `udta`.
            let at = body + at as usize + 4;
            out[at..at + 4].copy_from_slice(b"free");
        }
        Some(out)
    }
}

/// The top-level `moov` box (and the `ftyp` before it), found by walking the top-level box
/// headers wherever `moov` is: `mdat` is never read.
fn read_index(src: &mut dyn MediaSource, size: u64) -> Option<Index> {
    let mut pos = 0u64;
    let mut ftyp = None;
    while pos + 8 <= size {
        src.seek(SeekFrom::Start(pos)).ok()?;
        let mut head = [0u8; 16];
        src.read_exact(&mut head[..8]).ok()?;
        let mut len = u32::from_be_bytes(head[..4].try_into().ok()?) as u64;
        let mut header = 8;
        if len == 1 {
            src.read_exact(&mut head[8..16]).ok()?;
            len = u64::from_be_bytes(head[8..16].try_into().ok()?);
            header = 16;
        } else if len == 0 {
            len = size - pos;
        }
        if len < header {
            return None;
        }
        match &head[4..8] {
            b"moov" => {
                let body = len - header;
                if body > 256 << 20 {
                    return None;
                }
                let mut moov = vec![0u8; body as usize];
                src.read_exact(&mut moov).ok()?;
                return Some(Index { ftyp, moov_start: pos + header, moov });
            }
            b"ftyp" if ftyp.is_none() && len <= 4096 => {
                let mut bytes = head[..header as usize].to_vec();
                bytes.resize(len as usize, 0);
                src.read_exact(&mut bytes[header as usize..]).ok()?;
                ftyp = Some(bytes);
            }
            _ => {}
        }
        pos = pos.checked_add(len)?;
    }
    None
}

/// What reading `samples` in order through one forward-moving window needs: how far behind the
/// furthest byte read so far a sample can start (`back`), and the largest jump past it (`gap`).
/// Finely interleaved files need a few KiB of each; files written in big per-track chunks (half
/// a second or more, as phones do) need a chunk's worth; files storing one track after the other
/// need about the whole file.
fn read_span<'a>(samples: impl Iterator<Item = &'a SampleRef>) -> (u64, u64) {
    let (mut back, mut gap, mut furthest) = (0, 0, None::<u64>);
    for s in samples {
        if let Some(hi) = furthest {
            if s.offset >= hi {
                gap = gap.max(s.offset - hi);
            } else {
                back = back.max(hi - s.offset);
            }
        }
        let end = s.offset + s.size;
        furthest = Some(furthest.map_or(end, |hi| hi.max(end)));
    }
    (back, gap)
}

/// A read window sized for `samples` (see [`read_span`]), at most `max` bytes.
fn windowed(src: Box<dyn MediaSource>, (back, gap): (u64, u64), max: u64) -> Box<dyn MediaSource> {
    let chunk = cache::CHUNK as u64;
    // The window keeps at least 3/4 of its size behind the read position.
    let window = ((back.min(max) + 2 * chunk) * 4 / 3).max(cache::WINDOW as u64);
    let read_through = gap.min(max).max(cache::READ_THROUGH);
    Box::new(CachedSource::with_limits(src, window as usize, read_through))
}

/// Chooses how samples are read, from where the sample table says they are stored. Local files
/// seek for free and are read directly. Network sources get one read window shared by all tracks
/// when the tracks' samples lie close together, so the file streams in order through a single
/// connection; when they lie far apart, a window and connection per track, so no track waits
/// for the others' data to download.
fn plan_readers(src: Box<dyn MediaSource>, samples: &[SampleRef], max_shared_window: u64) -> Vec<Reader> {
    if src.is_local() {
        return vec![Reader { stream: None, src }];
    }
    let shared = read_span(samples.iter());
    let mut tracks: Vec<u32> = samples.iter().map(|s| s.stream).collect();
    tracks.sort_unstable();
    tracks.dedup();
    if shared.0 > max_shared_window && tracks.len() > 1 {
        let others: Option<Vec<_>> = tracks[1..].iter().map(|_| src.reopen()).collect();
        if let Some(others) = others {
            return tracks
                .iter()
                .zip(std::iter::once(src).chain(others))
                .map(|(&id, src)| {
                    let span = read_span(samples.iter().filter(|s| s.stream == id));
                    Reader { stream: Some(id), src: windowed(src, span, MAX_SHARED_WINDOW) }
                })
                .collect();
        }
    }
    vec![Reader { stream: None, src: windowed(src, shared, max_shared_window.max(MAX_SHARED_WINDOW)) }]
}

/// Child boxes of `data` as (type, payload).
fn boxes(data: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    let mut pos = 0;
    std::iter::from_fn(move || {
        let head = data.get(pos..pos + 8)?;
        let len = u32::from_be_bytes(head[..4].try_into().ok()?) as usize;
        let (start, end) = match len {
            1 => {
                let big = u64::from_be_bytes(data.get(pos + 8..pos + 16)?.try_into().ok()?) as usize;
                (pos + 16, pos.checked_add(big)?)
            }
            0 => (pos + 8, data.len()),
            n if n >= 8 => (pos + 8, pos + n),
            _ => return None,
        };
        let payload = data.get(start..end)?;
        let kind = &head[4..8];
        pos = end;
        Some((kind, payload))
    })
}

fn child<'a>(data: &'a [u8], kind: &[u8]) -> Option<&'a [u8]> {
    boxes(data).find(|(k, _)| *k == kind).map(|(_, p)| p)
}

/// The sample entries (payload of `stsd` after version/flags and entry count) of `track_id`.
fn sample_entries(moov: &[u8], track_id: u32) -> Option<&[u8]> {
    let trak = trak(moov, track_id)?;
    let stsd = child(child(child(child(trak, b"mdia")?, b"minf")?, b"stbl")?, b"stsd")?;
    stsd.get(8..)
}

/// The `trak` box of `track_id`.
fn trak(moov: &[u8], track_id: u32) -> Option<&[u8]> {
    boxes(moov).filter(|(k, _)| *k == b"trak").map(|(_, p)| p).find(|trak| {
        child(trak, b"tkhd").and_then(|tkhd| {
            let at = if tkhd.first() == Some(&1) { 20 } else { 12 };
            Some(u32::from_be_bytes(tkhd.get(at..at + 4)?.try_into().ok()?))
        }) == Some(track_id)
    })
}

/// `track_id`'s handler type (`vide`, `soun`, `sbtl`, …) from `mdia/hdlr`.
fn handler_type(moov: &[u8], track_id: u32) -> Option<&[u8; 4]> {
    let hdlr = child(child(trak(moov, track_id)?, b"mdia")?, b"hdlr")?;
    hdlr.get(8..12)?.try_into().ok()
}

/// ISO 639-2/T 3-letter language tag from `mdia/mdhd`, if present and not `"und"`.
fn track_language(moov: &[u8], track_id: u32) -> Option<String> {
    let mdhd = child(child(trak(moov, track_id)?, b"mdia")?, b"mdhd")?;
    let at = if mdhd.first() == Some(&1) { 32 } else { 20 };
    let packed = u16::from_be_bytes(mdhd.get(at..at + 2)?.try_into().ok()?);
    let chars = [
        ((packed >> 10) & 0x1F) as u8 + 0x60,
        ((packed >> 5) & 0x1F) as u8 + 0x60,
        (packed & 0x1F) as u8 + 0x60,
    ];
    if !chars.iter().all(u8::is_ascii_lowercase) {
        return None;
    }
    let lang = std::str::from_utf8(&chars).ok()?;
    (lang != "und").then(|| lang.to_owned())
}

/// Human-readable track name from `mdia/hdlr` (ISO-BMFF null-terminated UTF-8 or QuickTime
/// Pascal-prefixed string).
fn track_name(moov: &[u8], track_id: u32) -> Option<String> {
    let hdlr = child(child(trak(moov, track_id)?, b"mdia")?, b"hdlr")?;
    let raw = hdlr.get(24..)?;
    if raw.is_empty() {
        return None;
    }
    let slice = if let Some(&len) = raw.first()
        && len as usize == raw.len() - 1
        && raw[1..].iter().all(|&b| b != 0)
    {
        &raw[1..]
    } else {
        let nul = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        &raw[..nul]
    };
    let s = std::str::from_utf8(slice).ok()?.trim();
    (!s.is_empty()).then(|| s.to_owned())
}

/// `track_id`'s first sample entry as (FourCC, payload).
fn sample_entry(moov: &[u8], track_id: u32) -> Option<(&[u8], &[u8])> {
    boxes(sample_entries(moov, track_id)?).next()
}

/// Colour description and HDR10 metadata from a visual sample entry's child boxes: `colr`
/// (`nclx`: primaries, transfer, matrix, full-range flag), `mdcv` (mastering display: G, B, R
/// primaries and white point in 0.00002 units, luminance in 0.0001 nits) and `clli`.
fn visual_colour(kids: &[u8], info: &mut StreamInfo) {
    let u16_at = |d: &[u8], at: usize| d.get(at..at + 2).map(|b| u16::from_be_bytes([b[0], b[1]]));
    let u32_at = |d: &[u8], at: usize| d.get(at..at + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    if let Some(colr) = child(kids, b"colr")
        && colr.get(..4) == Some(b"nclx")
        && let (Some(p), Some(t), Some(m), Some(&flags)) = (u16_at(colr, 4), u16_at(colr, 6), u16_at(colr, 8), colr.get(10))
    {
        let code = |v: u16| (v != 2 && v < 256).then_some(v as u8);
        info.primaries = info.primaries.or(code(p));
        info.transfer = info.transfer.or(code(t));
        info.color_matrix = info.color_matrix.or(code(m));
        info.full_range = info.full_range.or(Some(flags & 0x80 != 0));
    }
    if let Some(mdcv) = child(kids, b"mdcv")
        && mdcv.len() >= 24
    {
        let xy = |at: usize| (u16_at(mdcv, at).unwrap() as f32 * 0.00002, u16_at(mdcv, at + 2).unwrap() as f32 * 0.00002);
        let hdr = info.hdr.get_or_insert_default();
        let (g, b, r) = (xy(0), xy(4), xy(8));
        hdr.display_primaries = Some([r, g, b]);
        hdr.white_point = Some(xy(12));
        hdr.max_luminance = u32_at(mdcv, 16).map(|v| v as f32 * 0.0001);
        hdr.min_luminance = u32_at(mdcv, 20).map(|v| v as f32 * 0.0001);
    }
    if let Some(clli) = child(kids, b"clli")
        && let (Some(cll), Some(fall)) = (u16_at(clli, 0), u16_at(clli, 2))
    {
        let hdr = info.hdr.get_or_insert_default();
        (hdr.max_cll, hdr.max_fall) = (Some(cll), Some(fall));
    }
}

/// Codec and codec setup data of an ISO audio sample entry re_mp4 does not know: ALAC (the
/// 24-byte ALACSpecificConfig "magic cookie" from its `alac` child box), AC-3, E-AC-3, FLAC
/// (`dfLa` metadata blocks, prefixed with `fLaC` as in Matroska).
fn compressed_audio_entry(fourcc: &[u8], e: &[u8]) -> Option<(Codec, Option<Vec<u8>>)> {
    let kids = e.get(28..).unwrap_or_default();
    match fourcc {
        // `alac` box: version/flags, then the ALACSpecificConfig.
        b"alac" => Some((Codec::Alac, child(kids, b"alac").and_then(|c| c.get(4..)).map(<[u8]>::to_vec))),
        b"ac-3" => Some((Codec::Ac3, None)),
        b"ec-3" => Some((Codec::Eac3, None)),
        b"fLaC" => Some((
            Codec::Flac,
            child(kids, b"dfLa").and_then(|d| d.get(4..)).map(|blocks| [b"fLaC".as_slice(), blocks].concat()),
        )),
        _ => None,
    }
}

/// PCM format, channels and rate of a QuickTime/ISO sound sample entry, if it is PCM.
fn pcm_entry(fourcc: &[u8], e: &[u8]) -> Option<(PcmFormat, u16, u32)> {
    let u16_at = |at: usize| Some(u16::from_be_bytes(e.get(at..at + 2)?.try_into().ok()?));
    let u32_at = |at: usize| Some(u32::from_be_bytes(e.get(at..at + 4)?.try_into().ok()?));
    // SoundDescription: reserved(6) data_ref(2) version(2) revision(2) vendor(4) channels(2)
    // sample_size(2) compression_id(2) packet_size(2) sample_rate(16.16); v1 adds 16 bytes,
    // v2 replaces rate/channels with its own fields (QuickTime File Format, "Sound Sample Descriptions").
    let version = u16_at(8)?;
    let (mut channels, sample_size, mut rate) = (u16_at(16)?, u16_at(18)?, u32_at(24)? >> 16);
    let children = match version {
        0 => 28,
        1 => 44,
        2 => 64,
        _ => return None,
    };
    let kids = e.get(children..).unwrap_or_default();
    // QuickTime: big-endian unless `wave/enda` says otherwise (as Final Cut / ffmpeg write `in24`).
    let little = child(kids, b"wave").and_then(|w| child(w, b"enda")).and_then(|v| v.get(..2)).is_some_and(|v| v != [0, 0]);
    let format = match fourcc {
        b"sowt" => PcmFormat::int(sample_size.max(16), false, true),
        b"twos" => PcmFormat::int(sample_size.max(8), true, true),
        b"raw " => PcmFormat::int(8, false, false),
        b"in24" => PcmFormat::int(24, !little, true),
        b"in32" => PcmFormat::int(32, !little, true),
        b"fl32" => PcmFormat::float(32, !little),
        b"fl64" => PcmFormat::float(64, !little),
        b"lpcm" if version == 2 => {
            rate = f64::from_bits(u64::from_be_bytes(e.get(32..40)?.try_into().ok()?)) as u32;
            channels = u32_at(40)? as u16;
            let (bits, flags) = (u32_at(48)? as u16, u32_at(52)?);
            match flags & 1 != 0 {
                true => PcmFormat::float(bits, flags & 2 != 0),
                false => PcmFormat::int(bits, flags & 2 != 0, flags & 4 != 0 || bits > 8),
            }
        }
        // ISO/IEC 23003-5: `pcmC` = version/flags(4), format_flags (bit 0: little endian), sample size.
        b"ipcm" | b"fpcm" => {
            let pcmc = child(kids, b"pcmC")?;
            let (flags, bits) = (*pcmc.get(4)?, *pcmc.get(5)? as u16);
            match fourcc == b"fpcm" {
                true => PcmFormat::float(bits, flags & 1 == 0),
                false => PcmFormat::int(bits, flags & 1 == 0, true),
            }
        }
        _ => return None,
    };
    let supported = if format.float { matches!(format.bits, 32 | 64) } else { matches!(format.bits, 8 | 16 | 24 | 32) };
    (supported && channels > 0 && rate > 0).then_some((format, channels, rate))
}

/// The FourCC of `track_id`'s first sample entry (e.g. `apch`).
fn sample_entry_fourcc(moov: &[u8], track_id: u32) -> Option<[u8; 4]> {
    let (kind, _) = boxes(sample_entries(moov, track_id)?).next()?;
    kind.try_into().ok()
}

/// The `esds` box of `track_id`'s `mp4a` sample entry.
fn mp4a_esds(moov: &[u8], track_id: u32) -> Option<&[u8]> {
    let mp4a = child(sample_entries(moov, track_id)?, b"mp4a")?;
    // AudioSampleEntry: 28 bytes of fields before its child boxes.
    child(mp4a.get(28..)?, b"esds")
}

/// The raw AudioSpecificConfig of `track_id`'s `mp4a` sample entry.
fn raw_audio_specific_config(moov: &[u8], track_id: u32) -> Option<Vec<u8>> {
    let mp4a = child(sample_entries(moov, track_id)?, b"mp4a")?;
    // AudioSampleEntry: 28 bytes of fields before its child boxes.
    parse_esds_asc(child(mp4a.get(28..)?, b"esds")?)
}

/// The DecSpecificInfo (AudioSpecificConfig) bytes inside an `esds` payload (ISO 14496-1).
/// The earliest composition (presentation) time among a track's samples, in media ticks, from its
/// `stts` (sample_count, delta) and `ctts` (sample_count, offset) tables. re_mp4 shifts every
/// timestamp by this; an edit list's `media_time` beyond it is a skip re_mp4 does not apply.
fn min_composition(stts: &[(u32, u32)], ctts: &[(u32, i32)]) -> i64 {
    let offsets = ctts.iter().flat_map(|&(n, o)| std::iter::repeat_n(o as i64, n as usize));
    let mut dts = 0i64;
    let decode_times = stts.iter().flat_map(|&(n, d)| std::iter::repeat_n(d as i64, n as usize)).map(move |d| {
        let t = dts;
        dts += d;
        t
    });
    let mut offsets = offsets.chain(std::iter::repeat(0));
    decode_times.map(|t| t + offsets.next().unwrap()).min().unwrap_or(0)
}

/// The media time the presentation starts at: the first edit-list entry that is not an "empty
/// edit" (media_time −1, stored as u32::MAX in version 0 or u64::MAX in version 1). `None` for 0
/// or no such entry.
fn leading_skip(media_times: impl IntoIterator<Item = u64>) -> Option<u64> {
    media_times.into_iter().find(|&t| t != u32::MAX as u64 && t != u64::MAX).filter(|&t| t > 0)
}

/// How long a track's leading empty edits (`media_time` -1) last. Their durations are in the
/// movie's timescale, not the track's.
fn leading_empty_edits(edits: impl IntoIterator<Item = (u64, u64)>, movie_timescale: u32) -> Duration {
    let empty: u64 = edits
        .into_iter()
        .take_while(|&(_, media_time)| media_time == u32::MAX as u64 || media_time == u64::MAX)
        .map(|(duration, _)| duration)
        .sum();
    ticks(empty as i64, movie_timescale.max(1) as u64)
}

fn parse_esds_asc(esds: &[u8]) -> Option<Vec<u8>> {
    parse_esds(esds)?.1
}

/// The esds DecoderConfigDescriptor's objectTypeIndication (0x40 AAC, 0x6B/0x69 MP3, …) and the
/// DecoderSpecificInfo (AudioSpecificConfig for AAC), if present.
pub(crate) fn parse_esds(esds: &[u8]) -> Option<(u8, Option<Vec<u8>>)> {
    /// Tag and expandable length (1–4 bytes, high bit = more) at `pos`; returns (tag, len, body start).
    fn descriptor(d: &[u8], pos: usize) -> Option<(u8, usize, usize)> {
        let tag = *d.get(pos)?;
        let mut len = 0usize;
        let mut i = pos + 1;
        for _ in 0..4 {
            let b = *d.get(i)?;
            i += 1;
            len = (len << 7) | (b & 0x7F) as usize;
            if b & 0x80 == 0 {
                break;
            }
        }
        d.get(i..i + len)?;
        Some((tag, len, i))
    }
    let (tag, _, mut pos) = descriptor(esds, 4)?; // after version/flags
    if tag != 0x03 {
        return None;
    }
    let flags = *esds.get(pos + 2)?;
    pos += 3; // ES_ID + flags
    if flags & 0x80 != 0 {
        pos += 2; // dependsOn_ES_ID
    }
    if flags & 0x40 != 0 {
        pos += 1 + *esds.get(pos)? as usize; // URL
    }
    if flags & 0x20 != 0 {
        pos += 2; // OCR_ES_Id
    }
    let (tag, _, pos) = descriptor(esds, pos)?;
    if tag != 0x04 {
        return None;
    }
    let object_type = *esds.get(pos)?;
    let specific = descriptor(esds, pos + 13) // after the fixed DecoderConfig fields
        .filter(|(tag, _, _)| *tag == 0x05)
        .map(|(_, len, start)| esds[start..start + len].to_vec());
    Some((object_type, specific))
}

/// Rebuilds the 2-byte AAC AudioSpecificConfig (object type, frequency index, channel config).
fn audio_specific_config(profile: u8, freq_index: u8, chan_conf: u8) -> Vec<u8> {
    let v = ((profile as u16 & 0x1F) << 11) | ((freq_index as u16 & 0x0F) << 7) | ((chan_conf as u16 & 0x0F) << 3);
    v.to_be_bytes().to_vec()
}

fn ticks_ns(t: i64, timescale: u64) -> u64 {
    (t.max(0) as u128 * 1_000_000_000 / timescale as u128) as u64
}

fn ticks(t: i64, timescale: u64) -> Duration {
    Duration::from_nanos(ticks_ns(t, timescale))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::FileSource;
    use std::io::{self, Read, Seek, SeekFrom};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// A source seen as non-local, counting backward seeks: over HTTP each one is a reconnect.
    struct Counting {
        src: FileSource,
        path: &'static str,
        pos: u64,
        backward: Arc<AtomicUsize>,
    }

    impl Counting {
        fn open(path: &'static str) -> Self {
            let src = FileSource::open(path).unwrap();
            Counting { src, path, pos: 0, backward: Arc::default() }
        }
    }

    impl Read for Counting {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.src.read(buf)?;
            self.pos += n as u64;
            Ok(n)
        }
    }

    impl Seek for Counting {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            let new = self.src.seek(pos)?;
            if new < self.pos {
                self.backward.fetch_add(1, Ordering::Relaxed);
            }
            self.pos = new;
            Ok(new)
        }
    }

    impl MediaSource for Counting {
        fn byte_len(&self) -> Option<u64> {
            self.src.byte_len()
        }
        fn is_seekable(&self) -> bool {
            true
        }
        fn is_live(&self) -> bool {
            false
        }
        fn description(&self) -> String {
            "counting".into()
        }
        fn reopen(&self) -> Option<Box<dyn MediaSource>> {
            let mut other = Counting::open(self.path);
            other.backward = self.backward.clone();
            Some(Box::new(other))
        }
    }

    fn all_packets(d: &mut Mp4Demuxer) -> Vec<(u32, Duration, Vec<u8>)> {
        std::iter::from_fn(|| d.next_packet().unwrap()).map(|p| (p.stream, p.pts, p.data)).collect()
    }

    fn sample(stream: u32, offset: u64, size: u64) -> SampleRef {
        SampleRef { stream, offset, size, pts: Duration::ZERO, dts_ns: 0, duration_ns: 0, keyframe: false }
    }

    #[test]
    fn merged_samples_keep_sub_millisecond_durations() {
        let mut frames = [sample(1, 0, 4), sample(1, 4, 4), sample(1, 8, 4)];
        for frame in &mut frames {
            frame.duration_ns = ticks_ns(1, 48000);
        }
        let packets = merge_contiguous(frames.into_iter(), 8);
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].duration_ns, 41_666);
        assert_eq!(packets[1].duration_ns, 20_833);
    }

    #[test]
    fn zero_length_subtitle_samples_do_not_extend_to_the_next_timestamp() {
        let source = FileSource::open("tests/fixtures/text_tracks.mp4").unwrap();
        let mut d = Mp4Demuxer::open(Box::new(source)).unwrap();
        let first = d.samples.iter_mut().find(|s| s.stream == 42).unwrap();
        first.duration_ns = 0;
        let track = crate::subtitle::extract_track(&mut d, 42).unwrap().unwrap();
        assert!(track.track.cues().is_empty());
    }

    #[test]
    fn read_span_measures_how_far_apart_tracks_are_stored() {
        // Fine interleaving: audio (8 bytes) right after each video sample.
        let fine = [sample(1, 0, 100), sample(1, 108, 100), sample(2, 100, 8), sample(2, 208, 8)];
        assert_eq!(read_span(fine.iter()), (108, 8));
        // Phone-style chunks: 3 video samples, then the audio stored for the same time.
        let chunks = [sample(1, 0, 1000), sample(2, 3000, 10), sample(1, 1000, 1000), sample(1, 2000, 1000)];
        assert_eq!(read_span(chunks.iter()), (2010, 2000));
        // One track's samples alone are read in order.
        assert_eq!(read_span(chunks.iter().filter(|s| s.stream == 1)), (0, 0));
        assert_eq!(read_span([].iter()), (0, 0));
    }

    #[test]
    fn tracks_stored_far_apart_get_a_reader_each() {
        // A shared window of 0 bytes is never enough: each track gets its own reader, and the
        // packets are the same as reading the file directly.
        let path = "tests/fixtures/av1_aac.mp4";
        let expected = all_packets(&mut Mp4Demuxer::open(Box::new(FileSource::open(path).unwrap())).unwrap());
        let src = Counting::open(path);
        let backward = src.backward.clone();
        let mut d = Mp4Demuxer::open_with(Box::new(src), 0).unwrap();
        assert_eq!(d.readers.len(), 2);
        assert!(d.readers.iter().all(|r| r.stream.is_some()));
        let at_open = backward.load(Ordering::Relaxed);
        assert_eq!(all_packets(&mut d), expected);
        // Apart from each reader positioning itself once, every track reads forward.
        assert!(backward.load(Ordering::Relaxed) - at_open <= d.readers.len(), "a track read backwards");
    }

    #[test]
    fn index_is_parsed_from_memory() {
        // After the index is read, the file is not walked again from the start.
        let src = Counting::open("tests/fixtures/h264_aac.mp4");
        let backward = src.backward.clone();
        let d = Mp4Demuxer::open(Box::new(src)).unwrap();
        assert_eq!(backward.load(Ordering::Relaxed), 0);
        assert_eq!(d.readers.len(), 1);
        assert!(d.samples.len() > 10);
    }

    #[test]
    fn reading_interleaved_audio_and_video_does_not_seek_backwards() {
        // Interleaved storage: decode order jumps back in the file for most packets. Without a
        // read window each jump is a new HTTP connection (see issue #1).
        let src = Counting::open("tests/fixtures/av1_aac.mp4");
        let backward = src.backward.clone();
        let mut d = Mp4Demuxer::open(Box::new(src)).unwrap();
        let jumps = d.samples.windows(2).filter(|w| w[1].offset < w[0].offset).count();
        assert!(jumps > 10, "fixture should be interleaved, found {jumps} backward jumps");
        // The first packet positions the window (after the index, wherever that was).
        d.next_packet().unwrap();
        let at_open = backward.load(Ordering::Relaxed);
        let mut packets = 1;
        while d.next_packet().unwrap().is_some() {
            packets += 1;
        }
        assert!(packets > 20, "{packets} packets");
        assert_eq!(backward.load(Ordering::Relaxed), at_open, "every sample should come from the window");
    }

    #[test]
    fn min_composition_is_the_earliest_presented_sample() {
        // No ctts: presentation = decode order, first sample at 0.
        assert_eq!(min_composition(&[(10, 512)], &[]), 0);
        // B-frames (offsets 1024, 2048, 512, ...): earliest presentation is sample 0 at 1024.
        assert_eq!(min_composition(&[(4, 512)], &[(1, 1024), (1, 2048), (1, 512), (1, 1024)]), 1024);
        assert_eq!(min_composition(&[], &[]), 0, "no samples");
    }

    #[test]
    fn leading_skip_ignores_empty_edits() {
        assert_eq!(leading_skip([1024]), Some(1024));
        assert_eq!(leading_skip([u32::MAX as u64, 2048]), Some(2048), "empty edit (v0) then the media");
        assert_eq!(leading_skip([u64::MAX, 7106]), Some(7106), "empty edit (v1)");
        assert_eq!(leading_skip([0]), None);
        assert_eq!(leading_skip([u32::MAX as u64]), None);
        assert_eq!(leading_skip(Vec::<u64>::new()), None);
    }

    #[test]
    fn aac_tracks_report_their_edit_list_skip_as_codec_delay() {
        // ffmpeg writes elst media_time 1024 (AAC-LC priming) for its AAC tracks.
        let d = Mp4Demuxer::open(Box::new(FileSource::open("tests/fixtures/h264_aac.mp4").unwrap())).unwrap();
        let audio = d.streams().iter().find(|s| s.kind == StreamKind::Audio).unwrap();
        assert_eq!(audio.codec_delay, ticks(1024, 44_100), "same rounding as every MP4 timestamp");
        let video = d.streams().iter().find(|s| s.kind == StreamKind::Video).unwrap();
        assert_eq!(video.codec_delay, Duration::ZERO, "video is unchanged");
    }

    #[test]
    fn an_empty_edit_delays_its_track() {
        // Screen recorders start the audio late with an empty edit: nothing plays on that track
        // until the edit ends. `delayed_audio.mp4`: 5382656 ticks of its 11289600 Hz movie clock.
        let mut d = Mp4Demuxer::open(Box::new(FileSource::open("tests/fixtures/delayed_audio.mp4").unwrap())).unwrap();
        let audio = d.streams().iter().find(|s| s.kind == StreamKind::Audio).unwrap().id;
        let (mut first_audio, mut first_video) = (None, None);
        while let Some(p) = d.next_packet().unwrap() {
            let first = if p.stream == audio { &mut first_audio } else { &mut first_video };
            first.get_or_insert(p.pts);
        }
        assert_eq!(first_video, Some(Duration::ZERO), "the video has no edit");
        assert_eq!(first_audio, Some(ticks(5_382_656, 11_289_600)));
    }

    #[test]
    fn seek_to_the_start_keeps_audio_stored_before_the_keyframe() {
        // Audio is track 1, video track 2: at dts 0 the audio packet sorts before the keyframe.
        let mut d = Mp4Demuxer::open(Box::new(FileSource::open("tests/fixtures/audio_first.mp4").unwrap())).unwrap();
        let audio = d.streams().iter().find(|s| s.kind == StreamKind::Audio).unwrap().id;
        let first_audio = |d: &mut Mp4Demuxer| loop {
            let p = d.next_packet().unwrap().unwrap();
            if p.stream == audio {
                break p.pts;
            }
        };
        assert_eq!(first_audio(&mut d), Duration::ZERO);
        for _ in 0..20 {
            d.next_packet().unwrap();
        }
        let landed = d.seek(Duration::ZERO).unwrap();
        assert_eq!(landed, Duration::ZERO, "lands on the keyframe");
        assert_eq!(first_audio(&mut d), Duration::ZERO, "the first audio packet (the padding) survives the seek");
    }

    #[test]
    fn a_huge_box_size_in_moov_is_not_followed() {
        // A 64-bit size of u64::MAX on moov's first child: no overflow, no panic.
        let moov = [&[0, 0, 0, 1][..], b"trak", &[0xFF; 8]].concat();
        assert_eq!(udta_offset(&moov), None);
        let mut ok = [&[0, 0, 0, 16][..], b"trak", &[0; 8]].concat();
        ok.extend([0, 0, 0, 8]);
        ok.extend(b"udta");
        assert_eq!(udta_offset(&ok), Some(16));
    }

    fn open() -> Mp4Demuxer {
        Mp4Demuxer::open(Box::new(FileSource::open("tests/fixtures/av1.mp4").unwrap())).unwrap()
    }

    #[test]
    fn reads_stream_info_and_packets() {
        let mut d = open();
        let s = &d.streams()[0];
        assert_eq!((s.kind, s.codec.clone(), s.width, s.height), (StreamKind::Video, Codec::Av1, 320, 240));
        let mut n = 0;
        let mut first = None;
        while let Some(p) = d.next_packet().unwrap() {
            first.get_or_insert(p.keyframe);
            n += 1;
        }
        assert_eq!(n, 60);
        assert_eq!(first, Some(true));
    }

    #[test]
    fn quicktime_prores_track_is_video() {
        for name in ["prores_hq.mov", "prores_4444.mov"] {
            let src = Box::new(FileSource::open(format!("tests/fixtures/{name}")).unwrap());
            let mut d = Mp4Demuxer::open(src).unwrap();
            let s = &d.streams()[0];
            assert_eq!((s.kind, &s.codec, s.width, s.height), (StreamKind::Video, &Codec::ProRes, 192, 128), "{name}");
            let p = d.next_packet().unwrap().unwrap();
            assert_eq!(&p.data[4..8], b"icpf", "{name}: packets are whole ProRes frames");
        }
    }

    #[test]
    fn mp3_in_mp4_is_not_aac() {
        // MP3 in MP4 also uses the `mp4a` sample entry; the esds object type (0x6B) says MP3.
        let d = Mp4Demuxer::open(Box::new(FileSource::open("tests/fixtures/mp3.mp4").unwrap())).unwrap();
        let s = &d.streams()[0];
        assert_eq!((s.kind, &s.codec, s.sample_rate, s.channels), (StreamKind::Audio, &Codec::Mp3, 48_000, 2));
    }

    #[test]
    fn alac_track_carries_its_magic_cookie() {
        let d = Mp4Demuxer::open(Box::new(FileSource::open("tests/fixtures/alac.m4a").unwrap())).unwrap();
        let s = &d.streams()[0];
        assert_eq!((s.kind, &s.codec, s.sample_rate, s.channels), (StreamKind::Audio, &Codec::Alac, 48_000, 2));
        // ALACSpecificConfig: 24 bytes, big-endian frame length 4096 first.
        let cookie = s.extradata.as_deref().expect("magic cookie");
        assert_eq!(cookie.len(), 24);
        assert_eq!(u32::from_be_bytes(cookie[..4].try_into().unwrap()), 4096);
    }

    #[test]
    fn reads_aac_audio_track() {
        let d = Mp4Demuxer::open(Box::new(FileSource::open("tests/fixtures/aac_only.m4a").unwrap())).unwrap();
        let a = d.streams().iter().find(|s| s.kind == StreamKind::Audio).unwrap();
        assert_eq!(a.codec, Codec::Aac);
        assert_eq!((a.sample_rate, a.channels), (44_100, 1));
        // The file's own AudioSpecificConfig: AAC-LC, 44.1 kHz, mono, plus the explicit
        // "no SBR" extension (0x2B7 sync) that ffmpeg writes.
        assert_eq!(a.extradata.as_deref(), Some(&[0x12, 0x08, 0x56, 0xE5, 0x00][..]));
    }

    #[test]
    fn seek_lands_on_keyframe_at_or_before_target() {
        let mut d = open();
        let landed = d.seek(Duration::from_millis(1500)).unwrap();
        assert_eq!(landed, Duration::from_secs(1));
        let p = d.next_packet().unwrap().unwrap();
        assert!(p.keyframe);
        assert_eq!(p.pts, Duration::from_secs(1));
        assert_eq!(d.seek(Duration::from_millis(400)).unwrap(), Duration::ZERO);
    }

    #[test]
    fn packets_come_out_in_decode_order_even_if_stored_apart() {
        // All video stored before all audio in the file; reading must interleave by time,
        // or the audio clock starves while video back-pressure blocks demuxing.
        let s = |stream, offset, ms| SampleRef {
            stream,
            offset,
            size: 1,
            pts: Duration::from_millis(ms),
            dts_ns: ms * 1_000_000,
            duration_ns: 0,
            keyframe: true,
        };
        let ordered = interleave_by_time(vec![s(1, 0, 0), s(1, 10, 40), s(1, 20, 80), s(2, 100, 0), s(2, 110, 20), s(2, 120, 60)]);
        let order: Vec<_> = ordered.iter().map(|x| (x.stream, x.dts_ns / 1_000_000)).collect();
        assert_eq!(order, [(1, 0), (2, 0), (2, 20), (1, 40), (2, 60), (1, 80)]);
    }

    #[test]
    fn esds_parser_returns_the_raw_audio_specific_config() {
        // Real payload from aac_only.m4a (4-byte expandable lengths, as ffmpeg writes them).
        let real = [
            0, 0, 0, 0, 0x03, 0x80, 0x80, 0x80, 0x25, 0x00, 0x01, 0x00, 0x04, 0x80, 0x80, 0x80, 0x17, 0x40, 0x15, 0, 0, 0,
            0, 0, 0xFD, 0xCD, 0, 0, 0xFD, 0xCD, 0x05, 0x80, 0x80, 0x80, 0x05, 0x12, 0x08, 0x56, 0xE5, 0x00, 0x06, 0x80,
            0x80, 0x80, 0x01, 0x02,
        ];
        assert_eq!(parse_esds_asc(&real), Some(vec![0x12, 0x08, 0x56, 0xE5, 0x00]));
        // Explicit sample rate (frequency index 15 + 24-bit rate), 1-byte lengths, URL flag set.
        let asc = [0x17, 0x80, 0x5D, 0xC0, 0x08];
        let mut esds = vec![0, 0, 0, 0, 0x03, 0];
        let es = {
            let mut es = vec![0x00, 0x01, 0x40, 3, b'a', b'b', b'c']; // ES_ID, flags (URL), url
            es.extend([0x04, 13 + 2 + asc.len() as u8, 0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            es.extend([0x05, asc.len() as u8]);
            es.extend(asc);
            es
        };
        esds[5] = es.len() as u8;
        esds.extend(es);
        assert_eq!(parse_esds_asc(&esds), Some(asc.to_vec()));
        assert_eq!(parse_esds_asc(&[0, 0, 0, 0, 0x03, 0x05, 0x00]), None, "truncated");
    }
}

#[cfg(test)]
mod hdr_tests {
    use super::*;
    use crate::source::FileSource;

    #[test]
    fn colr_mdcv_and_clli() {
        let d = Mp4Demuxer::open(Box::new(FileSource::open("tests/fixtures/hdr_pq.mp4").unwrap())).unwrap();
        let s = d.streams().iter().find(|s| s.kind == StreamKind::Video).unwrap();
        assert_eq!((s.primaries, s.transfer, s.color_matrix, s.full_range), (Some(9), Some(16), Some(9), Some(false)));
        let hdr = s.hdr.expect("mdcv/clli");
        assert_eq!((hdr.max_cll, hdr.max_fall), (Some(1000), Some(400)));
        assert!((hdr.max_luminance.unwrap() - 1000.0).abs() < 0.5);
        assert!((hdr.min_luminance.unwrap() - 0.005).abs() < 0.001);
        let [r, g, b] = hdr.display_primaries.expect("primaries");
        assert!((r.0 - 0.68).abs() < 1e-3 && (g.1 - 0.69).abs() < 1e-3 && (b.0 - 0.15).abs() < 1e-3, "{r:?} {g:?} {b:?}");
    }
}
