//! AV1 through VA-API: profile 0 (4:2:0), 8- and 10-bit. Each frame's tiles go to the GPU with
//! the parameters VA-API wants filled in (see [`super::av1`] for where they come from); frames
//! come back from GPU surfaces as they're shown.
//!
//! Not fully tested yet: no AMD or Intel GPU with AV1 has run it (film grain included).

use std::collections::VecDeque;
use std::time::Duration;

use super::av1::{self, FrameHeader, HeaderContext, NUM_REF_FRAMES, SequenceHeader};
use super::h264::Bits;
use super::session::Gpu;
use super::sys::*;
use super::sys_ext::{VADecPictureParameterBufferAV1, VASliceParameterBufferAV1};
use crate::color::ColorInfo;
use crate::decode::{DecodedFrame, VideoDecoder};
use crate::demux::{Packet, StreamInfo};
use crate::nal::VuiColor;
use crate::{Error, Result};

/// A decoded frame a reference slot holds: the surface it was decoded into, the one shown
/// (with film grain, a second surface), and how it's shown.
#[derive(Clone, Copy, Debug)]
struct Stored {
    surface: VASurfaceID,
    display: VASurfaceID,
    rect: (u32, u32, u32, u32),
    color: ColorInfo,
}

/// The frame being decoded: its header, surfaces, and the tiles gathered so far.
struct Current {
    header: FrameHeader,
    surface: VASurfaceID,
    display: VASurfaceID,
    tiles: Vec<VASliceParameterBufferAV1>,
    data: Vec<u8>,
    pts: Duration,
}

pub struct Av1Decoder {
    gpu: Gpu,
    stream: StreamInfo,
    seq: Option<SequenceHeader>,
    state: av1::State,
    slots: [Option<Stored>; NUM_REF_FRAMES],
    current: Option<Current>,
    frames: VecDeque<DecodedFrame>,
    /// A frame header has been read for the frame now being decoded (SeenFrameHeader, 7.5):
    /// later copies of it are skipped.
    seen_frame_header: bool,
    /// 10-bit pictures as 16-bit samples (`OutputPrefs::ten_bit`), else 8-bit.
    ten_bit_out: bool,
    /// Pictures go to the app as DMA-BUF (`OutputPrefs::dmabuf`).
    export: bool,
}

impl Av1Decoder {
    pub fn new(stream: &StreamInfo, ten_bit_out: bool, dmabuf: bool) -> Result<Self> {
        let mut gpu = Gpu::open()?;
        if !gpu.display.decode_profiles().contains(&VAProfileAV1Profile0) {
            return Err(Error::Unsupported("AV1 on this GPU"));
        }
        let export = dmabuf && gpu.can_export();
        if export {
            gpu.set_exporting();
        }
        let mut decoder = Av1Decoder {
            gpu,
            stream: stream.clone(),
            seq: None,
            state: av1::State::default(),
            slots: [None; NUM_REF_FRAMES],
            current: None,
            frames: VecDeque::new(),
            seen_frame_header: false,
            ten_bit_out,
            export,
        };
        // An av1C record: four bytes, then the stream's configuration OBUs (its sequence header).
        if let Some(config) = stream.extradata.as_deref().filter(|c| c.len() > 4 && c[0] == 0x81) {
            for obu in av1::obus(&config[4..])? {
                if obu.kind == av1::OBU_SEQUENCE_HEADER {
                    decoder.sequence_header(obu.payload)?;
                }
            }
        }
        Ok(decoder)
    }

    fn sequence_header(&mut self, payload: &[u8]) -> Result<()> {
        let seq = av1::parse_sequence_header(payload)?;
        let c = &seq.color;
        if seq.profile != 0 || c.mono_chrome || !(c.subsampling_x && c.subsampling_y) {
            return Err(Error::Unsupported("AV1 other than 4:2:0 (profile 0) through VA-API"));
        }
        if c.bit_depth != 8 && c.bit_depth != 10 {
            return Err(Error::Unsupported("this AV1 bit depth through VA-API"));
        }
        self.seq = Some(seq);
        Ok(())
    }

    /// A config, context and surfaces for the sequence's largest frame, made again when that or
    /// the bit depth changes.
    fn session_for(&mut self, seq: &SequenceHeader) -> Result<()> {
        // The eight slots, each perhaps with a film grain copy, the frame being decoded (and
        // its copy), and two spare for the copy out.
        let count = if seq.film_grain_params_present { 2 * NUM_REF_FRAMES + 2 } else { NUM_REF_FRAMES } + 2 + 2;
        let ten_bit = seq.color.bit_depth == 10;
        if self.gpu.session((VAProfileAV1Profile0, seq.max_frame_width, seq.max_frame_height, count, ten_bit))? {
            self.slots = [None; NUM_REF_FRAMES];
            self.state = av1::State::default();
        }
        Ok(())
    }

