//! The `ffmpeg-cli` backend: decoding through the user's own `ffmpeg` program.
//!
//! The crate never links ffmpeg. It runs the `ffmpeg` binary it finds as a pure decoder: our
//! demuxers feed it packets as a Matroska stream on stdin, and it writes raw pictures or samples
//! to stdout. Which codecs work, whether hardware decoding is used, and the patent licensing of
//! that binary are properties of the user's ffmpeg installation, not of this crate.
//!
//! Supported versions: ffmpeg 4.0 or newer (older ones are rejected). CI tests ffmpeg 6–9 on
//! Linux, Windows and macOS; for 4.x–5.0 the arguments are adapted (`-vsync` instead of
//! `-fps_mode`) but not exercised by CI. Codecs are only claimed when `ffmpeg -decoders` lists a
//! decoder for them, so a minimal build simply claims less.

use std::path::PathBuf;

/// How the `ffmpeg-cli` backend finds and runs ffmpeg.
#[derive(Clone, Debug)]
pub struct FfmpegConfig {
    /// Register the backend at all.
    pub enabled: bool,
    /// The `ffmpeg` program. `None`: `$ALHAZEN_FFMPEG`, else `ffmpeg` on `PATH`, and on macOS
    /// also Homebrew's and MacPorts' install locations (apps launched from Finder don't get the
    /// shell's `PATH`).
    pub path: Option<PathBuf>,
    /// Pass `-hwaccel auto` so ffmpeg decodes on the GPU when it can.
    pub hwaccel: bool,
}

impl Default for FfmpegConfig {
    fn default() -> Self {
        Self { enabled: true, path: None, hwaccel: true }
    }
}

#[cfg(feature = "ffmpeg-cli")]
mod audio;
#[cfg(all(windows, feature = "ffmpeg-cli"))]
mod job;
#[cfg(feature = "ffmpeg-cli")]
pub mod locate;
#[cfg(feature = "ffmpeg-cli")]
pub mod mkv;
#[cfg(feature = "ffmpeg-cli")]
pub(crate) mod process;
#[cfg(feature = "ffmpeg-cli")]
mod video;

#[cfg(feature = "ffmpeg-cli")]
pub use audio::FfmpegAudioDecoder;
#[cfg(feature = "ffmpeg-cli")]
pub use backend::FfmpegCliBackend;
#[cfg(feature = "ffmpeg-cli")]
pub use video::FfmpegVideoDecoder;

#[cfg(feature = "ffmpeg-cli")]
mod backend {
    use std::sync::{Arc, Mutex};

    use super::FfmpegConfig;
    use super::locate::{FfmpegInfo, find};
    use crate::backend::Backend;
    use crate::decode::{AudioDecoder, VideoDecoder};
    use crate::demux::{Codec, ContainerFormat, Demuxer, StreamInfo, StreamKind};
    use crate::source::MediaSource;
    use crate::{Error, Result};

    /// Decodes through the user's `ffmpeg` program. Tried after the native decoders.
    pub struct FfmpegCliBackend {
        config: FfmpegConfig,
        /// The ffmpeg found; looked up again while there is none.
        info: Mutex<Option<Arc<FfmpegInfo>>>,
    }

    impl FfmpegCliBackend {
        pub fn new(config: FfmpegConfig) -> Self {
            Self { config, info: Mutex::new(None) }
        }

        /// The located ffmpeg, probed on first use (never on the open path of natively
        /// decodable media) and again later while none has been found.
        pub fn ffmpeg(&self) -> Option<Arc<FfmpegInfo>> {
            let mut info = self.info.lock().unwrap();
            if info.is_none() {
                *info = find(self.config.path.as_deref());
            }
            info.clone()
        }

        fn supports(&self, stream: &StreamInfo, kind: StreamKind) -> bool {
            stream.kind == kind
                && super::mkv::matroska_codec_id(stream).is_some()
                && self.ffmpeg().is_some_and(|f| f.has_decoder(decoder_names(&stream.codec)))
        }
    }

