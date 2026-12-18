//! HEVC through VA-API: Main and Main 10. Each picture's slice segments go to the GPU with the
//! parameters VA-API wants filled in (see [`super::hevc`] for where they come from); pictures
//! come back from GPU surfaces in display order.

use std::collections::VecDeque;
use std::time::Duration;

use super::hevc::{self, Dpb, NalHeader, Picture, Pps, RefSets, Reference, SliceHeader, SliceType, Sps};
use super::session::Gpu;
use super::sys::*;
use super::sys_ext::{
    VA_PICTURE_HEVC_INVALID, VA_PICTURE_HEVC_LONG_TERM_REFERENCE, VA_PICTURE_HEVC_RPS_LT_CURR, VA_PICTURE_HEVC_RPS_ST_CURR_AFTER, VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE, VAIQMatrixBufferHEVC, VAPictureHEVC,
    VAPictureParameterBufferHEVC, VASliceParameterBufferHEVC,
};
use crate::color::ColorInfo;
use crate::decode::{DecodedFrame, VideoDecoder};
use crate::demux::{Packet, StreamInfo};
use crate::nal::{AnnexB, ParamSetFormat};
use crate::{Error, Result};

/// The picture being decoded. Its buffers go to the GPU when it ends, once it's known which
/// slice is the last and whether any is a B or P slice.
struct Current {
    sps: Sps,
    pps: Pps,
    /// The last independent slice segment's header, which dependent ones take theirs from.
    header: SliceHeader,
    /// The first slice segment's, for the picture's parameters.
    first: SliceHeader,
    surface: VASurfaceID,
    poc: i32,
    pts: Duration,
    sets: RefSets,
    /// ReferenceFrames: every reference picture in the buffer, with its VA-API flags.
    references: Vec<VAPictureHEVC>,
    slices: Vec<(VASliceParameterBufferHEVC, Vec<u8>)>,
}

pub struct HevcDecoder {
    gpu: Gpu,
    annexb: Option<AnnexB>,
    stream: StreamInfo,
    sps: Vec<Option<Sps>>,
    pps: Vec<Option<Pps>>,
    dpb: Dpb,
    current: Option<Current>,
    frames: VecDeque<DecodedFrame>,
    scratch: Vec<u8>,
    /// 10-bit pictures as 16-bit samples (`OutputPrefs::ten_bit`), else 8-bit.
    ten_bit_out: bool,
    /// Pictures go to the app as DMA-BUF (`OutputPrefs::dmabuf`).
    export: bool,
    /// The next picture starts a coded video sequence: the stream's first, or the first after an
    /// end of sequence. Until an IRAP picture comes, nothing can be decoded.
    new_sequence: bool,
    /// The last IRAP picture started a sequence, so the RASL pictures after it refer to
    /// pictures that aren't there: they're skipped (8.1.3).
    skip_rasl: bool,
    /// Slices of a picture that isn't decoded (a skipped RASL picture), until the next picture.
    skipping: bool,
}

impl HevcDecoder {
    pub fn new(stream: &StreamInfo, ten_bit_out: bool, dmabuf: bool) -> Result<Self> {
        let mut gpu = Gpu::open()?;
        let have = gpu.display.decode_profiles();
        if !have.contains(&VAProfileHEVCMain) {
            return Err(Error::Unsupported("HEVC on this GPU"));
        }
        let export = dmabuf && gpu.can_export();
        if export {
            gpu.set_exporting();
        }
        let annexb = stream.extradata.as_deref().and_then(|c| AnnexB::from_config(ParamSetFormat::Hvcc, c));
        Ok(HevcDecoder {
            gpu,
            annexb,
            stream: stream.clone(),
            sps: vec![None; 16],
            pps: vec![None; 64],
            dpb: Dpb::default(),
            current: None,
            frames: VecDeque::new(),
            scratch: Vec::new(),
            ten_bit_out,
            export,
            new_sequence: true,
            skip_rasl: false,
            skipping: false,
        })
    }

