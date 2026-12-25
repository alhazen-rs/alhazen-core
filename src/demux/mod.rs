//! Containers -> packets.

#[cfg(feature = "native")]
mod adts;
mod ebml;
#[cfg(feature = "native")]
mod flac;
mod matroska;
mod metadata;
#[cfg(feature = "native")]
mod mp3;
#[cfg(feature = "native")]
mod mp4;
pub(crate) mod mpeg_audio;
#[cfg(feature = "native")]
mod ogg;
#[cfg(feature = "native")]
mod ts;
pub(crate) mod tags;
#[cfg(feature = "native")]
mod wav;
#[cfg(feature = "native")]
pub(crate) mod window;

use std::io::SeekFrom;
use std::time::Duration;

#[cfg(feature = "native")]
pub use adts::AdtsDemuxer;
#[cfg(feature = "native")]
pub use flac::FlacDemuxer;
pub use matroska::MatroskaDemuxer;
pub use metadata::{Metadata, Picture};
#[cfg(feature = "native")]
pub(crate) use matroska::split_xiph_lacing;
#[cfg(feature = "native")]
pub use mp3::Mp3Demuxer;
#[cfg(feature = "native")]
pub use mp4::Mp4Demuxer;
#[cfg(all(feature = "native", test))]
pub(crate) use mp4::parse_esds as mp4_parse_esds;
#[cfg(feature = "native")]
pub use ogg::OggDemuxer;
#[cfg(feature = "native")]
pub use ts::{TsDemuxer, VideoParams};
#[cfg(feature = "hls")]
pub(crate) use ts::is_ts as ts_is_ts;
#[cfg(feature = "native")]
pub use wav::WavDemuxer;

use crate::Result;
use crate::source::MediaSource;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StreamKind {
    Video,
    Audio,
    Subtitle,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Codec {
    Av1,
    Vp8,
    Vp9,
    H264,
    Hevc,
    /// Apple ProRes (any 422/4444 profile).
    ProRes,
    Opus,
    Vorbis,
    Aac,
    Mp3,
    /// Dolby Digital.
    Ac3,
    /// Dolby Digital Plus.
    Eac3,
    Flac,
    /// Apple Lossless.
    Alac,
    /// Uncompressed PCM audio.
    Pcm(PcmFormat),
    /// SubRip / UTF-8 plain text subtitles (Matroska `S_TEXT/UTF8`, `S_TEXT/ASCII`).
    SubRip,
    /// WebVTT subtitles (Matroska `S_TEXT/WEBVTT`, MP4 `wvtt`).
    WebVtt,
    /// ASS / SSA subtitles (Matroska `S_TEXT/ASS`, `S_TEXT/SSA`).
    Ass,
    /// 3GPP / QuickTime Timed Text subtitles (MP4 `tx3g`, `text`).
    Tx3g,
    Other(String),
}

/// Layout of uncompressed PCM samples. `bits == 0` means "not stated yet" (Matroska carries the
/// depth in a separate element).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PcmFormat {
    pub bits: u16,
    pub float: bool,
    pub big_endian: bool,
    /// Integer samples only: two's complement (else offset binary, as 8-bit WAV/QuickTime `raw `).
    pub signed: bool,
}

impl PcmFormat {
    pub const fn int(bits: u16, big_endian: bool, signed: bool) -> Self {
        Self { bits, float: false, big_endian, signed }
    }
    pub const fn float(bits: u16, big_endian: bool) -> Self {
        Self { bits, float: true, big_endian, signed: true }
    }
}

impl Codec {
    /// Maps a Matroska `CodecID` (e.g. `V_AV1`).
    pub fn from_matroska_id(id: &str) -> Codec {
        match id {
            "V_AV1" => Codec::Av1,
            "V_VP8" => Codec::Vp8,
            "V_VP9" => Codec::Vp9,
            "V_MPEG4/ISO/AVC" => Codec::H264,
            "V_MPEGH/ISO/HEVC" => Codec::Hevc,
            "V_PRORES" => Codec::ProRes,
            "A_OPUS" => Codec::Opus,
            "A_VORBIS" => Codec::Vorbis,
            "A_MPEG/L3" => Codec::Mp3,
            "A_AC3" => Codec::Ac3,
            "A_EAC3" => Codec::Eac3,
            "A_FLAC" => Codec::Flac,
            "A_ALAC" => Codec::Alac,
            // Bit depth comes from the track's BitDepth element; Matroska 8-bit PCM is unsigned.
            "A_PCM/INT/LIT" => Codec::Pcm(PcmFormat::int(0, false, true)),
            "A_PCM/INT/BIG" => Codec::Pcm(PcmFormat::int(0, true, true)),
            "A_PCM/FLOAT/IEEE" => Codec::Pcm(PcmFormat::float(0, false)),
            "S_TEXT/UTF8" | "S_TEXT/ASCII" => Codec::SubRip,
            "S_TEXT/WEBVTT" => Codec::WebVtt,
            "S_TEXT/ASS" | "S_TEXT/SSA" => Codec::Ass,
            id if id.starts_with("A_AAC") => Codec::Aac,
            other => Codec::Other(other.to_owned()),
        }
    }

