//! `VideoDecoder` over MediaCodec, in its synchronous mode, reading pictures from its buffers.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::CStr;
use std::time::{Duration, Instant};

use super::codec::{Codec, Format, Output, mime};
use super::picture::{self, Geometry};
use super::sys::FLAG_END_OF_STREAM;
use crate::color::{ColorInfo, ColorMatrix, StreamColor, Transfer};
use crate::decode::{DecodedFrame, VideoDecoder, YuvFrame};
use crate::demux::{Packet, StreamInfo};
use crate::hw::select::HwCodec;
use crate::nal::{AnnexB, ParamSetFormat};
use crate::nvdec::profile;
use crate::output::OutputPrefs;
use crate::{Error, Result};

/// How long the decoder may go without taking input or giving output before it counts as hung.
const STALL: Duration = Duration::from_secs(5);
const WAIT_US: i64 = 5_000;

struct Out {
    geometry: Geometry,
    color: ColorInfo,
}

pub struct MediaCodecVideoDecoder {
    codec: Codec,
    mime: &'static CStr,
    /// VP9 whose first packet hasn't come: only that says whether it is 10-bit.
    vp9_unread: bool,
    stream: StreamInfo,
    signalled: StreamColor,
    annexb: Option<AnnexB>,
    ten_bit: bool,
    /// Known from the first format change, which comes before the first picture.
    out: Option<Out>,
    ready: VecDeque<DecodedFrame>,
    /// Packets' exact timestamps by the microseconds MediaCodec carries.
    pts: BTreeMap<i64, Duration>,
    scratch: Vec<u8>,
    /// Something was queued since the last flush (which an idle codec needn't get).
    fed: bool,
    eof: bool,
    ended: bool,
}

/// A started decoder: asked for 10-bit output when `deep`, which one that can't give it answers
/// with 8-bit.
fn open(mime: &CStr, stream: &StreamInfo, deep: bool) -> Result<Codec> {
    let (w, h) = (stream.width.max(16) as i32, stream.height.max(16) as i32);
    let start = |color_format: i32| -> Result<Codec> {
        let mut f = Format::new()?;
        f.set_string(c"mime", mime);
        f.set(c"width", w);
        f.set(c"height", h);
        f.set(c"color-format", color_format);
        // Room for the largest keyframe: half the raw picture, as no real stream reaches.
        f.set(c"max-input-size", (w.saturating_mul(h) / 4 * 3).max(1 << 20));
        let mut codec = Codec::new(mime)?;
        codec.start(&f)?;
        Ok(codec)
    };
    if deep {
        match start(picture::P010) {
            Ok(c) => return Ok(c),
            Err(e) => log::info!("MediaCodec: no 10-bit output ({e}); asking for 8-bit"),
        }
    }
    start(picture::FLEXIBLE)
}

impl MediaCodecVideoDecoder {
    pub fn new(stream: &StreamInfo, prefs: OutputPrefs) -> Result<Self> {
        let kind = HwCodec::of(stream).ok_or(Error::Unsupported("this codec by MediaCodec"))?;
        let mime = mime(kind).ok_or(Error::Unsupported("this codec by MediaCodec"))?;
        let annexb = match kind {
            HwCodec::H264 | HwCodec::Hevc => {
                let format = if kind == HwCodec::H264 { ParamSetFormat::Avcc } else { ParamSetFormat::Hvcc };
                stream.extradata.as_deref().and_then(|c| AnnexB::from_config(format, c))
            }
            _ => None,
        };
        let deep = profile::format(stream).is_some_and(|f| f.bit_depth > 8);
        Ok(Self {
            codec: open(mime, stream, deep)?,
            mime,
            vp9_unread: kind == HwCodec::Vp9,
            stream: stream.clone(),
            signalled: StreamColor::of(stream),
            annexb,
            ten_bit: prefs.ten_bit,
            out: None,
            ready: VecDeque::new(),
            pts: BTreeMap::new(),
            scratch: Vec::new(),
            fed: false,
            eof: false,
            ended: false,
        })
    }

    /// The decoder's name (`c2.qti.avc.decoder`), on Android 9 and newer.
    pub fn name(&self) -> Option<String> {
        self.codec.name()
    }