    impl Backend for FfmpegCliBackend {
        fn name(&self) -> &'static str {
            "ffmpeg-cli"
        }
        fn priority(&self) -> i32 {
            -10
        }
        fn supports_container(&self, _format: ContainerFormat) -> bool {
            false
        }
        fn open_demuxer(&self, _format: ContainerFormat, _src: Box<dyn MediaSource>) -> Result<Box<dyn Demuxer>> {
            Err(Error::Unsupported("ffmpeg-cli demuxing"))
        }
        fn supports_video(&self, stream: &StreamInfo) -> bool {
            self.supports(stream, StreamKind::Video)
        }
        fn open_video_decoder(&self, stream: &StreamInfo, _threads: usize, prefs: crate::output::OutputPrefs) -> Result<Box<dyn VideoDecoder>> {
            let info = self.ffmpeg().ok_or(Error::Unsupported("ffmpeg not found"))?;
            Ok(Box::new(super::FfmpegVideoDecoder::new(info, stream, self.config.hwaccel, prefs.ten_bit)?))
        }
        fn supports_audio(&self, stream: &StreamInfo) -> bool {
            self.supports(stream, StreamKind::Audio)
        }
        fn open_audio_decoder(&self, stream: &StreamInfo) -> Result<Box<dyn AudioDecoder>> {
            let info = self.ffmpeg().ok_or(Error::Unsupported("ffmpeg not found"))?;
            Ok(Box::new(super::FfmpegAudioDecoder::new(info, stream)?))
        }
    }

    /// ffmpeg decoder names that handle `codec` (any one suffices).
    pub fn decoder_names(codec: &Codec) -> &'static [&'static str] {
        match codec {
            Codec::Av1 => &["libdav1d", "av1", "libaom-av1"],
            Codec::Vp8 => &["vp8", "libvpx"],
            Codec::Vp9 => &["vp9", "libvpx-vp9"],
            Codec::H264 => &["h264"],
            Codec::Hevc => &["hevc"],
            Codec::ProRes => &["prores"],
            Codec::Opus => &["opus", "libopus"],
            Codec::Vorbis => &["vorbis", "libvorbis"],
            Codec::Aac => &["aac", "aac_fixed", "libfdk_aac"],
            Codec::Mp3 => &["mp3", "mp3float"],
            Codec::Ac3 => &["ac3", "ac3_fixed"],
            Codec::Eac3 => &["eac3"],
            Codec::Flac => &["flac"],
            Codec::Alac => &["alac"],
            Codec::Pcm(_) | Codec::SubRip | Codec::WebVtt | Codec::Ass | Codec::Tx3g => &[],
            Codec::Other(id) => match id.as_str() {
                "V_MPEG1" => &["mpeg1video"],
                "V_MPEG2" => &["mpeg2video"],
                "V_MPEG4/ISO/ASP" | "V_MPEG4/ISO/SP" | "V_MPEG4/ISO/AP" => &["mpeg4"],
                "V_THEORA" => &["theora"],
                "V_MJPEG" => &["mjpeg"],
                "A_DTS" => &["dca"],
                "A_MPEG/L2" => &["mp2", "mp2float"],
                "A_TRUEHD" => &["truehd"],
                _ => &[],
            },
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn nonexistent_ffmpeg_claims_nothing() {
            let b = FfmpegCliBackend::new(FfmpegConfig {
                path: Some("/nonexistent/ffmpeg-for-alhazen-core-tests".into()),
                ..FfmpegConfig::default()
            });
            let h264 = StreamInfo::new(1, StreamKind::Video, Codec::H264);
            assert!(!b.supports_video(&h264));
            assert!(b.open_video_decoder(&h264, 1, Default::default()).is_err());
        }

        #[test]
        fn every_modelled_codec_has_decoder_names() {
            for c in [Codec::Av1, Codec::Vp8, Codec::Vp9, Codec::H264, Codec::Hevc, Codec::ProRes, Codec::Opus, Codec::Vorbis, Codec::Aac] {
                assert!(!decoder_names(&c).is_empty(), "{c}");
            }
            assert!(decoder_names(&Codec::Other("V_UNKNOWN".into())).is_empty());
        }
    }
}
