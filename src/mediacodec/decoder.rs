//! `VideoDecoder` over MediaCodec, in its synchronous mode, reading pictures from its buffers.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::CStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::codec::{Codec, Format, Output, mime, software};
use super::picture::{self, Crop, Layout};
use super::surface::{self, Reader};
use super::sys::FLAG_END_OF_STREAM;
use crate::color::{ColorInfo, ColorMatrix, StreamColor, Transfer};
use crate::decode::{DecodedFrame, PixelLayout, VideoDecoder, YuvFrame};
use crate::demux::{Codec as StreamCodec, Packet, StreamInfo};
use crate::hw::select::HwCodec;
use crate::nal::{AnnexB, ParamSetFormat};
use crate::nvdec::profile;
use crate::output::OutputPrefs;
use crate::vaapi::vp9;
use crate::{Error, Result};

/// How long the decoder may go without taking input or giving output before it counts as hung.
const STALL: Duration = Duration::from_secs(5);
const WAIT_US: i64 = 5_000;
/// Packets a decoder may take before its first picture. Some take a stream they can't decode
/// and never say so (Android's software HEVC, given 10-bit).
const MAX_SILENT: usize = 64;

struct Out {
    /// `Err`: one that can't be read, which only matters if a picture comes in it.
    layout: Result<Layout>,
    crop: Crop,
    color: ColorInfo,
}