    /// Maps an RFC 6381 codec string as produced by MP4 parsers (e.g. `av01.0.00M.08`).
    pub fn from_mp4_codec_string(s: &str) -> Codec {
        let fourcc = s.split('.').next().unwrap_or(s);
        match fourcc {
            "av01" => Codec::Av1,
            "vp08" => Codec::Vp8,
            "vp09" => Codec::Vp9,
            "avc1" | "avc3" => Codec::H264,
            "hvc1" | "hev1" => Codec::Hevc,
            "apco" | "apcs" | "apcn" | "apch" | "ap4h" | "ap4x" => Codec::ProRes,
            "Opus" | "opus" => Codec::Opus,
            "mp4a" => Codec::Aac,
            "ac-3" => Codec::Ac3,
            "ec-3" => Codec::Eac3,
            "fLaC" => Codec::Flac,
            "alac" => Codec::Alac,
            "tx3g" | "text" => Codec::Tx3g,
            "wvtt" => Codec::WebVtt,
            _ => Codec::Other(s.to_owned()),
        }
    }
}

impl std::fmt::Display for Codec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Codec::Other(s) => f.write_str(s),
            Codec::Pcm(p) => {
                let kind = if p.float { "f" } else if p.signed { "s" } else { "u" };
                write!(f, "PCM {kind}{}{}", p.bits, if p.big_endian { "be" } else { "le" })
            }
            known => write!(f, "{known:?}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct StreamInfo {
    /// Container-level track id; matches `Packet::stream`.
    pub id: u32,
    pub kind: StreamKind,
    pub codec: Codec,
    /// Video only.
    pub width: u32,
    pub height: u32,
    pub duration: Option<Duration>,
    /// Codec-specific setup data (Matroska CodecPrivate / MP4 sample entry config).
    pub extradata: Option<Vec<u8>>,
    /// Container "default track" flag (true when the container has no such flag).
    pub default: bool,
    /// Container "forced track" flag (e.g. forced subtitles for foreign dialogue).
    pub forced: bool,
    /// ISO 639 / BCP-47 language tag as signalled by the container, when present.
    pub language: Option<String>,
    /// Human-readable track title/name as signalled by the container, when present.
    pub name: Option<String>,
    /// Audio only: samples per second and channel count (0 when unknown).
    pub sample_rate: u32,
    pub channels: u16,
    /// Audio only: decoder delay to discard at the start (Matroska CodecDelay).
    pub codec_delay: Duration,
    /// Audio only: how much earlier decoding must start for a seek to be clean (SeekPreRoll).
    pub seek_preroll: Duration,
    /// Audio only: the exact presentation length, when the file states it (MP3 LAME tag, Ogg final
    /// granule). Decoders drop samples presented at or after it (encoder end padding).
    pub end_trim: Option<Duration>,
    /// Video only: colour matrix as signalled by the container (ITU-T H.273 MatrixCoefficients:
    /// 1 BT.709, 5/6 BT.601, 9/10 BT.2020), when present.
    pub color_matrix: Option<u8>,
    /// Video only: whether samples use the full range (container-signalled), when present.
    pub full_range: Option<bool>,
    /// Video only: colour primaries (H.273 ColourPrimaries: 1 BT.709, 9 BT.2020), when signalled.
    pub primaries: Option<u8>,
    /// Video only: transfer function (H.273 TransferCharacteristics: 16 PQ, 18 HLG), when signalled.
    pub transfer: Option<u8>,
    /// Video only: HDR10 mastering display and content light levels, when signalled.
    pub hdr: Option<crate::color::HdrMetadata>,
}