    /// A config, context and surfaces for `sps`, made again when the stream's size or depth
    /// changes.
    fn session_for(&mut self, sps: &Sps) -> Result<()> {
        if !sps.is_main() || sps.chroma_format_idc != 1 || sps.separate_colour_plane {
            return Err(Error::Unsupported("HEVC other than Main and Main 10 through VA-API"));
        }
        let profile = match (sps.bit_depth_luma, sps.bit_depth_chroma) {
            (8, 8) => VAProfileHEVCMain,
            (10, 10) if self.gpu.display.decode_profiles().contains(&VAProfileHEVCMain10) => VAProfileHEVCMain10,
            _ => return Err(Error::Unsupported("this HEVC bit depth on this GPU")),
        };
        // The buffer, the picture being decoded, and two spare for the copy out.
        let count = sps.max_dec_pic_buffering_minus1 as usize + 1 + 3;
        if self.gpu.session((profile, sps.width, sps.height, count, profile == VAProfileHEVCMain10))? {
            self.dpb.clear();
        }
        Ok(())
    }

    fn handle_nal(&mut self, nal: &[u8], pts: Duration) -> Result<()> {
        let Some(header) = NalHeader::parse(nal) else { return Ok(()) };
        if header.layer != 0 {
            return Ok(()); // other layers (multilayer extensions) aren't decoded
        }
        match header.kind {
            hevc::SPS => {
                let sps = hevc::parse_sps(&super::h264::unescape(&nal[2..]))?;
                let id = sps.id as usize;
                self.sps[id] = Some(sps);
            }
            hevc::PPS => {
                let pps = hevc::parse_pps(&super::h264::unescape(&nal[2..]))?;
                let id = pps.id as usize;
                self.pps[id] = Some(pps);
            }
            hevc::EOS => {
                self.finish_picture()?;
                let rest = self.dpb.flush();
                self.output(&rest)?;
                self.new_sequence = true;
            }
            _ if header.is_slice() => self.slice(nal, pts)?,
            _ => {}
        }
        Ok(())
    }

    fn slice(&mut self, nal: &[u8], pts: Duration) -> Result<()> {
        let previous = self.current.as_ref().map(|c| &c.header);
        let sh = hevc::parse_slice_header(nal, &self.sps, &self.pps, previous)?;
        if sh.first_in_picture {
            self.finish_picture()?;
            self.skipping = !self.start_picture(&sh, pts)?;
        }
        if self.skipping || self.current.is_none() {
            return Ok(()); // a picture not decoded, or one whose start is missing
        }
        self.add_slice(sh, nal)
    }

    /// Starts the picture `sh` begins. False if it's one not decoded.
    fn start_picture(&mut self, sh: &SliceHeader, pts: Duration) -> Result<bool> {
        let n = sh.nal;
        if self.new_sequence && !n.is_irap() {
            return Ok(false); // nothing to refer to yet
        }
        if n.is_rasl() && self.skip_rasl {
            return Ok(false);
        }
        let pps = self.pps[sh.pps_id as usize].clone().ok_or_else(|| Error::Decode("HEVC: PPS missing".into()))?;
        let sps = self.sps[pps.sps_id as usize].clone().ok_or_else(|| Error::Decode("HEVC: SPS missing".into()))?;
        self.session_for(&sps)?;
        // NoRaslOutputFlag: IDR and BLA pictures always start a sequence; a CRA picture does
        // when it's the first, or the first after an end of sequence.
        let no_rasl_output = n.is_irap() && (n.is_idr() || n.is_bla() || self.new_sequence);
        let first_of_stream = self.new_sequence;
        self.new_sequence = false;
        if n.is_irap() {
            self.skip_rasl = no_rasl_output;
        }
        let poc = self.dpb.poc(&sps, sh, no_rasl_output);
        let sets = self.dpb.apply_rps(&sps, sh, poc);
        let shown = self.dpb.before_picture(&sps, no_rasl_output && !first_of_stream, sh.no_output_of_prior_pics);
        self.output(&shown)?;
        let surface = match self.gpu.free_surface(|s| self.dpb.holds(s)) {
            Some(s) => s,
            None => {
                // Every surface held: show what's waiting, and use what's freed.
                let flushed = self.dpb.flush();
                self.output(&flushed)?;
                self.gpu.free_surface(|s| self.dpb.holds(s)).ok_or_else(|| Error::Decode("VA-API: out of surfaces".into()))?
            }
        };
        let flag = |s: VASurfaceID, set: &[Option<VASurfaceID>], f: u32| if set.contains(&Some(s)) { f } else { 0 };
        let references = self
            .dpb
            .pictures
            .iter()
            .filter(|p| p.reference != Reference::None)
            .take(15)
            .map(|p| {
                let long = if p.reference == Reference::Long { VA_PICTURE_HEVC_LONG_TERM_REFERENCE } else { 0 };
                let flags = long | flag(p.surface, &sets.before, VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE) | flag(p.surface, &sets.after, VA_PICTURE_HEVC_RPS_ST_CURR_AFTER) | flag(p.surface, &sets.long, VA_PICTURE_HEVC_RPS_LT_CURR);
                VAPictureHEVC { picture_id: p.surface, pic_order_cnt: p.poc, flags, va_reserved: [0; 4] }
            })
            .collect();
        self.current = Some(Current { sps, pps, header: sh.clone(), first: sh.clone(), surface, poc, pts, sets, references, slices: Vec::new() });
        Ok(true)
    }