    fn held(&self, surface: VASurfaceID) -> bool {
        self.slots.iter().flatten().any(|s| s.surface == surface || s.display == surface) || self.current.as_ref().is_some_and(|c| c.surface == surface || c.display == surface)
    }

    fn free_surface(&self) -> Result<VASurfaceID> {
        self.gpu.free_surface(|s| self.held(s)).ok_or_else(|| Error::Decode("VA-API: out of surfaces".into()))
    }

    fn temporal_unit(&mut self, data: &[u8], pts: Duration) -> Result<()> {
        for obu in av1::obus(data)? {
            // Only the operating point chosen (0): OBUs of other layers are dropped (7.5).
            if let (Some((temporal, spatial)), Some(seq)) = (obu.layer, &self.seq) {
                let idc = seq.operating_point_idc;
                if idc != 0 && (idc >> temporal & 1 == 0 || idc >> (spatial + 8) & 1 == 0) {
                    continue;
                }
            }
            match obu.kind {
                av1::OBU_SEQUENCE_HEADER => self.sequence_header(obu.payload)?,
                av1::OBU_TEMPORAL_DELIMITER => self.seen_frame_header = false,
                av1::OBU_FRAME_HEADER | av1::OBU_REDUNDANT_FRAME_HEADER => {
                    if !self.seen_frame_header {
                        self.frame_header(obu.payload, obu.layer, pts)?;
                    }
                }
                av1::OBU_FRAME => {
                    let at = self.frame_header(obu.payload, obu.layer, pts)?;
                    self.tile_group(&obu.payload[at..])?;
                }
                av1::OBU_TILE_GROUP => self.tile_group(obu.payload)?,
                _ => {}
            }
        }
        Ok(())
    }

    /// Reads a frame header; a shown existing frame is shown, any other frame begun. Returns
    /// where the header ends (byte aligned), for a frame OBU's tile group.
    fn frame_header(&mut self, payload: &[u8], layer: Option<(u32, u32)>, pts: Duration) -> Result<usize> {
        let seq = self.seq.clone().ok_or_else(|| Error::Decode("AV1: frame before any sequence header".into()))?;
        let mut b = Bits::named(payload, "AV1");
        let h = self.state.frame_header(&HeaderContext { seq: &seq, layer }, &mut b)?;
        while !b.position().is_multiple_of(8) {
            b.flag()?;
        }
        let end = b.position() / 8;
        if h.show_existing_frame {
            let shown = self.slots[h.frame_to_show_map_idx].ok_or_else(|| Error::Decode("AV1: shows a frame that isn't there".into()))?;
            self.state.update(&seq, &h);
            if h.frame_type == av1::FrameType::Key {
                self.slots = [Some(shown); NUM_REF_FRAMES];
            }
            let frame = self.gpu.output(shown.display, shown.rect, shown.color, pts, self.ten_bit_out, self.export)?;
            self.frames.push_back(frame);
            self.seen_frame_header = false;
            return Ok(end);
        }
        self.session_for(&seq)?;
        // The previous frame's tiles never all came: drop it.
        self.current = None;
        let surface = self.free_surface()?;
        self.current = Some(Current { header: h, surface, display: surface, tiles: Vec::new(), data: Vec::new(), pts });
        if self.current.as_ref().is_some_and(|c| c.header.film_grain.apply_grain) {
            let display = self.free_surface()?;
            if let Some(c) = self.current.as_mut() {
                c.display = display;
            }
        }
        self.seen_frame_header = true;
        Ok(end)
    }

    fn tile_group(&mut self, payload: &[u8]) -> Result<()> {
        let Some(c) = self.current.as_mut() else { return Ok(()) };
        let (tiles, last) = av1::tile_group(&c.header.tiles, payload)?;
        let base = c.data.len();
        c.data.extend_from_slice(payload);
        let (start, end) = (tiles.first().map_or(0, |t| t.row * c.header.tiles.cols + t.col), tiles.last().map_or(0, |t| t.row * c.header.tiles.cols + t.col));
        for t in tiles {
            // SAFETY: a C struct of numbers; zero is a valid value for all of it.
            let mut p: VASliceParameterBufferAV1 = unsafe { std::mem::zeroed() };
            p.slice_data_size = t.size as u32;
            p.slice_data_offset = (base + t.offset) as u32;
            p.slice_data_flag = VA_SLICE_DATA_FLAG_ALL;
            p.tile_row = t.row as u16;
            p.tile_column = t.col as u16;
            p.tg_start = start as u16;
            p.tg_end = end as u16;
            c.tiles.push(p);
        }
        if last {
            self.finish_frame()?;
        }
        Ok(())
    }

