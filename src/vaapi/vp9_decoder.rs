//! VP9 through VA-API: profile 0 (8-bit 4:2:0), and profile 2 (10-bit 4:2:0) where the GPU has it.

use std::collections::VecDeque;
use std::time::Duration;

use super::session::Gpu;
use super::sys::*;
use super::vp9::{self, Frame, Header, State};
use crate::color::ColorInfo;
use crate::decode::{ColorMatrix, DecodedFrame, VideoDecoder};
use crate::demux::Packet;
use crate::{Error, Result};

/// A picture a reference slot holds.
#[derive(Clone, Copy)]
struct Picture {
    surface: VASurfaceID,
    size: (u32, u32),
    ten_bit: bool,
    color: ColorInfo,
}

pub struct Vp9Decoder {
    gpu: Gpu,
    state: State,
    slots: [Option<Picture>; 8],
    frames: VecDeque<DecodedFrame>,
    /// 10-bit pictures as 16-bit samples (`OutputPrefs::ten_bit`), else 8-bit.
    ten_bit_out: bool,
    /// The container's picture size (0x0 when it gives none): the largest the stream gets.
    stream_size: (u32, u32),
    /// The last decoded picture's size.
    last_size: Option<(u32, u32)>,
    /// Pictures go to the app as DMA-BUF (`OutputPrefs::dmabuf`).
    export: bool,
}

// SAFETY: the display and every id belong to this decoder alone, used from one thread at a time.
unsafe impl Send for Vp9Decoder {}

impl Vp9Decoder {
    pub fn new(ten_bit_out: bool, stream_size: (u32, u32), dmabuf: bool) -> Result<Self> {
        let mut gpu = Gpu::open()?;
        let export = dmabuf && gpu.can_export();
        if export {
            gpu.set_exporting();
        }
        if !gpu.display.decode_profiles().contains(&VAProfileVP9Profile0) {
            return Err(Error::Unsupported("VP9 on this GPU"));
        }
        Ok(Vp9Decoder { gpu, state: State::default(), slots: [None; 8], frames: VecDeque::new(), ten_bit_out, stream_size, last_size: None, export })
    }

    fn frame(&mut self, data: &[u8], pts: Duration) -> Result<()> {
        match vp9::parse(data, &mut self.state)? {
            Frame::Existing(slot) => {
                let picture = self.slots[slot].ok_or_else(|| Error::Decode("VP9: picture to show missing".into()))?;
                self.show(&picture, pts)
            }
            Frame::New(h) => self.decode(&h, data, pts),
        }
    }