    fn add_slice(&mut self, sh: SliceHeader, nal: &[u8]) -> Result<()> {
        let current = self.current.as_mut().ok_or_else(|| Error::Decode("VA-API: slice outside a picture".into()))?;
        let (l0, l1) = Dpb::ref_lists(&current.sets, &sh);
        let index = |s: &Option<VASurfaceID>| s.and_then(|s| current.references.iter().position(|r| r.picture_id == s)).map_or(0xff, |i| i as u8);
        // SAFETY: a C struct of numbers; zero is a valid value for all of it.
        let mut p: VASliceParameterBufferHEVC = unsafe { std::mem::zeroed() };
        p.slice_data_size = nal.len() as u32;
        p.slice_data_offset = 0;
        p.slice_data_flag = VA_SLICE_DATA_FLAG_ALL;
        p.slice_data_byte_offset = sh.data_offset as u32;
        p.slice_segment_address = sh.segment_address;
        p.RefPicList = [[0xff; 15]; 2];
        for (slot, s) in p.RefPicList[0].iter_mut().zip(&l0) {
            *slot = index(s);
        }
        for (slot, s) in p.RefPicList[1].iter_mut().zip(&l1) {
            *slot = index(s);
        }
        // SAFETY: the bits view of the union, all of it zero so far.
        unsafe {
            let f = &mut p.LongSliceFlags.fields;
            f.set_dependent_slice_segment_flag(u32::from(sh.dependent));
            f.set_slice_type(sh.slice_type.number());
            f.set_color_plane_id(sh.colour_plane_id);
            f.set_slice_sao_luma_flag(u32::from(sh.sao_luma));
            f.set_slice_sao_chroma_flag(u32::from(sh.sao_chroma));
            f.set_mvd_l1_zero_flag(u32::from(sh.mvd_l1_zero));
            f.set_cabac_init_flag(u32::from(sh.cabac_init));
            f.set_slice_temporal_mvp_enabled_flag(u32::from(sh.temporal_mvp));
            f.set_slice_deblocking_filter_disabled_flag(u32::from(sh.deblocking_disabled));
            f.set_collocated_from_l0_flag(u32::from(sh.collocated_from_l0));
            f.set_slice_loop_filter_across_slices_enabled_flag(u32::from(sh.loop_filter_across_slices));
        }
        p.collocated_ref_idx = if sh.temporal_mvp { sh.collocated_ref_idx as u8 } else { 0xff };
        p.num_ref_idx_l0_active_minus1 = sh.num_ref_idx_l0_active.saturating_sub(1) as u8;
        p.num_ref_idx_l1_active_minus1 = sh.num_ref_idx_l1_active.saturating_sub(1) as u8;
        p.slice_qp_delta = sh.qp_delta as i8;
        p.slice_cb_qp_offset = sh.cb_qp_offset as i8;
        p.slice_cr_qp_offset = sh.cr_qp_offset as i8;
        p.slice_beta_offset_div2 = sh.beta_offset_div2 as i8;
        p.slice_tc_offset_div2 = sh.tc_offset_div2 as i8;
        if let Some(w) = &sh.weights {
            p.luma_log2_weight_denom = w.luma_log2_denom as u8;
            p.delta_chroma_log2_weight_denom = (w.chroma_log2_denom as i32 - w.luma_log2_denom as i32) as i8;
            for (i, e) in w.l0.iter().enumerate().take(15) {
                (p.delta_luma_weight_l0[i], p.luma_offset_l0[i]) = luma_weight(e);
                (p.delta_chroma_weight_l0[i], p.ChromaOffsetL0[i]) = chroma_weight(e, w.chroma_log2_denom);
            }
            for (i, e) in w.l1.iter().enumerate().take(15) {
                (p.delta_luma_weight_l1[i], p.luma_offset_l1[i]) = luma_weight(e);
                (p.delta_chroma_weight_l1[i], p.ChromaOffsetL1[i]) = chroma_weight(e, w.chroma_log2_denom);
            }
        }
        p.five_minus_max_num_merge_cand = (5 - sh.max_num_merge_cand) as u8;
        p.num_entry_point_offsets = sh.num_entry_points as u16;
        p.entry_offset_to_subset_array = 0;
        p.slice_data_num_emu_prevn_bytes = sh.header_emulation_bytes as u16;
        current.slices.push((p, nal.to_vec()));
        if !sh.dependent {
            current.header = sh;
        }
        Ok(())
    }