    fn picture_params(&self, seq: &SequenceHeader, c: &Current) -> VADecPictureParameterBufferAV1 {
        let h = &c.header;
        // SAFETY: a C struct of numbers and one pointer; zero (null) is valid for all of it.
        let mut p: VADecPictureParameterBufferAV1 = unsafe { std::mem::zeroed() };
        p.profile = seq.profile as u8;
        p.order_hint_bits_minus_1 = seq.order_hint_bits.saturating_sub(1) as u8;
        p.bit_depth_idx = match seq.color.bit_depth {
            8 => 0,
            10 => 1,
            _ => 2,
        };
        p.matrix_coefficients = seq.color.matrix_coefficients as u8;
        let col = &seq.color;
        // SAFETY: the bits views of the unions, all of them zero so far.
        unsafe {
            let f = &mut p.seq_info_fields.fields;
            f.set_still_picture(u32::from(seq.still_picture));
            f.set_use_128x128_superblock(u32::from(seq.use_128x128_superblock));
            f.set_enable_filter_intra(u32::from(seq.enable_filter_intra));
            f.set_enable_intra_edge_filter(u32::from(seq.enable_intra_edge_filter));
            f.set_enable_interintra_compound(u32::from(seq.enable_interintra_compound));
            f.set_enable_masked_compound(u32::from(seq.enable_masked_compound));
            f.set_enable_dual_filter(u32::from(seq.enable_dual_filter));
            f.set_enable_order_hint(u32::from(seq.enable_order_hint));
            f.set_enable_jnt_comp(u32::from(seq.enable_jnt_comp));
            f.set_enable_cdef(u32::from(seq.enable_cdef));
            f.set_mono_chrome(u32::from(col.mono_chrome));
            f.set_color_range(u32::from(col.color_range));
            f.set_subsampling_x(u32::from(col.subsampling_x));
            f.set_subsampling_y(u32::from(col.subsampling_y));
            f.set_chroma_sample_position(col.chroma_sample_position);
            f.set_film_grain_params_present(u32::from(seq.film_grain_params_present));
        }
        p.current_frame = c.surface;
        // Only a frame with film grain has a separate picture to show (va_dec_av1.h).
        p.current_display_picture = if h.film_grain.apply_grain { c.display } else { VA_INVALID_SURFACE };
        p.frame_width_minus1 = (h.upscaled_width - 1) as u16;
        p.frame_height_minus1 = (h.frame_height - 1) as u16;
        for (slot, s) in p.ref_frame_map.iter_mut().zip(&self.slots) {
            *slot = s.map_or(VA_INVALID_SURFACE, |s| s.surface);
        }
        for (slot, i) in p.ref_frame_idx.iter_mut().zip(h.ref_frame_idx) {
            *slot = i as u8;
        }
        p.primary_ref_frame = h.primary_ref_frame as u8;
        p.order_hint = h.order_hint as u8;
        let s = &h.segmentation;
        // SAFETY: as above.
        unsafe {
            let f = &mut p.seg_info.segment_info_fields.bits;
            f.set_enabled(u32::from(s.enabled));
            f.set_update_map(u32::from(s.update_map));
            f.set_temporal_update(u32::from(s.temporal_update));
            f.set_update_data(u32::from(s.update_data));
        }
        if s.enabled {
            p.seg_info.feature_data = s.feature_data;
            p.seg_info.feature_mask = s.feature_mask;
        }
        let g = &h.film_grain;
        if g.apply_grain {
            let fg = &mut p.film_grain_info;
            // SAFETY: as above.
            unsafe {
                let f = &mut fg.film_grain_info_fields.bits;
                f.set_apply_grain(1);
                f.set_chroma_scaling_from_luma(u32::from(g.chroma_scaling_from_luma));
                f.set_grain_scaling_minus_8(g.grain_scaling_minus_8);
                f.set_ar_coeff_lag(g.ar_coeff_lag);
                f.set_ar_coeff_shift_minus_6(g.ar_coeff_shift_minus_6);
                f.set_grain_scale_shift(g.grain_scale_shift);
                f.set_overlap_flag(u32::from(g.overlap_flag));
                f.set_clip_to_restricted_range(u32::from(g.clip_to_restricted_range));
            }
            fg.grain_seed = g.grain_seed as u16;
            fg.num_y_points = g.num_y_points as u8;
            fg.point_y_value = g.point_y_value;
            fg.point_y_scaling = g.point_y_scaling;
            fg.num_cb_points = g.num_cb_points as u8;
            fg.point_cb_value = g.point_cb_value;
            fg.point_cb_scaling = g.point_cb_scaling;
            fg.num_cr_points = g.num_cr_points as u8;
            fg.point_cr_value = g.point_cr_value;
            fg.point_cr_scaling = g.point_cr_scaling;
            fg.ar_coeffs_y = g.ar_coeffs_y;
            fg.ar_coeffs_cb = g.ar_coeffs_cb;
            fg.ar_coeffs_cr = g.ar_coeffs_cr;
            fg.cb_mult = g.cb_mult as u8;
            fg.cb_luma_mult = g.cb_luma_mult as u8;
            fg.cb_offset = g.cb_offset as u16;
            fg.cr_mult = g.cr_mult as u8;
            fg.cr_luma_mult = g.cr_luma_mult as u8;
            fg.cr_offset = g.cr_offset as u16;
        }
        let t = &h.tiles;
        p.tile_cols = t.cols as u8;
        p.tile_rows = t.rows as u8;
        for (slot, w) in p.width_in_sbs_minus_1.iter_mut().zip(&t.col_sbs) {
            *slot = (w - 1) as u16;
        }
        for (slot, w) in p.height_in_sbs_minus_1.iter_mut().zip(&t.row_sbs) {
            *slot = (w - 1) as u16;
        }
        p.context_update_tile_id = t.context_update_tile_id as u16;
        // SAFETY: as above.
        unsafe {
            let f = &mut p.pic_info_fields.bits;
            f.set_frame_type(h.frame_type.number());
            f.set_show_frame(u32::from(h.show_frame));
            f.set_showable_frame(u32::from(h.showable_frame));
            f.set_error_resilient_mode(u32::from(h.error_resilient_mode));
            f.set_disable_cdf_update(u32::from(h.disable_cdf_update));
            f.set_allow_screen_content_tools(u32::from(h.allow_screen_content_tools));
            f.set_force_integer_mv(u32::from(h.force_integer_mv));
            f.set_allow_intrabc(u32::from(h.allow_intrabc));
            f.set_use_superres(u32::from(h.use_superres));
            f.set_allow_high_precision_mv(u32::from(h.allow_high_precision_mv));
            f.set_is_motion_mode_switchable(u32::from(h.is_motion_mode_switchable));
            f.set_use_ref_frame_mvs(u32::from(h.use_ref_frame_mvs));
            f.set_disable_frame_end_update_cdf(u32::from(h.disable_frame_end_update_cdf));
            f.set_uniform_tile_spacing_flag(u32::from(t.uniform));
            f.set_allow_warped_motion(u32::from(h.allow_warped_motion));
        }
        p.superres_scale_denominator = h.superres_denom as u8;
        p.interp_filter = h.interpolation_filter as u8;
        p.filter_level = [h.loop_filter_level[0] as u8, h.loop_filter_level[1] as u8];
        p.filter_level_u = h.loop_filter_level[2] as u8;
        p.filter_level_v = h.loop_filter_level[3] as u8;
        // SAFETY: as above.
        unsafe {
            let f = &mut p.loop_filter_info_fields.bits;
            f.set_sharpness_level(h.loop_filter_sharpness as u8);
            f.set_mode_ref_delta_enabled(u8::from(h.loop_filter_delta_enabled));
            f.set_mode_ref_delta_update(u8::from(h.loop_filter_delta_update));
        }
        p.ref_deltas = h.loop_filter_deltas.ref_deltas;
        p.mode_deltas = h.loop_filter_deltas.mode_deltas;
        p.base_qindex = h.base_q_idx as u8;
        p.y_dc_delta_q = h.delta_q_y_dc as i8;
        p.u_dc_delta_q = h.delta_q_u_dc as i8;
        p.u_ac_delta_q = h.delta_q_u_ac as i8;
        p.v_dc_delta_q = h.delta_q_v_dc as i8;
        p.v_ac_delta_q = h.delta_q_v_ac as i8;
        // SAFETY: as above.
        unsafe {
            let f = &mut p.qmatrix_fields.bits;
            f.set_using_qmatrix(u16::from(h.using_qmatrix));
            if h.using_qmatrix {
                f.set_qm_y(h.qm_y as u16);
                f.set_qm_u(h.qm_u as u16);
                f.set_qm_v(h.qm_v as u16);
            }
            let f = &mut p.mode_control_fields.bits;
            f.set_delta_q_present_flag(u32::from(h.delta_q_present));
            f.set_log2_delta_q_res(h.delta_q_res);
            f.set_delta_lf_present_flag(u32::from(h.delta_lf_present));
            f.set_log2_delta_lf_res(h.delta_lf_res);
            f.set_delta_lf_multi(u32::from(h.delta_lf_multi));
            f.set_tx_mode(h.tx_mode);
            f.set_reference_select(u32::from(h.reference_select));
            f.set_reduced_tx_set_used(u32::from(h.reduced_tx_set));
            f.set_skip_mode_present(u32::from(h.skip_mode_present));
        }
        p.cdef_damping_minus_3 = h.cdef_damping_minus_3 as u8;
        p.cdef_bits = h.cdef_bits as u8;
        // Primary strength in bits 2-5, the secondary as coded (3 meaning 4) in bits 0-1.
        p.cdef_y_strengths = h.cdef_y.map(|(pri, sec)| (pri << 2 | sec) as u8);
        p.cdef_uv_strengths = h.cdef_uv.map(|(pri, sec)| (pri << 2 | sec) as u8);
        // SAFETY: as above.
        unsafe {
            let f = &mut p.loop_restoration_fields.bits;
            f.set_yframe_restoration_type(h.restoration_type[0] as u16);
            f.set_cbframe_restoration_type(h.restoration_type[1] as u16);
            f.set_crframe_restoration_type(h.restoration_type[2] as u16);
            f.set_lr_unit_shift(h.lr_unit_shift as u16);
            f.set_lr_uv_shift(h.lr_uv_shift as u16);
        }
        for (wm, gm) in p.wm.iter_mut().zip(&h.global_motion) {
            wm.wmtype = gm.kind;
            wm.wmmat[..6].copy_from_slice(&gm.params);
            wm.invalid = u8::from(!av1::warp_valid(&gm.params));
        }
        p
    }

