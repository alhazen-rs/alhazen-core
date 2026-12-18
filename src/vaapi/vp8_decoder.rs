//! VP8 through VA-API.

use std::collections::VecDeque;
use std::time::Duration;

use super::session::Gpu;
use super::sys::*;
use super::vp8::{self, CopyFrom, Header, State};
use crate::color::ColorInfo;
use crate::decode::{ColorMatrix, DecodedFrame, VideoDecoder};
use crate::demux::Packet;
use crate::{Error, Result};

/// The pictures later ones are predicted from.
#[derive(Clone, Copy)]
struct References {
    last: VASurfaceID,
    golden: VASurfaceID,
    alt: VASurfaceID,
}

impl References {
    /// After a picture is decoded into `surface`. Altref is copied before golden, so "golden from
    /// altref" sees the new one (RFC 6386's `swap_frame_buffers`).
    fn update(self, h: &Header, surface: VASurfaceID) -> References {
        let mut r = self;
        match h.copy_alt {
            CopyFrom::Nothing => {}
            CopyFrom::Last => r.alt = r.last,
            CopyFrom::Other => r.alt = r.golden,
        }
        match h.copy_golden {
            CopyFrom::Nothing => {}
            CopyFrom::Last => r.golden = r.last,
            CopyFrom::Other => r.golden = r.alt,
        }
        if h.refresh_golden {
            r.golden = surface;
        }
        if h.refresh_alt {
            r.alt = surface;
        }
        if h.refresh_last {
            r.last = surface;
        }
        r
    }

    fn holds(&self, s: VASurfaceID) -> bool {
        s == self.last || s == self.golden || s == self.alt
    }
}

pub struct Vp8Decoder {
    gpu: Gpu,
    state: State,
    refs: Option<References>,
    frames: VecDeque<DecodedFrame>,
    /// Pictures go to the app as DMA-BUF (`OutputPrefs::dmabuf`).
    export: bool,
}

// SAFETY: the display and every id belong to this decoder alone, used from one thread at a time.
unsafe impl Send for Vp8Decoder {}

impl Vp8Decoder {
    pub fn new(dmabuf: bool) -> Result<Self> {
        let mut gpu = Gpu::open()?;
        let export = dmabuf && gpu.can_export();
        if export {
            gpu.set_exporting();
        }
        if !gpu.display.decode_profiles().contains(&VAProfileVP8Version0_3) {
            return Err(Error::Unsupported("VP8 on this GPU"));
        }
        Ok(Vp8Decoder { gpu, state: State::default(), refs: None, frames: VecDeque::new(), export })
    }

    fn decode(&mut self, data: &[u8], pts: Duration) -> Result<()> {
        // Checked before parsing: what an inter frame carries over needs a keyframe first.
        if data[0] & 1 == 1 && self.refs.is_none() {
            return Err(Error::Decode("VP8: no keyframe yet".into()));
        }
        let h = vp8::parse(data, &mut self.state)?;
        let (w, ht) = (self.state.width, self.state.height);
        // Three references, the picture being decoded, and one spare.
        if self.gpu.session((VAProfileVP8Version0_3, w.next_multiple_of(16), ht.next_multiple_of(16), 5, false))? {
            self.refs = None;
        }
        let refs = self.refs;
        let surface = self.gpu.free_surface(|s| refs.is_some_and(|r| r.holds(s))).ok_or_else(|| Error::Decode("VA-API: out of surfaces".into()))?;

        let body = &data[h.data_offset..];
        let mut buffers = self.gpu.buffers();
        buffers.add(VAPictureParameterBufferType, &mut self.picture_params(&h))?;
        buffers.add(VAProbabilityBufferType, &mut VAProbabilityDataBufferVP8 { dct_coeff_probs: h.probs.coeff, va_reserved: [0; 4] })?;
        let quant = core::array::from_fn(|i| h.quant(&self.state, i));
        buffers.add(VAIQMatrixBufferType, &mut VAIQMatrixBufferVP8 { quantization_index: quant, va_reserved: [0; 4] })?;
        buffers.add(VASliceParameterBufferType, &mut slice_params(&h, body.len()))?;
        buffers.add_bytes(VASliceDataBufferType, body)?;
        self.gpu.decode(surface, buffers)?;

        if h.show {
            // VP8 is always BT.601 studio range (RFC 6386 9.2).
            let frame = self.gpu.output(surface, (0, 0, w, ht), ColorInfo::sdr(ColorMatrix::Bt601, false), pts, false, self.export)?;
            self.frames.push_back(frame);
        }
        // A keyframe goes into all three.
        let before = refs.unwrap_or(References { last: surface, golden: surface, alt: surface });
        self.refs = Some(before.update(&h, surface));
        Ok(())
    }