    fn picture_params(c: &Current) -> VAPictureParameterBufferHEVC {
        let (sps, pps, sh) = (&c.sps, &c.pps, &c.first);
        // SAFETY: a C struct of numbers; zero is a valid value for all of it.
        let mut p: VAPictureParameterBufferHEVC = unsafe { std::mem::zeroed() };
        p.CurrPic = VAPictureHEVC { picture_id: c.surface, pic_order_cnt: c.poc, flags: 0, va_reserved: [0; 4] };
        p.ReferenceFrames = [VAPictureHEVC { picture_id: VA_INVALID_SURFACE, pic_order_cnt: 0, flags: VA_PICTURE_HEVC_INVALID, va_reserved: [0; 4] }; 15];
        for (slot, r) in p.ReferenceFrames.iter_mut().zip(&c.references) {
            *slot = *r;
        }
        p.pic_width_in_luma_samples = sps.width as u16;
        p.pic_height_in_luma_samples = sps.height as u16;
        let pcm = sps.pcm.unwrap_or(hevc::Pcm { bit_depth_luma: 1, bit_depth_chroma: 1, log2_min_size_minus3: 0, log2_diff_max_min_size: 0, loop_filter_disabled: false });
        let types = || c.slices.iter().map(|(s, _)| unsafe { s.LongSliceFlags.fields.slice_type() });
        // SAFETY: the bits views of the unions, all of them zero so far.
        unsafe {
            let f = &mut p.pic_fields.bits;
            f.set_chroma_format_idc(sps.chroma_format_idc);
            f.set_separate_colour_plane_flag(u32::from(sps.separate_colour_plane));
            f.set_pcm_enabled_flag(u32::from(sps.pcm.is_some()));
            f.set_scaling_list_enabled_flag(u32::from(sps.scaling_list_enabled));
            f.set_transform_skip_enabled_flag(u32::from(pps.transform_skip));
            f.set_amp_enabled_flag(u32::from(sps.amp));
            f.set_strong_intra_smoothing_enabled_flag(u32::from(sps.strong_intra_smoothing));
            f.set_sign_data_hiding_enabled_flag(u32::from(pps.sign_data_hiding));
            f.set_constrained_intra_pred_flag(u32::from(pps.constrained_intra_pred));
            f.set_cu_qp_delta_enabled_flag(u32::from(pps.cu_qp_delta_enabled));
            f.set_weighted_pred_flag(u32::from(pps.weighted_pred));
            f.set_weighted_bipred_flag(u32::from(pps.weighted_bipred));
            f.set_transquant_bypass_enabled_flag(u32::from(pps.transquant_bypass));
            f.set_tiles_enabled_flag(u32::from(pps.tiles.is_some()));
            f.set_entropy_coding_sync_enabled_flag(u32::from(pps.entropy_coding_sync));
            f.set_pps_loop_filter_across_slices_enabled_flag(u32::from(pps.loop_filter_across_slices));
            // Inferred 1 when there are no tiles (7.4.3.3.1).
            f.set_loop_filter_across_tiles_enabled_flag(u32::from(pps.tiles.as_ref().is_none_or(|t| t.loop_filter_across_tiles)));
            f.set_pcm_loop_filter_disabled_flag(u32::from(pcm.loop_filter_disabled));
            f.set_NoPicReorderingFlag(u32::from(sps.max_num_reorder == 0));
            // NoBiPredFlag only lets a driver skip work; 0 is right for any picture.
            f.set_NoBiPredFlag(0);
            let s = &mut p.slice_parsing_fields.bits;
            s.set_lists_modification_present_flag(u32::from(pps.lists_modification_present));
            s.set_long_term_ref_pics_present_flag(u32::from(sps.long_term_present));
            s.set_sps_temporal_mvp_enabled_flag(u32::from(sps.temporal_mvp));
            s.set_cabac_init_present_flag(u32::from(pps.cabac_init_present));
            s.set_output_flag_present_flag(u32::from(pps.output_flag_present));
            s.set_dependent_slice_segments_enabled_flag(u32::from(pps.dependent_slice_segments_enabled));
            s.set_pps_slice_chroma_qp_offsets_present_flag(u32::from(pps.slice_chroma_qp_offsets_present));
            s.set_sample_adaptive_offset_enabled_flag(u32::from(sps.sample_adaptive_offset));
            s.set_deblocking_filter_override_enabled_flag(u32::from(pps.deblocking_override_enabled));
            s.set_pps_disable_deblocking_filter_flag(u32::from(pps.deblocking_disabled));
            s.set_slice_segment_header_extension_present_flag(u32::from(pps.slice_header_extension_present));
            s.set_RapPicFlag(u32::from(sh.nal.is_irap()));
            s.set_IdrPicFlag(u32::from(sh.nal.is_idr()));
            s.set_IntraPicFlag(u32::from(types().all(|t| t == SliceType::I.number())));
        }
        p.sps_max_dec_pic_buffering_minus1 = sps.max_dec_pic_buffering_minus1 as u8;
        p.bit_depth_luma_minus8 = (sps.bit_depth_luma - 8) as u8;
        p.bit_depth_chroma_minus8 = (sps.bit_depth_chroma - 8) as u8;
        p.pcm_sample_bit_depth_luma_minus1 = (pcm.bit_depth_luma - 1) as u8;
        p.pcm_sample_bit_depth_chroma_minus1 = (pcm.bit_depth_chroma - 1) as u8;
        p.log2_min_luma_coding_block_size_minus3 = sps.log2_min_cb_minus3 as u8;
        p.log2_diff_max_min_luma_coding_block_size = sps.log2_diff_max_min_cb as u8;
        p.log2_min_transform_block_size_minus2 = sps.log2_min_tb_minus2 as u8;
        p.log2_diff_max_min_transform_block_size = sps.log2_diff_max_min_tb as u8;
        p.log2_min_pcm_luma_coding_block_size_minus3 = pcm.log2_min_size_minus3 as u8;
        p.log2_diff_max_min_pcm_luma_coding_block_size = pcm.log2_diff_max_min_size as u8;
        p.max_transform_hierarchy_depth_intra = sps.max_transform_hierarchy_depth_intra as u8;
        p.max_transform_hierarchy_depth_inter = sps.max_transform_hierarchy_depth_inter as u8;
        p.init_qp_minus26 = pps.init_qp_minus26 as i8;
        p.diff_cu_qp_delta_depth = pps.diff_cu_qp_delta_depth as u8;
        p.pps_cb_qp_offset = pps.cb_qp_offset as i8;
        p.pps_cr_qp_offset = pps.cr_qp_offset as i8;
        p.log2_parallel_merge_level_minus2 = pps.log2_parallel_merge_level_minus2 as u8;
        if let Some(t) = &pps.tiles {
            p.num_tile_columns_minus1 = (t.columns - 1) as u8;
            p.num_tile_rows_minus1 = (t.rows - 1) as u8;
            let (widths, heights) = t.sizes(sps);
            for (slot, w) in p.column_width_minus1.iter_mut().zip(&widths) {
                *slot = w.saturating_sub(1) as u16;
            }
            for (slot, h) in p.row_height_minus1.iter_mut().zip(&heights) {
                *slot = h.saturating_sub(1) as u16;
            }
        }
        p.log2_max_pic_order_cnt_lsb_minus4 = (sps.log2_max_poc_lsb - 4) as u8;
        p.num_short_term_ref_pic_sets = sps.short_term_sets.len() as u8;
        p.num_long_term_ref_pic_sps = sps.long_term_sps.len() as u8;
        p.num_ref_idx_l0_default_active_minus1 = (pps.num_ref_idx_l0_default - 1) as u8;
        p.num_ref_idx_l1_default_active_minus1 = (pps.num_ref_idx_l1_default - 1) as u8;
        p.pps_beta_offset_div2 = pps.beta_offset_div2 as i8;
        p.pps_tc_offset_div2 = pps.tc_offset_div2 as i8;
        p.num_extra_slice_header_bits = pps.num_extra_slice_header_bits as u8;
        p.st_rps_bits = sh.short_term_bits;
        p
    }