    /// Ends the frame: its buffers to the GPU, decoded, the slots updated, and the frame shown
    /// if it's to be.
    fn finish_frame(&mut self) -> Result<()> {
        let Some(mut c) = self.current.take() else { return Ok(()) };
        self.seen_frame_header = false;
        let seq = self.seq.clone().ok_or_else(|| Error::Decode("AV1: no sequence header".into()))?;
        let mut params = self.picture_params(&seq, &c);
        self.gpu.begin(c.surface)?;
        let rendered = (|| {
            let mut buffers = self.gpu.buffers();
            buffers.add(VAPictureParameterBufferType, &mut params)?;
            buffers.add_array(VASliceParameterBufferType, &mut c.tiles)?;
            buffers.add_bytes(VASliceDataBufferType, &c.data)?;
            self.gpu.render(buffers)
        })();
        let ended = self.gpu.end();
        rendered.and(ended)?;
        let h = &c.header;
        let c_cfg = &seq.color;
        let vui = VuiColor { primaries: c_cfg.color_primaries as u8, transfer: c_cfg.transfer_characteristics as u8, matrix: c_cfg.matrix_coefficients as u8, full_range: c_cfg.color_range };
        let (w, hh) = (h.upscaled_width & !1, h.frame_height & !1);
        let color = ColorInfo::resolve(&self.stream, Some(vui), hh);
        let stored = Stored { surface: c.surface, display: c.display, rect: (0, 0, w, hh), color };
        self.state.update(&seq, h);
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if h.refresh_frame_flags >> i & 1 == 1 {
                *slot = Some(stored);
            }
        }
        if h.show_frame {
            let frame = self.gpu.output(stored.display, stored.rect, stored.color, c.pts, self.ten_bit_out, self.export)?;
            self.frames.push_back(frame);
        }
        Ok(())
    }
}

impl VideoDecoder for Av1Decoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        if packet.data.is_empty() {
            return Ok(());
        }
        let result = self.temporal_unit(&packet.data, packet.pts);
        if result.is_err() {
            self.current = None;
            self.seen_frame_header = false;
        }
        result
    }

    fn receive_frame(&mut self) -> Result<Option<DecodedFrame>> {
        Ok(self.frames.pop_front())
    }

    fn flush(&mut self) {
        self.current = None;
        self.slots = [None; NUM_REF_FRAMES];
        self.state = av1::State::default();
        self.frames.clear();
        self.seen_frame_header = false;
    }

    fn send_eof(&mut self) {
        // Every shown frame is output as it's decoded; nothing waits.
        self.current = None;
    }
}