impl StreamInfo {
    /// A stream with every optional field empty.
    pub fn new(id: u32, kind: StreamKind, codec: Codec) -> Self {
        Self {
            id,
            kind,
            codec,
            width: 0,
            height: 0,
            duration: None,
            extradata: None,
            default: true,
            forced: false,
            language: None,
            name: None,
            sample_rate: 0,
            channels: 0,
            codec_delay: Duration::ZERO,
            seek_preroll: Duration::ZERO,
            end_trim: None,
            color_matrix: None,
            full_range: None,
            primaries: None,
            transfer: None,
            hdr: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Packet {
    pub stream: u32,
    pub pts: Duration,
    /// Presentation duration of this packet, when the container states it (e.g. subtitle cues).
    pub duration: Option<Duration>,
    pub keyframe: bool,
    pub data: Vec<u8>,
    /// Set by the pipeline, not the demuxer: the seek generation this packet belongs to.
    pub generation: u64,
}

/// One step of a filtered read. A skipped block is progress, even on a sparse stream.
pub enum PacketStep {
    Packet(Packet),
    Skipped,
    End,
}

pub trait Demuxer: Send {
    fn streams(&self) -> &[StreamInfo];
    /// `Ok(None)` at end of stream.
    fn next_packet(&mut self) -> Result<Option<Packet>>;
    /// Consumes packets up to and including the next packet with this stream ID.
    /// Indexed demuxers can skip unrelated payloads without reading them.
    fn next_packet_for(&mut self, stream: u32) -> Result<Option<Packet>> {
        self.next_packet_matching(&|id| id == stream)
    }
    /// Like [`Self::next_packet_for`] for a set of streams. The predicate must be stable:
    /// it can be called on a block header before the payload is read, or on each laced frame.
    fn next_packet_matching(&mut self, accepts: &dyn Fn(u32) -> bool) -> Result<Option<Packet>> {
        loop {
            match self.scan_packet(accepts)? {
                PacketStep::Packet(packet) => return Ok(Some(packet)),
                PacketStep::Skipped => continue,
                PacketStep::End => return Ok(None),
            }
        }
    }
    /// Advance one unit without searching indefinitely for a matching stream. By default
    /// this reads one packet. Containers may skip a sample or a whole block by its header.
    fn scan_packet(&mut self, accepts: &dyn Fn(u32) -> bool) -> Result<PacketStep> {
        Ok(match self.next_packet()? {
            Some(p) if accepts(p.stream) => PacketStep::Packet(p),
            Some(_) => PacketStep::Skipped,
            None => PacketStep::End,
        })
    }
    /// Repositions so the next video packet is a keyframe at or before `target`.
    /// Returns that keyframe's timestamp (or the closest position reached).
    fn seek(&mut self, target: Duration) -> Result<Duration>;
    /// Tags and cover art, when the file has any.
    fn metadata(&self) -> Option<&Metadata> {
        None
    }
    /// A stream whose format changed (an HLS variant switch or discontinuity: new codec, size or
    /// setup data), checked after every packet. The packet just returned and the ones after it
    /// are in the new format; the player reopens that stream's decoder.
    fn take_stream_update(&mut self) -> Option<StreamInfo> {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContainerFormat {
    Matroska,
    Mp4,
    /// MPEG audio Layer III frames (optionally after ID3v2 tags).
    Mp3,
    /// AAC in ADTS frames (`.aac`).
    Adts,
    /// Native FLAC (`fLaC`).
    Flac,
    /// RIFF/WAVE.
    Wav,
    /// Ogg (Vorbis, Opus or FLAC).
    Ogg,
    /// MPEG transport stream (`.ts`, `.m2ts`).
    MpegTs,
}

/// Bytes searched for MPEG/ADTS frames after any ID3v2 tags.
const PROBE_WINDOW: usize = 64 * 1024;

/// Detects the container from its content (never the file name), then rewinds.
pub fn probe(src: &mut dyn MediaSource) -> Result<Option<ContainerFormat>> {
    let found = probe_content(src);
    src.seek(SeekFrom::Start(0))?;
    found
}

fn probe_content(src: &mut dyn MediaSource) -> Result<Option<ContainerFormat>> {
    let head = read_at(src, 0, 12)?;
    if head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Ok(Some(ContainerFormat::Matroska));
    }
    #[cfg(feature = "native")]
    if ts::is_ts(&read_at(src, 0, 4 + 3 * 192)?) {
        return Ok(Some(ContainerFormat::MpegTs));
    }
    // QuickTime files may start with `wide`/`mdat`/`free` before `moov`.
    if head.len() >= 8 && matches!(&head[4..8], b"ftyp" | b"moov" | b"styp" | b"wide" | b"mdat" | b"free") {
        return Ok(Some(ContainerFormat::Mp4));
    }
    // Audio files, possibly after ID3v2 tags (skipped by their declared size; some tools prefix
    // even FLAC and WAV files with one).
    let mut start = 0u64;
    for _ in 0..4 {
        match tags::id3::id3v2_len(&read_at(src, start, 10)?) {
            Some(len) => start += len,
            None => break,
        }
    }
    let head = if start == 0 { head } else { read_at(src, start, 12)? };
    if head.starts_with(b"fLaC") {
        return Ok(Some(ContainerFormat::Flac));
    }
    if head.len() >= 12 && head.starts_with(b"RIFF") && &head[8..12] == b"WAVE" {
        return Ok(Some(ContainerFormat::Wav));
    }
    if head.starts_with(b"OggS") && start == 0 {
        return Ok(Some(ContainerFormat::Ogg));
    }
    // MPEG audio or ADTS.
    let window = read_at(src, start, PROBE_WINDOW)?;
    let mp3 = mpeg_audio::find_chain::<mpeg_audio::MpegHeader>(&window, 3, None).map(|(i, _)| i);
    let adts = mpeg_audio::find_chain::<mpeg_audio::AdtsHeader>(&window, 3, None).map(|(i, _)| i);
    Ok(match (mp3, adts) {
        (Some(m), Some(a)) if a < m => Some(ContainerFormat::Adts),
        (Some(_), _) => Some(ContainerFormat::Mp3),
        (None, Some(_)) => Some(ContainerFormat::Adts),
        (None, None) => None,
    })
}

/// Up to `len` bytes at `pos`.
fn read_at(src: &mut dyn MediaSource, pos: u64, len: usize) -> Result<Vec<u8>> {
    src.seek(SeekFrom::Start(pos))?;
    let mut buf = vec![0u8; len];
    let mut filled = 0;
    while filled < len {
        let n = src.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::FileSource;

    fn probe_path(p: &str) -> Option<ContainerFormat> {
        let mut src = FileSource::open(p).unwrap();
        probe(&mut src).unwrap()
    }

    #[test]
    fn probes_by_magic_bytes() {
        assert_eq!(probe_path("tests/fixtures/av1.webm"), Some(ContainerFormat::Matroska));
        assert_eq!(probe_path("tests/fixtures/av1.mp4"), Some(ContainerFormat::Mp4));
        assert_eq!(probe_path("tests/fixtures/prores_hq.mov"), Some(ContainerFormat::Mp4));
        assert_eq!(probe_path("tests/fixtures/not_video.bin"), None);
    }

    #[test]
    fn maps_codec_ids() {
        assert_eq!(Codec::from_matroska_id("V_AV1"), Codec::Av1);
        assert_eq!(Codec::from_matroska_id("A_AAC/MPEG4/LC"), Codec::Aac);
        assert_eq!(Codec::from_mp4_codec_string("av01.0.00M.08"), Codec::Av1);
        assert_eq!(Codec::from_mp4_codec_string("avc1.64001f"), Codec::H264);
        assert_eq!(Codec::from_mp4_codec_string("xyz1"), Codec::Other("xyz1".into()));
        assert_eq!(Codec::from_matroska_id("V_PRORES"), Codec::ProRes);
        assert_eq!(Codec::from_matroska_id("A_MPEG/L3"), Codec::Mp3);
        assert_eq!(Codec::from_matroska_id("A_AC3"), Codec::Ac3);
        assert_eq!(Codec::from_matroska_id("A_EAC3"), Codec::Eac3);
        assert_eq!(Codec::from_matroska_id("A_FLAC"), Codec::Flac);
        assert_eq!(Codec::from_matroska_id("A_ALAC"), Codec::Alac);
        assert_eq!(Codec::from_mp4_codec_string("ac-3"), Codec::Ac3);
        assert_eq!(Codec::from_mp4_codec_string("ec-3"), Codec::Eac3);
        assert_eq!(Codec::from_mp4_codec_string("fLaC"), Codec::Flac);
        assert_eq!(Codec::from_mp4_codec_string("alac"), Codec::Alac);
        assert_eq!(Codec::from_mp4_codec_string("ap4h"), Codec::ProRes);
        assert_eq!(Codec::Vp9.to_string(), "Vp9");
    }
}
