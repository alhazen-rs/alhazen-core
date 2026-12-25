//! Backend registry: which demuxers/decoders exist, and in which order to try them.

use std::sync::Arc;

use crate::decode::{AudioDecoder, VideoDecoder};
use crate::demux::{ContainerFormat, Demuxer, StreamInfo};
use crate::output::OutputPrefs;
use crate::source::{MediaSource, Source};
use crate::{Error, Result};

pub trait Backend: Send + Sync {
    fn name(&self) -> &'static str;
    /// Higher is tried first (unless `PlayerConfig::backend_order` says otherwise).
    fn priority(&self) -> i32;
    fn supports_container(&self, format: ContainerFormat) -> bool;
    fn open_demuxer(&self, format: ContainerFormat, src: Box<dyn MediaSource>) -> Result<Box<dyn Demuxer>>;
    fn supports_video(&self, stream: &StreamInfo) -> bool;
    /// `prefs` says what the player will do with the frames (GPU BGRA, native frames, 10-bit);
    /// decoders that cannot honour a preference ignore it.
    fn open_video_decoder(&self, stream: &StreamInfo, threads: usize, prefs: OutputPrefs) -> Result<Box<dyn VideoDecoder>>;
    /// Audio support is optional for a backend.
    fn supports_audio(&self, _stream: &StreamInfo) -> bool {
        false
    }
    fn open_audio_decoder(&self, _stream: &StreamInfo) -> Result<Box<dyn AudioDecoder>> {
        Err(Error::Unsupported("audio"))
    }
}

#[derive(Clone, Default)]
pub struct Registry {
    backends: Vec<Arc<dyn Backend>>,
}

impl Registry {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Every backend compiled in through Cargo features, ffmpeg found the default way.
    pub fn with_defaults() -> Self {
        Self::with_ffmpeg(&crate::FfmpegConfig::default())
    }

    /// Every backend compiled in through Cargo features, with this ffmpeg configuration.
    pub fn with_ffmpeg(ffmpeg: &crate::FfmpegConfig) -> Self {
        Self::with_options(ffmpeg, true)
    }

    /// Every backend compiled in through Cargo features. `prefer_hardware`: platform decoders
    /// (Media Foundation on Windows, NVDEC on Linux) rank ahead of the native ones for codecs both handle.
    pub fn with_options(ffmpeg: &crate::FfmpegConfig, prefer_hardware: bool) -> Self {
        #[cfg_attr(not(any(feature = "native", feature = "ffmpeg-cli")), allow(unused_mut))]
        let mut r = Self::empty();
        #[cfg(all(windows, feature = "media-foundation"))]
        r.register(Arc::new(crate::mf::MfBackend::new(prefer_hardware)));
        #[cfg(all(target_os = "macos", feature = "videotoolbox"))]
        r.register(Arc::new(crate::apple::AppleBackend::new(prefer_hardware)));
        #[cfg(all(target_os = "linux", feature = "nvdec"))]
        if crate::nvdec::available() {
            r.register(Arc::new(crate::nvdec::NvdecBackend::new(prefer_hardware)));
        }
        #[cfg(all(target_os = "linux", feature = "vaapi"))]
        if crate::vaapi::available() {
            r.register(Arc::new(crate::vaapi::VaapiBackend::new(prefer_hardware)));
        }
        #[cfg(all(target_os = "android", feature = "mediacodec"))]
        r.register(Arc::new(crate::mediacodec::MediaCodecBackend::new(prefer_hardware)));
        #[cfg(not(any(all(windows, feature = "media-foundation"), all(target_os = "android", feature = "mediacodec"), all(target_os = "linux", any(feature = "nvdec", feature = "vaapi")), all(target_os = "macos", feature = "videotoolbox"))))]
        let _ = prefer_hardware;
        #[cfg(feature = "native")]
        r.register(Arc::new(NativeBackend));
        #[cfg(feature = "ffmpeg-cli")]
        if ffmpeg.enabled {
            r.register(Arc::new(crate::ffmpeg::FfmpegCliBackend::new(ffmpeg.clone())));
        }
        #[cfg(not(feature = "ffmpeg-cli"))]
        let _ = ffmpeg;
        r
    }

    /// Only the native backend (demuxers and pure-Rust decoders), when compiled in.
    pub fn empty_with_native() -> Self {
        #[cfg_attr(not(feature = "native"), allow(unused_mut))]
        let mut r = Self::empty();
        #[cfg(feature = "native")]
        r.register(Arc::new(NativeBackend));
        r
    }