    /// Ends the picture: its buffers to the GPU, decoded, and whatever's due shown.
    fn finish_picture(&mut self) -> Result<()> {
        let Some(mut c) = self.current.take() else { return Ok(()) };
        if c.slices.is_empty() {
            return Ok(());
        }
        let mut params = Self::picture_params(&c);
        let mut matrix = c.pps.scaling(&c.sps).map(iq_matrix);
        if let Some((last, _)) = c.slices.last_mut() {
            // SAFETY: the bits view of the union.
            unsafe { last.LongSliceFlags.fields.set_LastSliceOfPic(1) };
        }
        self.gpu.begin(c.surface)?;
        let rendered = (|| {
            let mut buffers = self.gpu.buffers();
            buffers.add(VAPictureParameterBufferType, &mut params)?;
            if let Some(m) = matrix.as_mut() {
                buffers.add(VAIQMatrixBufferType, m)?;
            }
            self.gpu.render(buffers)?;
            for (slice, data) in &mut c.slices {
                let mut buffers = self.gpu.buffers();
                buffers.add(VASliceParameterBufferType, slice)?;
                buffers.add_bytes(VASliceDataBufferType, data)?;
                self.gpu.render(buffers)?;
            }
            Ok(())
        })();
        let ended = self.gpu.end();
        rendered.and(ended)?;
        let (x, y, w, h) = c.sps.display_rect();
        let (w, h) = (w & !1, h & !1);
        let color = ColorInfo::resolve(&self.stream, c.sps.vui_color, h);
        let picture = Picture { surface: c.surface, poc: c.poc, reference: Reference::Short, output_needed: c.first.pic_output, latency: 0, pts: c.pts, rect: (x, y, w, h), color };
        let due = self.dpb.add(&c.sps, picture);
        self.output(&due)
    }

