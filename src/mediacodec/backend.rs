//! `MediaCodecBackend`: claims the video streams the device decodes, by the shared hardware rules.

use super::codec;
use super::decoder::MediaCodecVideoDecoder;
use crate::backend::Backend;
use crate::decode::VideoDecoder;
use crate::demux::{ContainerFormat, Demuxer, StreamInfo};
use crate::hw::select::{self, Catalogue, HwCodec};
use crate::nvdec::profile::{self, Chroma};
use crate::output::OutputPrefs;
use crate::source::MediaSource;
use crate::{Error, Result};

struct Device;

impl Catalogue for Device {
    fn has_decoder(&self, codec: HwCodec, hardware_only: bool) -> bool {
        // Android's software AV1 decoder has the assembly ours lacks on ARM (see Cargo.toml).
        codec::decoder(codec).is_some_and(|hardware| hardware || !hardware_only || codec == HwCodec::Av1)
    }
}

/// Android's decoders (MediaCodec).
pub struct MediaCodecBackend {
    prefer_hardware: bool,
}

impl MediaCodecBackend {
    pub fn new(prefer_hardware: bool) -> Self {
        Self { prefer_hardware }
    }
}

impl Backend for MediaCodecBackend {
    fn name(&self) -> &'static str {
        "mediacodec"
    }
    fn priority(&self) -> i32 {
        select::priority(self.prefer_hardware)
    }
    fn supports_container(&self, _: ContainerFormat) -> bool {
        false
    }
    fn open_demuxer(&self, _: ContainerFormat, _: Box<dyn MediaSource>) -> Result<Box<dyn Demuxer>> {
        Err(Error::UnsupportedContainer)
    }
    fn supports_video(&self, stream: &StreamInfo) -> bool {
        let fits = |s: &StreamInfo| HwCodec::of(s).is_some_and(|c| codec::takes_size(c, s.width, s.height));
        profile::format(stream).is_none_or(|f| f.chroma == Chroma::Yuv420 && f.bit_depth <= 10) && select::claims(stream, &Device, self.prefer_hardware) && fits(stream)
    }
    fn open_video_decoder(&self, stream: &StreamInfo, _threads: usize, prefs: OutputPrefs) -> Result<Box<dyn VideoDecoder>> {
        Ok(Box::new(MediaCodecVideoDecoder::new(stream, prefs)?))
    }
}
