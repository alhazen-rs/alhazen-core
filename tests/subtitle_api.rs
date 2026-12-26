//! Keep 0.9.2 demuxer clients source-compatible when adding subtitle support.

use std::time::Duration;
use alhazen_core::Result;
use alhazen_core::demux::{Codec, Demuxer, Packet, StreamInfo, StreamKind};

struct Reader(StreamInfo);

impl Demuxer for Reader {
    fn streams(&self) -> &[StreamInfo] {
        std::slice::from_ref(&self.0)
    }

    fn next_packet(&mut self) -> Result<Option<Packet>> {
        Ok(Some(Packet {
            stream: self.0.id, pts: Duration::ZERO, keyframe: true, data: vec![1], generation: 0,
        }))
    }

    fn seek(&mut self, target: Duration) -> Result<Duration> {
        Ok(target)
    }
}

#[test]
fn existing_demuxers_keep_their_struct_literals_and_exhaustive_matches() {
    let mut reader = Reader(StreamInfo {
        id: 7, kind: StreamKind::Audio, codec: Codec::Opus, width: 0, height: 0,
        duration: None, extradata: None, default: true, sample_rate: 48000, channels: 2,
        codec_delay: Duration::ZERO, seek_preroll: Duration::ZERO, end_trim: None,
        color_matrix: None, full_range: None, primaries: None, transfer: None, hdr: None,
    });
    let reader: &mut dyn Demuxer = &mut reader;
    let stream = &reader.streams()[0];
    let audio = match stream.kind {
        StreamKind::Audio => true,
        StreamKind::Video | StreamKind::Other => false,
    };
    let audio_codec = match stream.codec {
        Codec::Opus | Codec::Aac | Codec::Mp3 | Codec::Flac | Codec::Alac | Codec::Pcm(_)
        | Codec::Ac3 | Codec::Eac3 | Codec::Vorbis => true,
        Codec::Av1 | Codec::Vp8 | Codec::Vp9 | Codec::H264 | Codec::Hevc | Codec::ProRes | Codec::Other(_) => false,
    };
    assert!(audio && audio_codec);
    assert_eq!(reader.next_packet().unwrap().unwrap().stream, 7);
}

#[cfg(feature = "hls")]
#[test]
fn existing_hls_master_literals_still_compile() {
    use alhazen_core::hls::playlist::{MasterPlaylist, Rendition, VariantStream};

    let audio = Rendition {
        group: "main".into(), name: "mono".into(), language: None, uri: None,
        default: true, autoselect: true, channels: None,
    };
    let variant = VariantStream {
        uri: "https://example.invalid/main.m3u8".parse().unwrap(), bandwidth: 100000,
        average_bandwidth: None, codecs: Vec::new(), resolution: None, frame_rate: None,
        audio_group: Some(audio.group.clone()),
    };
    let master = MasterPlaylist { variants: vec![variant], audio: vec![audio] };
    assert_eq!(master.variants[0].audio_group.as_ref(), Some(&master.audio[0].group));
}

struct Captions {
    stream: StreamInfo,
    tracks: Vec<alhazen_core::subtitle::SubtitleTrackInfo>,
    cursor: u64,
}

impl Demuxer for Captions {
    fn streams(&self) -> &[StreamInfo] {
        std::slice::from_ref(&self.stream)
    }

    fn subtitle_tracks(&self) -> &[alhazen_core::subtitle::SubtitleTrackInfo] {
        &self.tracks
    }

    fn next_packet(&mut self) -> Result<Option<Packet>> {
        let data = match self.cursor {
            0 => b"Hello".to_vec(),
            1 => Vec::new(),
            _ => return Ok(None),
        };
        self.cursor += 1;
        Ok(Some(Packet {
            stream: self.stream.id, pts: Duration::from_secs(self.cursor), keyframe: true, data, generation: 0,
        }))
    }

    fn seek(&mut self, _: Duration) -> Result<Duration> {
        Err(alhazen_core::Error::Unsupported("read-only fixture"))
    }
}

#[test]
fn a_custom_demuxer_can_opt_in_without_implementing_filtered_reads() {
    use alhazen_core::subtitle::{SubtitleCodec, SubtitleTrackInfo, extract_track};

    let mut reader = Captions {
        stream: StreamInfo::new(7, StreamKind::Other, Codec::Other("S_TEXT/UTF8".into())),
        tracks: vec![SubtitleTrackInfo::new(7, SubtitleCodec::SubRip)],
        cursor: 0,
    };
    assert!(SubtitleTrackInfo::for_stream_index(&reader, 7).unwrap().is_none());
    let info = SubtitleTrackInfo::for_stream_index(&reader, 0).unwrap().unwrap();
    let id = info.id;
    assert_eq!(id, 7);
    assert_eq!(info.codec.to_string(), "SubRip");
    assert_eq!(SubtitleCodec::Other("S_UNKNOWN".into()).to_string(), "S_UNKNOWN");
    assert!(extract_track(&mut reader, 0).unwrap().is_none());
    assert_eq!(reader.cursor, 0);
    let track = extract_track(&mut reader, id).unwrap().unwrap().track;
    assert_eq!(track.cues().len(), 1);
    let cue = &track.cues()[0];
    assert_eq!(cue.text, "Hello");
    assert_eq!((cue.start, cue.end), (Duration::from_secs(1), Duration::from_secs(2)));
}

#[test]
fn inconsistent_subtitle_metadata_fails_before_the_first_read() {
    use alhazen_core::subtitle::{SubtitleCodec, SubtitleTrackInfo, extract_track, extract_tracks};

    let mut reader = Captions {
        stream: StreamInfo::new(7, StreamKind::Other, Codec::Other("S_TEXT/UTF8".into())),
        tracks: vec![SubtitleTrackInfo::new(9, SubtitleCodec::SubRip)],
        cursor: 0,
    };
    assert!(extract_tracks(&mut reader).is_err());
    assert!(extract_track(&mut reader, 9).is_err());
    reader.tracks[0].codec = SubtitleCodec::Ass;
    assert!(alhazen_core::subtitle::ass::Track::extract(&mut reader, 9).is_err());
    reader.tracks[0].codec = SubtitleCodec::Pgs;
    assert!(alhazen_core::subtitle::pgs::Track::extract(&mut reader, 9).is_err());
    reader.tracks[0].codec = SubtitleCodec::SubRip;
    reader.tracks[0].id = 7;
    reader.stream.kind = StreamKind::Audio;
    assert!(SubtitleTrackInfo::for_stream_index(&reader, 0).is_err());
    assert!(extract_track(&mut reader, 7).is_err());
    reader.stream.kind = StreamKind::Other;
    reader.tracks.push(SubtitleTrackInfo::new(7, SubtitleCodec::Pgs));
    assert!(SubtitleTrackInfo::for_stream_index(&reader, 0).is_err());
    assert!(extract_track(&mut reader, 7).is_err());
    assert_eq!(reader.cursor, 0);
}