    /// Copies (or exports) pictures off the GPU, in the order given.
    fn output(&mut self, pictures: &[Picture]) -> Result<()> {
        for p in pictures {
            let frame = self.gpu.output(p.surface, p.rect, p.color, p.pts, self.ten_bit_out, self.export)?;
            self.frames.push_back(frame);
        }
        Ok(())
    }
}

/// delta_luma_weight and luma_offset as sent (both 0 where luma_weight_flag is).
fn luma_weight(e: &hevc::Weight) -> (i8, i8) {
    e.luma.map_or((0, 0), |(w, o)| (w as i8, o as i8))
}

/// delta_chroma_weight as sent, and ChromaOffset as derived (7-56), per chroma component.
fn chroma_weight(e: &hevc::Weight, log2_denom: u32) -> ([i8; 2], [i8; 2]) {
    let Some(c) = e.chroma else { return ([0; 2], [0; 2]) };
    // wpOffsetHalfRangeC, without high_precision_offsets_enabled_flag (a range extension).
    let half = 1i32 << 7;
    let mut weights = [0i8; 2];
    let mut offsets = [0i8; 2];
    for (j, (delta_weight, delta_offset)) in c.iter().enumerate() {
        let weight = (1 << log2_denom) + delta_weight;
        weights[j] = *delta_weight as i8;
        offsets[j] = (half + delta_offset - ((half * weight) >> log2_denom)).clamp(-half, half - 1) as i8;
    }
    (weights, offsets)
}