    fn on_format(&self, f: &Format) -> Result<Out> {
        let size = |key| f.get(key).and_then(|v| usize::try_from(v).ok());
        let missing = || Error::Decode("MediaCodec: an output format without a size".into());
        let (w, h) = (size(c"width").ok_or_else(missing)?, size(c"height").ok_or_else(missing)?);
        let color_format = f.get(c"color-format").unwrap_or(picture::SEMI_PLANAR);
        // The crop rectangle is inclusive.
        let (left, top, width, height) = match (size(c"crop-left"), size(c"crop-top"), size(c"crop-right"), size(c"crop-bottom")) {
            (Some(l), Some(t), Some(r), Some(b)) if r >= l && b >= t => (l, t, r + 1 - l, b + 1 - t),
            _ => (0, 0, w, h),
        };
        let bytes = if color_format == picture::P010 { 2 } else { 1 };
        let geometry = Geometry {
            color_format,
            stride: size(c"stride").filter(|s| *s >= w * bytes).unwrap_or(w * bytes),
            slice_height: size(c"slice-height").filter(|s| *s >= top + height).unwrap_or(h),
            left,
            top,
            width,
            height,
        };
        let vui = self.stream.extradata.as_deref().and_then(|c| crate::nal::vui_color(&self.stream.codec, c));
        let mut color = ColorInfo::resolve(&self.stream, vui, height as u32);
        // What the decoder read in the bitstream, where neither container nor SPS said. Android's
        // values: standard 1 BT.709, 2/4 BT.601, 6 BT.2020; range 1 full; transfer 6 PQ, 7 HLG.
        if self.stream.color_matrix.is_none() && vui.is_none_or(|v| ColorMatrix::from_h273(v.matrix).is_none()) {
            let matrix = match f.get(c"color-standard") {
                Some(1) => Some(ColorMatrix::Bt709),
                Some(2 | 4) => Some(ColorMatrix::Bt601),
                Some(6) => Some(ColorMatrix::Bt2020),
                _ => None,
            };
            if let Some(m) = matrix {
                color = ColorInfo { hdr: color.hdr, transfer: color.transfer, ..ColorInfo::sdr(m, color.full_range) };
            }
        }
        if self.stream.full_range.is_none() && vui.is_none() {
            color.full_range = f.get(c"color-range") == Some(1);
        }
        if self.signalled.transfer.is_none() {
            color.transfer = match f.get(c"color-transfer") {
                Some(6) => Transfer::Pq,
                Some(7) => Transfer::Hlg,
                _ => color.transfer,
            };
        }
        color.apply_stream(&self.signalled);
        log::debug!("MediaCodec output: {geometry:?} {color:?}");
        Ok(Out { geometry, color })
    }

    /// Takes one output if there is one within `timeout_us`. Returns whether there was.
    fn pull(&mut self, timeout_us: i64) -> Result<bool> {
        let Self { codec, out, ready, pts, ten_bit, .. } = self;
        let output = codec.output(timeout_us, |data, us| {
            let out = out.as_ref().ok_or_else(|| Error::Decode("MediaCodec: a picture before its format".into()))?;
            let g = &out.geometry;
            let (planes, bit_depth, strides) = picture::read(data, g, *ten_bit)?;
            let exact = pts.remove(&us).unwrap_or(Duration::from_micros(us.max(0) as u64));
            // Pictures come in display order: earlier timestamps left were never shown.
            *pts = pts.split_off(&us);
            ready.push_back(DecodedFrame::Yuv(YuvFrame {
                width: g.width as u32,
                height: g.height as u32,
                layout: picture::LAYOUT,
                planes,
                bit_depth,
                strides,
                color: out.color,
                pts: exact,
            }));
            Ok(())
        })?;
        match output {
            Output::Buffer { end } => self.ended |= end,
            Output::FormatChanged(f) => self.out = Some(self.on_format(&f)?),
            Output::Nothing => return Ok(false),
        }
        Ok(true)
    }

    /// Queues input, collecting output while the decoder has no room for it.
    fn queue(&mut self, data: &[u8], us: i64, flags: u32) -> Result<()> {
        let mut last = Instant::now();
        while !self.codec.queue(data, us as u64, flags, if self.ready.is_empty() { WAIT_US } else { 0 })? {
            if self.pull(WAIT_US)? {
                last = Instant::now();
            } else if last.elapsed() > STALL {
                return Err(Error::Decode("MediaCodec stopped taking input".into()));
            }
        }
        self.fed = true;
        Ok(())
    }
}

impl VideoDecoder for MediaCodecVideoDecoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        if packet.data.is_empty() {
            return Ok(());
        }
        if std::mem::take(&mut self.vp9_unread) {
            // Two marker bits, then the profile's low and high bit: 1 and 3 aren't 4:2:0, 2 and 3
            // are deeper than 8 bits.
            let head = packet.data[0];
            if head & 0x20 != 0 {
                return Err(Error::Unsupported("VP9 other than 4:2:0 by MediaCodec"));
            }
            if head & 0x10 != 0 {
                self.codec = open(self.mime, &self.stream, true)?;
            }
        }
        let us = packet.pts.as_micros() as i64;
        self.pts.insert(us, packet.pts);
        let mut scratch = std::mem::take(&mut self.scratch);
        scratch.clear();
        let result = match &self.annexb {
            Some(conv) => conv.convert(&packet.data, packet.keyframe, &mut scratch).and_then(|()| self.queue(&scratch, us, 0)),
            None => self.queue(&packet.data, us, 0),
        };
        self.scratch = scratch;
        result
    }

    fn receive_frame(&mut self) -> Result<Option<DecodedFrame>> {
        let mut last = Instant::now();
        while self.ready.is_empty() && !self.ended {
            // Only the end of the stream is waited for; until then more packets bring more pictures.
            if self.pull(if self.eof { WAIT_US } else { 0 })? {
                last = Instant::now();
            } else if !self.eof {
                break;
            } else if last.elapsed() > STALL {
                return Err(Error::Decode("MediaCodec didn't finish the stream".into()));
            }
        }
        Ok(self.ready.pop_front())
    }

    fn send_eof(&mut self) {
        if self.eof {
            return;
        }
        // Nothing to finish when nothing was queued.
        self.ended = !self.fed;
        self.eof = true;
        if self.fed
            && let Err(e) = self.queue(&[], 0, FLAG_END_OF_STREAM)
        {
            log::warn!("{e}");
            self.ended = true;
        }
    }

    fn flush(&mut self) {
        self.ready.clear();
        self.pts.clear();
        (self.eof, self.ended) = (false, false);
        // Parameter sets go before every keyframe, so nothing needs sending again.
        if std::mem::take(&mut self.fed)
            && let Err(e) = self.codec.flush()
        {
            log::warn!("{e}");
        }
    }
}