pub struct MediaCodecVideoDecoder {
    /// Before `reader`: the codec draws into its window.
    codec: Codec,
    /// Pictures stay in GPU memory (`OutputPrefs::native`) and come from here.
    reader: Option<Arc<Reader>>,
    mime: &'static CStr,
    deep: bool,
    /// The decoder to turn to if the first fails before its first picture.
    second: Option<&'static CStr>,
    /// What was queued since the last keyframe, until the first picture comes, for `second`.
    unproven: Option<Vec<(Vec<u8>, i64)>>,
    /// Packets taken without ever having given a picture; `None` once it has.
    silent: Option<usize>,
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

/// Whether a VP9 frame of a 4:2:0 profile is shown: `show_existing_frame` or `show_frame`, after
/// the marker and profile (two bits each), with the frame type between them.
fn vp9_shown(frame: &[u8]) -> bool {
    frame.first().is_some_and(|b| b & 0x08 != 0 || b & 0x02 != 0)
}

fn silent() -> Error {
    Error::Unsupported("this video by the device's decoder (it gives no pictures)")
}

/// A started decoder: asked for 10-bit output when `deep`, which one that can't give it answers
/// with 8-bit.
fn open(mime: &CStr, name: Option<&CStr>, stream: &StreamInfo, deep: bool, reader: Option<&Arc<Reader>>) -> Result<Codec> {
    let (w, h) = (stream.width.max(16) as i32, stream.height.max(16) as i32);
    let start = |color_format: i32| -> Result<Codec> {
        let mut f = Format::new()?;
        f.set_string(c"mime", mime);
        f.set(c"width", w);
        f.set(c"height", h);
        if reader.is_none() {
            f.set(c"color-format", color_format);
        }
        // Room for the largest keyframe: half the raw picture, as no real stream reaches.
        f.set(c"max-input-size", (w.saturating_mul(h) / 4 * 3).max(1 << 20));
        let mut codec = Codec::new(mime, name)?;
        // SAFETY: the reader's window lives as long as it, and the decoder keeps both.
        unsafe { codec.start(&f, reader.map_or(std::ptr::null_mut(), |r| r.window()))? };
        Ok(codec)
    };
    // Drawing into a surface, the decoder picks the layout itself, 10-bit ones included.
    if deep && reader.is_none() {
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
        let reader = if prefs.native && surface::available() { Some(Reader::new(stream.width, stream.height)?) } else { None };
        Ok(Self {
            codec: open(mime, None, stream, deep, reader.as_ref())?,
            mime,
            deep,
            // Android's software decoders of these are 8-bit only.
            second: software(kind).filter(|_| !deep),
            unproven: Some(Vec::new()),
            silent: Some(0),
            vp9_unread: kind == HwCodec::Vp9,
            stream: stream.clone(),
            signalled: StreamColor::of(stream),
            annexb,
            reader,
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
        // The visible part, inclusive: one value on Android 9 and newer, else four.
        let corners = f.rect(c"crop").or_else(|| Some([f.get(c"crop-left")?, f.get(c"crop-top")?, f.get(c"crop-right")?, f.get(c"crop-bottom")?]));
        let crop = match corners.map(|c| c.map(|v| usize::try_from(v).unwrap_or(0))) {
            Some([left, top, right, bottom]) if right > left && bottom > top => Crop { left, top, width: right + 1 - left, height: bottom + 1 - top },
            _ => Crop { left: 0, top: 0, width: w, height: h },
        };
        let layout = f.bytes(c"image-data").and_then(|i| Layout::described(&i)).map_or_else(
            || {
                let color_format = f.get(c"color-format").unwrap_or(picture::SEMI_PLANAR);
                let row = w * if color_format == picture::P010 { 2 } else { 1 };
                let stride = size(c"stride").filter(|s| *s >= row).unwrap_or(row);
                let slice_height = size(c"slice-height").filter(|s| *s >= crop.top + crop.height).unwrap_or(h);
                Layout::fixed(color_format, stride, slice_height)
            },
            Ok,
        );
        let height = crop.height;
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
        log::debug!("MediaCodec output: {} → {layout:?} {crop:?} {color:?}", f.describe());
        Ok(Out { layout, crop, color })
    }

    /// Takes one output if there is one within `timeout_us`. Returns whether there was.
    fn pull(&mut self, timeout_us: i64) -> Result<bool> {
        let result = self.pull_from(timeout_us);
        if !self.ready.is_empty() {
            self.unproven = None;
            self.silent = None;
        }
        match result {
            Err(e) if self.unproven.is_some() => self.turn_to_second(e).map(|()| true),
            r => r,
        }
    }

    /// The first decoder failed before showing anything: everything so far goes to the second.
    fn turn_to_second(&mut self, why: Error) -> Result<()> {
        let (Some(name), Some(packets)) = (self.second.take(), self.unproven.take()) else {
            // MediaCodec gives no reason, but failing on the very first pictures it means the
            // hardware lacks this kind of video, and trying again won't help.
            log::warn!("{}: {why}", self.name().unwrap_or("MediaCodec".into()));
            return Err(Error::Unsupported("this video by the device's decoder"));
        };
        log::info!("{} can't decode this ({why}); using {}", self.name().unwrap_or("MediaCodec".into()), name.to_string_lossy());
        self.codec = open(self.mime, Some(name), &self.stream, self.deep, self.reader.as_ref())?;
        self.out = None;
        for (data, us) in packets {
            self.queue(&data, us, 0)?;
        }
        if self.eof {
            self.queue(&[], 0, FLAG_END_OF_STREAM)?;
        }
        Ok(())
    }

    fn pull_from(&mut self, timeout_us: i64) -> Result<bool> {
        let Self { codec, out, ready, pts, ten_bit, reader, .. } = self;
        let output = codec.output(timeout_us, reader.is_some(), |data, us| {
            let out = out.as_ref().ok_or_else(|| Error::Decode("MediaCodec: a picture before its format".into()))?;
            let exact = pts.remove(&us).unwrap_or(Duration::from_micros(us.max(0) as u64));
            // Pictures come in display order: earlier timestamps left were never shown.
            *pts = pts.split_off(&us);
            if let Some(reader) = reader {
                ready.push_back(DecodedFrame::Native(reader.next(out.crop, out.color, exact)?));
                return Ok(());
            }
            let layout = out.layout.as_ref().map_err(|e| Error::Decode(e.to_string()))?;
            let (planes, bit_depth, strides) = picture::read(data, layout, &out.crop, *ten_bit)?;
            ready.push_back(DecodedFrame::Yuv(YuvFrame {
                width: out.crop.width as u32,
                height: out.crop.height as u32,
                layout: PixelLayout::I420,
                planes,
                bit_depth,
                strides,
                color: out.color,
                pts: exact,
            }));
            Ok(())
        })?;
        match output {
            Output::Buffer { end } => {
                self.ended |= end;
                if end && self.ready.is_empty() && self.silent.is_some_and(|n| n > 0) {
                    return Err(silent());
                }
            }
            Output::FormatChanged(f) => self.out = Some(self.on_format(&f)?),
            Output::Nothing => return Ok(false),
        }
        Ok(true)
    }

    /// Queues input, collecting output while the decoder has no room for it.
    fn queue(&mut self, data: &[u8], us: i64, flags: u32) -> Result<()> {
        let mut last = Instant::now();
        loop {
            match self.codec.queue(data, us as u64, flags, if self.ready.is_empty() { WAIT_US } else { 0 }) {
                Ok(true) => break,
                Ok(false) => {}
                // The packet is among those the second decoder gets.
                Err(e) if self.unproven.is_some() => return self.turn_to_second(e),
                Err(e) => return Err(e),
            }
            let second = self.second.is_some();
            if self.pull(WAIT_US)? {
                if second && self.second.is_none() {
                    return Ok(());
                }
                last = Instant::now();
            } else if last.elapsed() > STALL {
                return Err(Error::Decode("MediaCodec stopped taking input".into()));
            }
        }
        self.fed = true;
        if let Some(n) = self.silent.as_mut().filter(|_| !data.is_empty()) {
            *n += 1;
            if *n > MAX_SILENT {
                return Err(silent());
            }
        }
        Ok(())
    }
}

impl VideoDecoder for MediaCodecVideoDecoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        if packet.data.is_empty() {
            return Ok(());
        }
        // Layers of one picture (spatial SVC) would come out as pictures of their own.
        if self.stream.codec == StreamCodec::Vp9 && vp9::frames(&packet.data).iter().filter(|f| vp9_shown(f)).count() > 1 {
            return Err(Error::Unsupported("layered VP9 by MediaCodec"));
        }
        if std::mem::take(&mut self.vp9_unread) {
            // Two marker bits, then the profile's low and high bit: 1 and 3 aren't 4:2:0, 2 and 3
            // are deeper than 8 bits.
            let head = packet.data[0];
            if head & 0x20 != 0 {
                return Err(Error::Unsupported("VP9 other than 4:2:0 by MediaCodec"));
            }
            if head & 0x10 != 0 {
                self.codec = open(self.mime, None, &self.stream, true, self.reader.as_ref())?;
            }
        }
        let us = packet.pts.as_micros() as i64;
        self.pts.insert(us, packet.pts);
        let mut scratch = std::mem::take(&mut self.scratch);
        scratch.clear();
        let data = match &self.annexb {
            Some(conv) => {
                conv.convert(&packet.data, packet.keyframe, &mut scratch)?;
                &scratch
            }
            None => &packet.data,
        };
        if let Some(kept) = self.unproven.as_mut().filter(|_| self.second.is_some()) {
            if packet.keyframe {
                kept.clear();
            }
            kept.push((data.clone(), us));
        }
        let result = self.queue(data, us, 0);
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
        if let Some(kept) = &mut self.unproven {
            kept.clear();
        }
        (self.eof, self.ended) = (false, false);
        // Parameter sets go before every keyframe, so nothing needs sending again.
        if std::mem::take(&mut self.fed)
            && let Err(e) = self.codec.flush()
        {
            // After an error, or when the system took the decoder back for another app, only a
            // new one helps.
            log::info!("{e}; opening the decoder again");
            match open(self.mime, None, &self.stream, self.deep, self.reader.as_ref()) {
                Ok(codec) => {
                    self.codec = codec;
                    self.out = None;
                }
                Err(e) => log::warn!("{e}"),
            }
        }
    }
}