/// The up-right diagonal scan (6.5.3): the raster position (y * size + x) of each coded
/// position of a size x size block.
fn diagonal_scan<const N: usize>(size: usize) -> [usize; N] {
    let mut scan = [0; N];
    let (mut i, mut x, mut y) = (0, 0i32, 0i32);
    while i < N {
        while y >= 0 {
            if (x as usize) < size && (y as usize) < size {
                scan[i] = y as usize * size + x as usize;
                i += 1;
            }
            y -= 1;
            x += 1;
        }
        y = x;
        x = 0;
    }
    scan
}

/// A list in coded order put in raster order.
fn raster<const N: usize>(list: &[u8; N], size: usize) -> [u8; N] {
    let scan = diagonal_scan::<N>(size);
    let mut out = [0; N];
    for (i, v) in list.iter().enumerate() {
        out[scan[i]] = *v;
    }
    out
}

fn iq_matrix(s: &hevc::ScalingLists) -> VAIQMatrixBufferHEVC {
    // VA-API takes the lists in raster order (the bitstream has them in up-right diagonal
    // order); the lists of 16x16 and 32x32 blocks are 8x8, upsampled with their DC values. The
    // two 32x32 lists of 4:2:0 are matrixId 0 and 3.
    VAIQMatrixBufferHEVC {
        ScalingList4x4: s.x4.map(|l| raster(&l, 4)),
        ScalingList8x8: s.x8.map(|l| raster(&l, 8)),
        ScalingList16x16: s.x16.map(|l| raster(&l, 8)),
        ScalingList32x32: [raster(&s.x32[0], 8), raster(&s.x32[3], 8)],
        ScalingListDC16x16: s.dc16,
        ScalingListDC32x32: [s.dc32[0], s.dc32[3]],
        va_reserved: [0; 4],
    }
}

impl VideoDecoder for HevcDecoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        if packet.data.is_empty() {
            return Ok(());
        }
        let mut data = std::mem::take(&mut self.scratch);
        data.clear();
        match &self.annexb {
            Some(a) => a.convert(&packet.data, packet.keyframe, &mut data)?,
            None => data.extend_from_slice(&packet.data),
        }
        let result = (|| {
            for nal in crate::nal::split_annex_b(&data) {
                self.handle_nal(nal, packet.pts)?;
            }
            // One packet is one access unit.
            self.finish_picture()
        })();
        self.scratch = data;
        if result.is_err() {
            self.current = None;
        }
        result
    }

    fn receive_frame(&mut self) -> Result<Option<DecodedFrame>> {
        Ok(self.frames.pop_front())
    }

    fn flush(&mut self) {
        self.current = None;
        self.dpb.clear();
        self.frames.clear();
        self.new_sequence = true;
        self.skip_rasl = false;
        self.skipping = false;
    }

    fn send_eof(&mut self) {
        if let Err(e) = self.finish_picture() {
            log::debug!("VA-API: last picture: {e}");
        }
        let rest = self.dpb.flush();
        if let Err(e) = self.output(&rest) {
            log::debug!("VA-API: last pictures: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_diagonal_scan_is_6_5_3s() {
        // 4x4: (0,0) (0,1) (1,0) (0,2) (1,1) (2,0) ... as (x,y), raster y * 4 + x.
        assert_eq!(diagonal_scan::<16>(4), [0, 4, 1, 8, 5, 2, 12, 9, 6, 3, 13, 10, 7, 14, 11, 15]);
        let mut all = diagonal_scan::<64>(8);
        all.sort_unstable();
        assert_eq!(all, core::array::from_fn::<usize, 64, _>(|i| i));
    }

    #[test]
    fn chroma_offsets_follow_equation_7_56() {
        // Weight 2^6 + 0 at denominator 6: the offset is the delta itself.
        let e = hevc::Weight { luma: None, chroma: Some([(0, 5), (0, -3)]) };
        assert_eq!(chroma_weight(&e, 6), ([0, 0], [5, -3]));
        // Doubling the weight takes off half the range: 128 + 10 - 256 = -118.
        let e = hevc::Weight { luma: None, chroma: Some([(64, 10), (64, 0)]) };
        assert_eq!(chroma_weight(&e, 6), ([64, 64], [-118, -128]));
        // Clipped to the range.
        let e = hevc::Weight { luma: None, chroma: Some([(0, 511), (0, -512)]) };
        assert_eq!(chroma_weight(&e, 6).1, [127, -128]);
    }
}