    fn decode(&mut self, h: &Header, data: &[u8], pts: Duration) -> Result<()> {
        let c = self.state.color;
        let profile = match (h.profile, c.bit_depth, c.subsampling) {
            (0, 8, (true, true)) => VAProfileVP9Profile0,
            (2, 10, (true, true)) if self.gpu.display.decode_profiles().contains(&VAProfileVP9Profile2) => VAProfileVP9Profile2,
            _ => return Err(Error::Unsupported("this VP9 profile on this GPU")),
        };
        let ten_bit = profile == VAProfileVP9Profile2;
        let size = (h.width, h.height);
        if !h.intra() {
            // References of another size are scaled, within these bounds (VP9 spec 7.2.5). Like
            // libvpx and ffmpeg, one in bounds is enough: the stream uses only those.
            let mut in_bounds = false;
            for slot in h.refs {
                let r = self.slots[slot].ok_or_else(|| Error::Decode("VP9: reference missing".into()))?;
                if r.ten_bit != ten_bit {
                    return Err(Error::Decode("VP9: reference of another bit depth".into()));
                }
                let (rw, rh) = r.size;
                in_bounds |= 2 * size.0 >= rw && 2 * size.1 >= rh && size.0 <= 16 * rw && size.1 <= 16 * rh;
            }
            if !in_bounds {
                return Err(Error::Decode("VP9: no reference of a usable size".into()));
            }
        }
        // One context for the stream: Mesa keeps the references and probabilities inside it and
        // follows each picture's size, so a size change between keyframes must stay in it. A
        // keyframe that doesn't fit starts a new one, as large as the container says the stream
        // gets (SVC streams start small). An inter picture that doesn't fit can't be decoded
        // here: the next backend takes over from the last keyframe.
        // A keyframe of a new size gets a context of its own, as every size change did before:
        // nothing is carried over a keyframe, and NVIDIA's driver gets such a keyframe wrong in
        // the old context.
        let new_keyframe_size = h.key && self.last_size != Some(size);
        if new_keyframe_size || !self.gpu.takes(profile, size.0, size.1) {
            // Intra-only pictures can start a stream too (they reference nothing).
            if !(h.key || (h.intra_only && self.gpu.surface_size().is_none())) {
                return Err(Error::Unsupported("a picture size the GPU doesn't decode"));
            }
            if new_keyframe_size {
                self.gpu.retire();
            }
            // Eight slots, the picture being decoded, and one spare. At least 1080p, as containers
            // often give only the first picture's size (an SVC stream's smallest layer); smaller
            // when the GPU won't make that.
            let stream = (size.0.max(self.stream_size.0), size.1.max(self.stream_size.1));
            let big = (stream.0.max(1920), stream.1.max(1080));
            let slots = &self.slots;
            let held = |s| slots.iter().flatten().any(|p: &Picture| p.surface == s);
            let mut made = Err(Error::Unsupported("a picture size the GPU doesn't decode"));
            for (w, h) in [big, stream, size] {
                made = self.gpu.session_keeping((profile, w, h, 10, ten_bit), held);
                if made.is_ok() {
                    break;
                }
            }
            made?;
            let big = self.gpu.surface_size().unwrap_or(size);
            if !self.gpu.takes(profile, size.0, size.1) {
                return Err(Error::Unsupported("a picture size the GPU doesn't decode"));
            }
            log::debug!("VA-API VP9: surfaces for {}x{} (picture {}x{})", big.0, big.1, size.0, size.1);
        }
        let slots = &self.slots;
        let surface = self.gpu.free_surface(|s| slots.iter().flatten().any(|p| p.surface == s)).ok_or_else(|| Error::Decode("VA-API: out of surfaces".into()))?;

        let mut buffers = self.gpu.buffers();
        buffers.add(VAPictureParameterBufferType, &mut self.picture_params(h))?;
        buffers.add(VASliceParameterBufferType, &mut self.slice_params(h, data.len()))?;
        buffers.add_bytes(VASliceDataBufferType, data)?;
        self.gpu.decode(surface, buffers)?;

        let matrix = match c.space {
            1 | 3 => ColorMatrix::Bt601,
            2 => ColorMatrix::Bt709,
            5 => ColorMatrix::Bt2020,
            _ => ColorMatrix::guess_for_height(h.height),
        };
        let picture = Picture { surface, size, ten_bit, color: ColorInfo::sdr(matrix, c.full_range) };
        self.last_size = Some(size);
        // Copied out before the slots change: nothing has reused the surface yet.
        if h.show {
            self.show(&picture, pts)?;
        }
        for i in (0..8).filter(|i| h.refresh >> i & 1 == 1) {
            self.slots[i] = Some(picture);
            self.state.sizes[i] = Some(size);
        }
        let slots = &self.slots;
        self.gpu.release(|s| slots.iter().flatten().any(|p| p.surface == s));
        Ok(())
    }

    fn show(&mut self, p: &Picture, pts: Duration) -> Result<()> {
        let frame = self.gpu.output(p.surface, (0, 0, p.size.0, p.size.1), p.color, pts, self.ten_bit_out, self.export)?;
        self.frames.push_back(frame);
        Ok(())
    }

