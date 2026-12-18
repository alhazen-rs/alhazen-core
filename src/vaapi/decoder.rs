//! `VaapiVideoDecoder`: the decoder for a stream's codec, behind one type.

use super::av1_decoder::Av1Decoder;
use super::h264_decoder::H264Decoder;
use super::hevc_decoder::HevcDecoder;
use super::vp8_decoder::Vp8Decoder;
use super::vp9_decoder::Vp9Decoder;
use crate::decode::{DecodedFrame, VideoDecoder};
use crate::demux::{Codec, Packet, StreamInfo};
use crate::output::OutputPrefs;
use crate::{Error, Result};

pub struct VaapiVideoDecoder {
    inner: Box<dyn VideoDecoder>,
}

impl VaapiVideoDecoder {
    /// `prefs.ten_bit` keeps 10-bit pictures' samples (`YuvPlanes::U16`); the rest is ignored.
    pub fn new(stream: &StreamInfo, prefs: OutputPrefs) -> Result<Self> {
        let inner: Box<dyn VideoDecoder> = match stream.codec {
            Codec::H264 => Box::new(H264Decoder::new(stream, prefs.dmabuf)?),
            Codec::Hevc => Box::new(HevcDecoder::new(stream, prefs.ten_bit, prefs.dmabuf)?),
            Codec::Av1 => Box::new(Av1Decoder::new(stream, prefs.ten_bit, prefs.dmabuf)?),
            Codec::Vp8 => Box::new(Vp8Decoder::new(prefs.dmabuf)?),
            Codec::Vp9 => Box::new(Vp9Decoder::new(prefs.ten_bit, (stream.width, stream.height), prefs.dmabuf)?),
            _ => return Err(Error::Unsupported("VA-API decodes H.264, HEVC, VP8, VP9 and AV1, so far")),
        };
        Ok(VaapiVideoDecoder { inner })
    }
}

impl VideoDecoder for VaapiVideoDecoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        self.inner.send_packet(packet)
    }
    fn receive_frame(&mut self) -> Result<Option<DecodedFrame>> {
        self.inner.receive_frame()
    }
    fn flush(&mut self) {
        self.inner.flush();
    }
    fn send_eof(&mut self) {
        self.inner.send_eof();
    }
}