    pub fn register(&mut self, backend: Arc<dyn Backend>) {
        self.backends.push(backend);
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.backends.iter().map(|b| b.name()).collect()
    }

    /// Backends named in `order` first (in that order), then the rest by descending priority.
    pub fn ordered(&self, order: Option<&[&'static str]>) -> Vec<Arc<dyn Backend>> {
        let mut rest: Vec<_> = self.backends.clone();
        rest.sort_by_key(|b| std::cmp::Reverse(b.priority()));
        let mut out = Vec::new();
        for name in order.unwrap_or_default() {
            if let Some(i) = rest.iter().position(|b| b.name() == *name) {
                out.push(rest.remove(i));
            }
        }
        out.extend(rest);
        out
    }

    /// Opens a demuxer, trying each backend that claims the container; falls back on failure.
    pub fn open_demuxer(
        &self,
        source: &Source,
        format: ContainerFormat,
        first_src: Box<dyn MediaSource>,
        order: Option<&[&'static str]>,
    ) -> Result<Box<dyn Demuxer>> {
        let mut src = Some(first_src);
        let mut last_err = None;
        for b in self.ordered(order).into_iter().filter(|b| b.supports_container(format)) {
            let s = match src.take() {
                Some(s) => s,
                None => source.open()?,
            };
            match b.open_demuxer(format, s) {
                Ok(d) => return Ok(d),
                Err(e) => {
                    log::warn!("backend {} failed to open {format:?}: {e}", b.name());
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or(Error::UnsupportedContainer))
    }

    /// The backend that gets to decode this video stream first.
    #[cfg(feature = "hls")]
    pub(crate) fn preferred(&self, stream: &StreamInfo) -> Option<&'static str> {
        self.ordered(None).iter().find(|b| b.supports_video(stream)).map(|b| b.name())
    }

    /// Whether some backend can decode `stream` (by its codec; the stream may not be open yet).
    pub fn can_decode(&self, stream: &StreamInfo) -> bool {
        use crate::demux::StreamKind;
        self.backends.iter().any(|b| match stream.kind {
            StreamKind::Video => b.supports_video(stream),
            StreamKind::Audio => b.supports_audio(stream),
            StreamKind::Subtitle | StreamKind::Other => false,
        })
    }

    /// Opens an audio decoder for `stream`, trying each capable backend in order.
    pub fn open_audio_decoder(&self, stream: &StreamInfo, order: Option<&[&'static str]>) -> Result<Box<dyn AudioDecoder>> {
        let mut tried = Vec::new();
        let mut last_err = None;
        for b in self.ordered(order).into_iter().filter(|b| b.supports_audio(stream)) {
            tried.push(b.name());
            match b.open_audio_decoder(stream) {
                Ok(d) => return Ok(d),
                Err(e) => {
                    log::warn!("backend {} failed to open {} decoder: {e}", b.name(), stream.codec);
                    last_err = Some(e);
                }
            }
        }
        // A decoder that exists but refused this stream says more than "unsupported codec".
        Err(last_err.unwrap_or(Error::UnsupportedCodec { codec: stream.codec.to_string(), tried_backends: tried }))
    }

    /// Opens a video decoder for `stream`, trying each capable backend in order.
    pub fn open_video_decoder(
        &self,
        stream: &StreamInfo,
        threads: usize,
        prefs: OutputPrefs,
        order: Option<&[&'static str]>,
    ) -> Result<Box<dyn VideoDecoder>> {
        self.open_video_decoder_except(stream, threads, prefs, order, None).map(|(_, d)| d)
    }

    /// A video decoder from the backend named `name` (with the stream's colour applied, as
    /// `open_video_decoder` does).
    pub fn open_video_decoder_from(&self, name: &str, stream: &StreamInfo, threads: usize, prefs: OutputPrefs) -> Result<Box<dyn VideoDecoder>> {
        let b = self.backends.iter().find(|b| b.name() == name).ok_or(Error::Unsupported("backend"))?;
        let d = b.open_video_decoder(stream, threads, prefs)?;
        Ok(Box::new(StreamColored { inner: d, color: crate::color::StreamColor::of(stream) }))
    }

    /// Like `open_video_decoder`, skipping the backend named `except`; also returns the name of
    /// the backend that opened it. Used to find a faster decoder when the current one is too slow.
    pub fn open_video_decoder_except(
        &self,
        stream: &StreamInfo,
        threads: usize,
        prefs: OutputPrefs,
        order: Option<&[&'static str]>,
        except: Option<&str>,
    ) -> Result<(&'static str, Box<dyn VideoDecoder>)> {
        let mut tried = Vec::new();
        let candidates = self.ordered(order).into_iter().filter(|b| Some(b.name()) != except);
        for b in candidates.filter(|b| b.supports_video(stream)) {
            tried.push(b.name());
            match b.open_video_decoder(stream, threads, prefs) {
                Ok(d) => {
                    let color = crate::color::StreamColor::of(stream);
                    return Ok((b.name(), Box::new(StreamColored { inner: d, color })));
                }
                Err(e) => log::warn!("backend {} failed to open {} decoder: {e}", b.name(), stream.codec),
            }
        }
        Err(Error::UnsupportedCodec { codec: stream.codec.to_string(), tried_backends: tried })
    }
}

/// Puts what the stream signals about colour (container tags, SPS VUI) on every picture.
struct StreamColored {
    inner: Box<dyn VideoDecoder>,
    color: crate::color::StreamColor,
}

impl VideoDecoder for StreamColored {
    fn send_packet(&mut self, packet: &crate::demux::Packet) -> Result<()> {
        self.inner.send_packet(packet)
    }
    fn receive_frame(&mut self) -> Result<Option<crate::decode::DecodedFrame>> {
        let mut frame = self.inner.receive_frame()?;
        if let Some(crate::decode::DecodedFrame::Yuv(f)) = &mut frame {
            f.color.apply_stream(&self.color);
        }
        Ok(frame)
    }
    fn flush(&mut self) {
        self.inner.flush();
    }
    fn send_eof(&mut self) {
        self.inner.send_eof();
    }
    fn set_output_hint(&mut self, max: Option<(u32, u32)>) {
        self.inner.set_output_hint(max);
    }
    fn gpu_fallback(&self) -> bool {
        self.inner.gpu_fallback()
    }
}

/// Pure-Rust backend: Matroska/WebM + MP4/MOV demuxing; AV1 (rav1d), VP9 (vp9-mt),
/// VP8 (oximedia-codec) and ProRes (oxideav-prores) decoding.
#[cfg(feature = "native")]
pub struct NativeBackend;

#[cfg(feature = "native")]
impl Backend for NativeBackend {
    fn name(&self) -> &'static str {
        "native"
    }
    fn priority(&self) -> i32 {
        0
    }
    fn supports_container(&self, _format: ContainerFormat) -> bool {
        true
    }
    fn open_demuxer(&self, format: ContainerFormat, src: Box<dyn MediaSource>) -> Result<Box<dyn Demuxer>> {
        Ok(match format {
            ContainerFormat::Matroska => Box::new(crate::demux::MatroskaDemuxer::open(src)?),
            ContainerFormat::Mp4 => Box::new(crate::demux::Mp4Demuxer::open(src)?),
            ContainerFormat::Wav => Box::new(crate::demux::WavDemuxer::open(src)?),
            ContainerFormat::Flac => Box::new(crate::demux::FlacDemuxer::open(src)?),
            ContainerFormat::Mp3 => Box::new(crate::demux::Mp3Demuxer::open(src)?),
            ContainerFormat::Adts => Box::new(crate::demux::AdtsDemuxer::open(src)?),
            ContainerFormat::Ogg => Box::new(crate::demux::OggDemuxer::open(src)?),
            ContainerFormat::MpegTs => Box::new(crate::demux::TsDemuxer::open(src)?),
        })
    }
    fn supports_video(&self, stream: &StreamInfo) -> bool {
        use crate::demux::Codec;
        matches!(stream.codec, Codec::Av1 | Codec::Vp9 | Codec::Vp8 | Codec::ProRes)
    }
    fn open_video_decoder(&self, stream: &StreamInfo, threads: usize, prefs: crate::output::OutputPrefs) -> Result<Box<dyn VideoDecoder>> {
        use crate::demux::Codec;
        Ok(match stream.codec {
            Codec::Av1 => Box::new(crate::decode::Av1Decoder::new(threads, prefs.ten_bit)?),
            Codec::Vp9 => Box::new(crate::decode::Vp9Decoder::new(threads, prefs.ten_bit)),
            Codec::Vp8 => Box::new(crate::decode::Vp8Decoder::new()?),
            Codec::ProRes => Box::new(crate::decode::ProResDecoder::new()),
            _ => return Err(Error::Unsupported("video codec")),
        })
    }
    fn supports_audio(&self, stream: &StreamInfo) -> bool {
        use crate::demux::Codec;
        matches!(stream.codec, Codec::Opus | Codec::Vorbis | Codec::Flac | Codec::Pcm(_))
            || (cfg!(feature = "native-aac") && stream.codec == Codec::Aac)
            || (cfg!(feature = "native-mp3") && stream.codec == Codec::Mp3)
    }
    fn open_audio_decoder(&self, stream: &StreamInfo) -> Result<Box<dyn AudioDecoder>> {
        use crate::demux::Codec;
        Ok(match stream.codec {
            Codec::Opus => Box::new(crate::decode::OpusAudioDecoder::new(stream)?),
            Codec::Vorbis => Box::new(crate::decode::VorbisAudioDecoder::new(stream)?),
            Codec::Flac => Box::new(crate::decode::FlacAudioDecoder::new(stream)?),
            Codec::Pcm(_) => Box::new(crate::decode::PcmAudioDecoder::new(stream)?),
            #[cfg(feature = "native-aac")]
            Codec::Aac => Box::new(crate::decode::AacAudioDecoder::new(stream)?),
            #[cfg(feature = "native-mp3")]
            Codec::Mp3 => Box::new(crate::decode::Mp3AudioDecoder::new(stream)?),
            _ => return Err(Error::Unsupported("audio codec")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demux::{Codec, StreamKind};

    struct Fake(&'static str, i32);
    impl Backend for Fake {
        fn name(&self) -> &'static str {
            self.0
        }
        fn priority(&self) -> i32 {
            self.1
        }
        fn supports_container(&self, _: ContainerFormat) -> bool {
            false
        }
        fn open_demuxer(&self, _: ContainerFormat, _: Box<dyn MediaSource>) -> Result<Box<dyn Demuxer>> {
            unreachable!()
        }
        fn supports_video(&self, _: &StreamInfo) -> bool {
            true
        }
        fn open_video_decoder(&self, _: &StreamInfo, _: usize, _prefs: crate::output::OutputPrefs) -> Result<Box<dyn VideoDecoder>> {
            Err(Error::Decode("fake".into()))
        }
    }

    fn vp9() -> StreamInfo {
        StreamInfo::new(1, StreamKind::Video, Codec::Vp9)
    }

    #[test]
    fn orders_by_explicit_list_then_priority() {
        let mut r = Registry::empty();
        r.register(Arc::new(Fake("a", 0)));
        r.register(Arc::new(Fake("b", 10)));
        r.register(Arc::new(Fake("c", 5)));
        let names = |v: Vec<Arc<dyn Backend>>| v.iter().map(|b| b.name()).collect::<Vec<_>>();
        assert_eq!(names(r.ordered(None)), ["b", "c", "a"]);
        assert_eq!(names(r.ordered(Some(&["a", "zzz"]))), ["a", "b", "c"]);
    }

    #[test]
    fn unsupported_codec_reports_tried_backends() {
        let mut r = Registry::empty();
        r.register(Arc::new(Fake("fake", 0)));
        match r.open_video_decoder(&vp9(), 1, Default::default(), None) {
            Err(Error::UnsupportedCodec { codec, tried_backends }) => {
                assert_eq!(codec, "Vp9");
                assert_eq!(tried_backends, ["fake"]);
            }
            other => panic!("unexpected: {:?}", other.err()),
        }
    }

    #[cfg(feature = "native")]
    #[test]
    fn native_backend_does_not_claim_h264() {
        // Native only: platform decoders (Media Foundation) and ffmpeg may claim H.264.
        let r = Registry::empty_with_native();
        let h264 = StreamInfo::new(1, StreamKind::Video, Codec::H264);
        assert!(matches!(
            r.open_video_decoder(&h264, 1, Default::default(), None),
            Err(Error::UnsupportedCodec { tried_backends, .. }) if tried_backends.is_empty()
        ));
    }

    #[cfg(feature = "native")]
    #[test]
    fn native_backend_opens_vp9() {
        assert!(Registry::with_defaults().open_video_decoder(&vp9(), 1, Default::default(), None).is_ok());
    }
}