    fn picture_params(&self, h: &Header) -> VADecPictureParameterBufferVP9 {
        // SAFETY: a C struct of numbers; zero is a valid value for all of it.
        let mut p: VADecPictureParameterBufferVP9 = unsafe { std::mem::zeroed() };
        p.frame_width = h.width as u16;
        p.frame_height = h.height as u16;
        // Every slot, whatever its size, as ffmpeg sends them: the driver scales.
        p.reference_frames = self.slots.map(|s| s.map_or(VA_INVALID_SURFACE, |r| r.surface));
        // SAFETY: the bits view of the union, all of it zero so far.
        let f = unsafe { &mut p.pic_fields.bits };
        f.set_subsampling_x(1);
        f.set_subsampling_y(1);
        f.set_frame_type(u32::from(!h.key));
        f.set_show_frame(u32::from(h.show));
        f.set_error_resilient_mode(u32::from(h.error_resilient));
        f.set_intra_only(u32::from(h.intra_only));
        f.set_allow_high_precision_mv(u32::from(h.high_precision_mv));
        f.set_mcomp_filter_type(h.filter);
        f.set_frame_parallel_decoding_mode(u32::from(h.parallel));
        f.set_reset_frame_context(h.reset_context);
        f.set_refresh_frame_context(u32::from(h.refresh_context));
        f.set_frame_context_idx(h.context);
        f.set_segmentation_enabled(u32::from(h.segmentation));
        f.set_segmentation_temporal_update(u32::from(h.temporal_update));
        f.set_segmentation_update_map(u32::from(h.update_map));
        f.set_last_ref_frame(h.refs[0] as u32);
        f.set_last_ref_frame_sign_bias(u32::from(h.sign_bias[0]));
        f.set_golden_ref_frame(h.refs[1] as u32);
        f.set_golden_ref_frame_sign_bias(u32::from(h.sign_bias[1]));
        f.set_alt_ref_frame(h.refs[2] as u32);
        f.set_alt_ref_frame_sign_bias(u32::from(h.sign_bias[2]));
        f.set_lossless_flag(u32::from(h.lossless()));
        p.filter_level = h.filter_level as u8;
        p.sharpness_level = h.sharpness as u8;
        p.log2_tile_rows = h.tile_rows as u8;
        p.log2_tile_columns = h.tile_cols as u8;
        p.frame_header_length_in_bytes = h.size as u8;
        p.first_partition_size = h.compressed_size as u16;
        p.mb_segment_tree_probs = h.tree_probs;
        p.segment_pred_probs = h.pred_probs;
        p.profile = h.profile;
        p.bit_depth = self.state.color.bit_depth as u8;
        p
    }

    fn slice_params(&self, h: &Header, size: usize) -> VASliceParameterBufferVP9 {
        // SAFETY: a C struct of numbers; zero is a valid value for all of it.
        let mut p: VASliceParameterBufferVP9 = unsafe { std::mem::zeroed() };
        p.slice_data_size = size as u32;
        p.slice_data_flag = VA_SLICE_DATA_FLAG_ALL;
        let count = if h.segmentation { 8 } else { 1 };
        for (i, out) in p.seg_param.iter_mut().enumerate().take(count) {
            let s = &self.state.segments[i];
            if h.segmentation {
                // SAFETY: the bits view of the union, all of it zero so far.
                let f = unsafe { &mut out.segment_flags.fields };
                f.set_segment_reference_enabled(u16::from(s.reference.is_some()));
                f.set_segment_reference(u16::from(s.reference.unwrap_or(0)));
                f.set_segment_reference_skipped(u16::from(s.skip));
            }
            out.filter_level = h.levels(&self.state, i);
            [out.luma_ac_quant_scale, out.luma_dc_quant_scale, out.chroma_ac_quant_scale, out.chroma_dc_quant_scale] = h.quant(&self.state, i);
        }
        p
    }
}

impl VideoDecoder for Vp9Decoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        let before = self.frames.len();
        for frame in vp9::frames(&packet.data) {
            if !frame.is_empty() {
                self.frame(frame, packet.pts)?;
            }
        }
        // A packet shows one picture: its last shown frame (as libvpx shows it). Spatial layers
        // (SVC) put each size of a picture in one packet.
        if self.frames.len() > before + 1 {
            let last = self.frames.pop_back();
            self.frames.truncate(before);
            self.frames.extend(last);
        }
        Ok(())
    }

    fn receive_frame(&mut self) -> Result<Option<DecodedFrame>> {
        Ok(self.frames.pop_front())
    }

    fn flush(&mut self) {
        self.slots = [None; 8];
        self.gpu.release(|_| false);
        self.state = State::default();
        self.frames.clear();
    }
}