    fn picture_params(&self, h: &Header) -> VAPictureParameterBufferVP8 {
        let s = &self.state;
        // SAFETY: a C struct of numbers; zero is a valid value for all of it.
        let mut p: VAPictureParameterBufferVP8 = unsafe { std::mem::zeroed() };
        p.frame_width = s.width;
        p.frame_height = s.height;
        let refs = self.refs.filter(|_| !h.key).unwrap_or(References { last: VA_INVALID_SURFACE, golden: VA_INVALID_SURFACE, alt: VA_INVALID_SURFACE });
        p.last_ref_frame = refs.last;
        p.golden_ref_frame = refs.golden;
        p.alt_ref_frame = refs.alt;
        p.out_of_loop_frame = VA_INVALID_SURFACE;
        // SAFETY: the bits view of the union, all of it zero so far.
        let f = unsafe { &mut p.pic_fields.bits };
        // As in the frame tag: 0 is a keyframe.
        f.set_key_frame(u32::from(!h.key));
        f.set_version(u32::from(h.version));
        f.set_segmentation_enabled(u32::from(h.segmentation));
        f.set_update_mb_segmentation_map(u32::from(h.update_map));
        f.set_update_segment_feature_data(u32::from(h.update_data));
        f.set_filter_type(u32::from(h.simple_filter));
        f.set_sharpness_level(h.sharpness);
        f.set_loop_filter_adj_enable(u32::from(h.delta_enabled));
        f.set_mode_ref_lf_delta_update(u32::from(h.delta_update));
        f.set_sign_bias_golden(u32::from(s.sign_bias_golden));
        f.set_sign_bias_alternate(u32::from(s.sign_bias_alt));
        f.set_mb_no_coeff_skip(u32::from(h.skip));
        f.set_loop_filter_disable(u32::from(h.filter_level == 0));
        p.mb_segment_tree_probs = h.tree_probs;
        p.loop_filter_level = core::array::from_fn(|i| h.level(s, i));
        p.loop_filter_deltas_ref_frame = s.ref_deltas.map(|d| d as i8);
        p.loop_filter_deltas_mode = s.mode_deltas.map(|d| d as i8);
        p.prob_skip_false = h.prob_skip;
        p.prob_intra = h.prob_intra;
        p.prob_last = h.prob_last;
        p.prob_gf = h.prob_golden;
        // Keyframes have mode probabilities of their own, which are fixed (11.2).
        p.y_mode_probs = if h.key { [145, 156, 163, 128] } else { h.probs.y_mode };
        p.uv_mode_probs = if h.key { [142, 114, 183] } else { h.probs.uv_mode };
        p.mv_probs = h.probs.mv;
        let (range, value, count, _) = h.position;
        p.bool_coder_ctx = VABoolCoderContextVPX { range, value, count };
        p
    }
}

fn slice_params(h: &Header, size: usize) -> VASliceParameterBufferVP8 {
    // SAFETY: a C struct of numbers; zero is a valid value for all of it.
    let mut p: VASliceParameterBufferVP8 = unsafe { std::mem::zeroed() };
    p.slice_data_size = size as u32;
    p.slice_data_flag = VA_SLICE_DATA_FLAG_ALL;
    p.macroblock_offset = h.position.3 as u32;
    p.num_of_partitions = h.partitions.len() as u8;
    for (slot, n) in p.partition_size.iter_mut().zip(&h.partitions) {
        *slot = *n;
    }
    p
}

impl VideoDecoder for Vp8Decoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        // An empty packet is a dropped frame: the last one stays.
        if packet.data.is_empty() {
            return Ok(());
        }
        self.decode(&packet.data, packet.pts)
    }

    fn receive_frame(&mut self) -> Result<Option<DecodedFrame>> {
        Ok(self.frames.pop_front())
    }

    fn flush(&mut self) {
        self.refs = None;
        self.state = State::default();
        self.frames.clear();
    }
}
