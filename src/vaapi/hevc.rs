//! What VA-API leaves to the application for HEVC: reading the parameter sets and slice segment
//! headers, picture order counts, the reference picture sets, which pictures are kept, and the
//! order pictures come out in. (NVDEC's parser does all of this itself; VA-API only decodes
//! slices.)
//!
//! Main and Main 10 (4:2:0, 8- and 10-bit); range and screen content extensions are refused and
//! the next backend takes the stream. Written from ITU-T H.265 (v8, 08/2021); section numbers
//! are that edition's.

use std::time::Duration;

use super::h264::Bits;
use crate::color::ColorInfo;
use crate::nal::VuiColor;
use crate::{Error, Result};

/// A VA-API surface (libva's VASurfaceID), which holds a decoded picture.
type VASurfaceID = u32;

fn bad(what: &str) -> Error {
    Error::Decode(format!("HEVC: {what}"))
}

fn bits(rbsp: &[u8]) -> Bits<'_> {
    Bits::named(rbsp, "HEVC")
}

/// Ceil(Log2(n)), the width of the fixed-length codes sized by a count (5.7).
fn ceil_log2(n: u32) -> u32 {
    if n <= 1 { 0 } else { 32 - (n - 1).leading_zeros() }
}

// ---- NAL unit types (Table 7-1) -----------------------------------------------------------

pub const RADL_N: u8 = 6;
pub const RADL_R: u8 = 7;
pub const RASL_N: u8 = 8;
pub const RASL_R: u8 = 9;
pub const BLA_W_LP: u8 = 16;
pub const IDR_W_RADL: u8 = 19;
pub const IDR_N_LP: u8 = 20;
pub const CRA: u8 = 21;
pub const SPS: u8 = 33;
pub const PPS: u8 = 34;
pub const EOS: u8 = 36;

/// The two-byte NAL unit header (7.3.1.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NalHeader {
    pub kind: u8,
    pub layer: u8,
    pub temporal_id: u8,
}

impl NalHeader {
    pub fn parse(nal: &[u8]) -> Option<NalHeader> {
        let (a, b) = (*nal.first()?, *nal.get(1)?);
        if a & 0x80 != 0 || b & 7 == 0 {
            return None;
        }
        Some(NalHeader { kind: a >> 1 & 0x3f, layer: (a & 1) << 5 | b >> 3, temporal_id: (b & 7) - 1 })
    }
    /// A slice segment of a picture (VCL, the types this edition defines).
    pub fn is_slice(self) -> bool {
        self.kind <= RASL_R || (BLA_W_LP..=CRA).contains(&self.kind)
    }
    /// Intra random access point: BLA, IDR, CRA (and the two reserved IRAP types).
    pub fn is_irap(self) -> bool {
        (BLA_W_LP..=23).contains(&self.kind)
    }
    pub fn is_idr(self) -> bool {
        self.kind == IDR_W_RADL || self.kind == IDR_N_LP
    }
    pub fn is_bla(self) -> bool {
        (BLA_W_LP..IDR_W_RADL).contains(&self.kind)
    }
    pub fn is_rasl(self) -> bool {
        self.kind == RASL_N || self.kind == RASL_R
    }
    pub fn is_radl(self) -> bool {
        self.kind == RADL_N || self.kind == RADL_R
    }
    /// A sub-layer non-reference picture: no picture of its temporal sub-layer refers to it.
    pub fn is_sub_layer_non_reference(self) -> bool {
        self.kind <= 14 && self.kind.is_multiple_of(2)
    }
}

// ---- Scaling lists (7.3.4, 7.4.5) -----------------------------------------------------------

/// Table 7-6, sizeId 1 to 3, in the up-right diagonal order the bitstream (and VA-API) uses.
const DEFAULT_INTRA: [u8; 64] = [
    16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 16, 17, 16, 17, 18, 17, 18, 18, 17, 18, 21, 19, 20, 21, 20, 19, 21, 24, 22, 22, 24, 24, 22, 22, 24, 25, 25, 27, 30, 27, 25, 25, 29,
    31, 35, 35, 31, 29, 36, 41, 44, 41, 36, 47, 54, 54, 47, 65, 70, 65, 88, 88, 115,
];
const DEFAULT_INTER: [u8; 64] = [
    16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 17, 17, 17, 17, 18, 18, 18, 18, 18, 18, 20, 20, 20, 20, 20, 20, 20, 24, 24, 24, 24, 24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 28,
    28, 28, 28, 28, 28, 33, 33, 33, 33, 33, 41, 41, 41, 41, 54, 54, 54, 71, 71, 91,
];

/// `ScalingList[sizeId][matrixId][i]` and the DC values of the 16x16 and 32x32 lists, in coded
/// (up-right diagonal) order. Only matrixId 0 and 3 of the 32x32 lists exist for 4:2:0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScalingLists {
    pub x4: [[u8; 16]; 6],
    pub x8: [[u8; 64]; 6],
    pub x16: [[u8; 64]; 6],
    pub x32: [[u8; 64]; 6],
    pub dc16: [u8; 6],
    pub dc32: [u8; 6],
}

impl Default for ScalingLists {
    /// The default lists (Tables 7-5 and 7-6), used when scaling lists are on but none are sent.
    fn default() -> Self {
        let big = std::array::from_fn(|m| if m < 3 { DEFAULT_INTRA } else { DEFAULT_INTER });
        ScalingLists { x4: [[16; 16]; 6], x8: big, x16: big, x32: big, dc16: [16; 6], dc32: [16; 6] }
    }
}

impl ScalingLists {
    fn list(&mut self, size: usize, m: usize) -> &mut [u8] {
        match size {
            0 => &mut self.x4[m],
            1 => &mut self.x8[m],
            2 => &mut self.x16[m],
            _ => &mut self.x32[m],
        }
    }
    fn dc(&mut self, size: usize, m: usize) -> Option<&mut u8> {
        match size {
            2 => Some(&mut self.dc16[m]),
            3 => Some(&mut self.dc32[m]),
            _ => None,
        }
    }
    /// scaling_list_data() (7.3.4).
    fn parse(b: &mut Bits) -> Result<ScalingLists> {
        let mut s = ScalingLists::default();
        for size in 0..4usize {
            let step = if size == 3 { 3 } else { 1 };
            for m in (0..6usize).step_by(step) {
                if !b.flag()? {
                    // scaling_list_pred_matrix_id_delta: 0 keeps the default list (already
                    // there), else the list is a copy of an earlier one of this size, DC too.
                    let delta = b.ue()? as usize;
                    if delta != 0 {
                        let from = delta.checked_mul(step).and_then(|d| m.checked_sub(d)).ok_or_else(|| bad("scaling list predicted from no list"))?;
                        let copy = s.list(size, from).to_vec();
                        s.list(size, m).copy_from_slice(&copy);
                        if let Some(dc) = s.dc(size, from).copied() {
                            *s.dc(size, m).expect("same size") = dc;
                        }
                    }
                } else {
                    let mut next = 8i32;
                    if size > 1 {
                        let dc = b.se()?;
                        if !(-7..=247).contains(&dc) {
                            return Err(bad("scaling list DC out of range"));
                        }
                        next = dc + 8;
                        *s.dc(size, m).expect("16x16 or 32x32") = next as u8;
                    }
                    for value in s.list(size, m).iter_mut() {
                        let delta = b.se()?;
                        if !(-128..=127).contains(&delta) {
                            return Err(bad("scaling list delta out of range"));
                        }
                        next = (next + delta).rem_euclid(256);
                        *value = next as u8;
                    }
                }
            }
        }
        Ok(s)
    }
}

// ---- Short-term reference picture sets (7.3.7, 7.4.8) -------------------------------------

/// One short-term reference picture set: POC deltas before (S0, descending) and after (S1,
/// ascending) the picture, each with whether the picture itself refers to it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShortTermRps {
    pub before: Vec<(i32, bool)>,
    pub after: Vec<(i32, bool)>,
}

impl ShortTermRps {
    pub fn len(&self) -> usize {
        self.before.len() + self.after.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// st_ref_pic_set(idx), with `sets` the SPS's sets before it (all of them in a slice
    /// header, where `idx` is their number).
    fn parse(b: &mut Bits, idx: usize, sets: &[ShortTermRps], in_slice_header: bool) -> Result<ShortTermRps> {
        let predicted = idx != 0 && b.flag()?;
        if !predicted {
            let (negative, positive) = (b.ue()? as usize, b.ue()? as usize);
            if negative > 16 || positive > 16 || negative + positive > 16 {
                return Err(bad("reference picture set too large"));
            }
            let mut rps = ShortTermRps::default();
            let mut poc = 0i32;
            for _ in 0..negative {
                poc -= b.ue()? as i32 + 1;
                rps.before.push((poc, b.flag()?));
            }
            poc = 0;
            for _ in 0..positive {
                poc += b.ue()? as i32 + 1;
                rps.after.push((poc, b.flag()?));
            }
            return Ok(rps);
        }
        // Predicted from an earlier set (7.4.8, equations 7-61 and 7-62).
        let delta_idx = if in_slice_header { b.ue()? as usize + 1 } else { 1 };
        let reference = idx.checked_sub(delta_idx).and_then(|r| sets.get(r)).ok_or_else(|| bad("reference picture set predicted from no set"))?;
        let negative_sign = b.flag()?;
        let magnitude = b.ue()? as i32 + 1;
        if magnitude > 1 << 15 {
            return Err(bad("reference picture set delta out of range"));
        }
        let delta_rps = if negative_sign { -magnitude } else { magnitude };
        // used_by_curr_pic_flag and use_delta_flag for each of the reference's pictures (S0
        // then S1), and last for the reference picture itself.
        let n = reference.len();
        let mut used = Vec::with_capacity(n + 1);
        let mut use_delta = Vec::with_capacity(n + 1);
        for _ in 0..=n {
            let u = b.flag()?;
            used.push(u);
            use_delta.push(u || b.flag()?);
        }
        let neg = reference.before.len();
        let mut rps = ShortTermRps::default();
        for (j, &(d, _)) in reference.after.iter().enumerate().rev() {
            let poc = d + delta_rps;
            if poc < 0 && use_delta[neg + j] {
                rps.before.push((poc, used[neg + j]));
            }
        }
        if delta_rps < 0 && use_delta[n] {
            rps.before.push((delta_rps, used[n]));
        }
        for (j, &(d, _)) in reference.before.iter().enumerate() {
            let poc = d + delta_rps;
            if poc < 0 && use_delta[j] {
                rps.before.push((poc, used[j]));
            }
        }
        for (j, &(d, _)) in reference.before.iter().enumerate().rev() {
            let poc = d + delta_rps;
            if poc > 0 && use_delta[j] {
                rps.after.push((poc, used[j]));
            }
        }
        if delta_rps > 0 && use_delta[n] {
            rps.after.push((delta_rps, used[n]));
        }
        for (j, &(d, _)) in reference.after.iter().enumerate() {
            let poc = d + delta_rps;
            if poc > 0 && use_delta[neg + j] {
                rps.after.push((poc, used[neg + j]));
            }
        }
        if rps.len() > 16 {
            return Err(bad("reference picture set too large"));
        }
        Ok(rps)
    }
}

// ---- Sequence parameter set (7.3.2.2) -----------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pcm {
    pub bit_depth_luma: u32,
    pub bit_depth_chroma: u32,
    pub log2_min_size_minus3: u32,
    pub log2_diff_max_min_size: u32,
    pub loop_filter_disabled: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Sps {
    pub id: u32,
    pub profile_idc: u32,
    pub profile_compatibility: u32,
    pub chroma_format_idc: u32,
    pub separate_colour_plane: bool,
    pub width: u32,
    pub height: u32,
    /// Conformance window, in luma samples: left, right, top, bottom.
    pub crop: (u32, u32, u32, u32),
    pub bit_depth_luma: u32,
    pub bit_depth_chroma: u32,
    pub log2_max_poc_lsb: u32,
    /// For the highest temporal sub-layer.
    pub max_dec_pic_buffering_minus1: u32,
    pub max_num_reorder: u32,
    pub max_latency_increase_plus1: u32,
    pub log2_min_cb_minus3: u32,
    pub log2_diff_max_min_cb: u32,
    pub log2_min_tb_minus2: u32,
    pub log2_diff_max_min_tb: u32,
    pub max_transform_hierarchy_depth_inter: u32,
    pub max_transform_hierarchy_depth_intra: u32,
    pub scaling_list_enabled: bool,
    /// Sent in the SPS; the default lists if scaling lists are on and none are.
    pub scaling: Option<ScalingLists>,
    pub amp: bool,
    pub sample_adaptive_offset: bool,
    pub pcm: Option<Pcm>,
    pub short_term_sets: Vec<ShortTermRps>,
    pub long_term_present: bool,
    /// lt_ref_pic_poc_lsb_sps and used_by_curr_pic_lt_sps_flag.
    pub long_term_sps: Vec<(u32, bool)>,
    pub temporal_mvp: bool,
    pub strong_intra_smoothing: bool,
    pub vui_color: Option<VuiColor>,
}

impl Sps {
    pub fn ctb_log2(&self) -> u32 {
        self.log2_min_cb_minus3 + 3 + self.log2_diff_max_min_cb
    }
    pub fn width_ctbs(&self) -> u32 {
        self.width.div_ceil(1 << self.ctb_log2())
    }
    pub fn height_ctbs(&self) -> u32 {
        self.height.div_ceil(1 << self.ctb_log2())
    }
    pub fn max_poc_lsb(&self) -> i32 {
        1 << self.log2_max_poc_lsb
    }
    /// What the decoder shows of each picture: (x, y, width, height), from the conformance window.
    pub fn display_rect(&self) -> (u32, u32, u32, u32) {
        let (left, right, top, bottom) = self.crop;
        let w = self.width.saturating_sub(left + right).max(1);
        let h = self.height.saturating_sub(top + bottom).max(1);
        (left, top, w, h)
    }
    /// SpsMaxLatencyPictures, when there is a limit (7.4.3.2.1).
    pub fn max_latency(&self) -> Option<u32> {
        (self.max_latency_increase_plus1 != 0).then(|| self.max_num_reorder + self.max_latency_increase_plus1 - 1)
    }
    /// Main (1), Main 10 (2) and Main Still Picture (3), directly or by compatibility.
    pub fn is_main(&self) -> bool {
        matches!(self.profile_idc, 1..=3) || self.profile_compatibility & (0b111 << 28) != 0
    }
}

/// profile_tier_level(1, max_sub_layers_minus1) (7.3.3): general profile and its compatibility
/// flags; everything else is skipped.
fn profile_tier_level(b: &mut Bits, max_sub_layers_minus1: u32) -> Result<(u32, u32)> {
    b.bits(3)?; // general_profile_space, general_tier_flag
    let profile = b.bits(5)?;
    let compatibility = b.bits(32)?;
    b.bits(32)?; // the four source flags and 43 + 1 more bits of constraints
    b.bits(16)?;
    b.bits(8)?; // general_level_idc
    let mut present = Vec::new();
    for _ in 0..max_sub_layers_minus1 {
        present.push((b.flag()?, b.flag()?));
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            b.bits(2)?;
        }
    }
    for (profile_present, level_present) in present {
        if profile_present {
            b.bits(32)?;
            b.bits(32)?;
            b.bits(24)?;
        }
        if level_present {
            b.bits(8)?;
        }
    }
    Ok((profile, compatibility))
}

/// The VUI up to the colour description (E.2.1); the rest isn't needed.
fn vui_color(b: &mut Bits) -> Result<Option<VuiColor>> {
    if b.flag()? && b.bits(8)? == 255 {
        b.bits(32)?; // sar_width, sar_height
    }
    if b.flag()? {
        b.flag()?; // overscan_appropriate_flag
    }
    if !b.flag()? {
        return Ok(None);
    }
    b.bits(3)?; // video_format
    let full_range = b.flag()?;
    if !b.flag()? {
        return Ok(None);
    }
    let (primaries, transfer, matrix) = (b.bits(8)? as u8, b.bits(8)? as u8, b.bits(8)? as u8);
    Ok(Some(VuiColor { primaries, transfer, matrix, full_range }))
}

/// A sequence parameter set, from its RBSP (no NAL header, emulation prevention removed).
pub fn parse_sps(rbsp: &[u8]) -> Result<Sps> {
    let mut b = bits(rbsp);
    b.bits(4)?; // sps_video_parameter_set_id
    let max_sub_layers_minus1 = b.bits(3)?;
    if max_sub_layers_minus1 > 6 {
        return Err(bad("too many temporal sub-layers"));
    }
    b.flag()?; // sps_temporal_id_nesting_flag
    let (profile_idc, profile_compatibility) = profile_tier_level(&mut b, max_sub_layers_minus1)?;
    let id = b.ue()?;
    if id > 15 {
        return Err(bad("SPS id out of range"));
    }
    let chroma_format_idc = b.ue()?;
    if chroma_format_idc > 3 {
        return Err(bad("bad chroma format"));
    }
    let separate_colour_plane = chroma_format_idc == 3 && b.flag()?;
    let (width, height) = (b.ue()?, b.ue()?);
    if width == 0 || height == 0 || width > 16888 || height > 16888 {
        return Err(bad("bad picture size"));
    }
    let mut crop = (0, 0, 0, 0);
    if b.flag()? {
        // In chroma samples (Table 6-1).
        let (sub_w, sub_h) = match (chroma_format_idc, separate_colour_plane) {
            (1, false) => (2, 2),
            (2, false) => (2, 1),
            _ => (1, 1),
        };
        crop = (b.ue()?.saturating_mul(sub_w), b.ue()?.saturating_mul(sub_w), b.ue()?.saturating_mul(sub_h), b.ue()?.saturating_mul(sub_h));
    }
    let bit_depth_luma = b.ue()? + 8;
    let bit_depth_chroma = b.ue()? + 8;
    let log2_max_poc_lsb = b.ue()? + 4;
    if bit_depth_luma > 16 || bit_depth_chroma > 16 || log2_max_poc_lsb > 16 {
        return Err(bad("bad SPS"));
    }
    let ordering_for_all = b.flag()?;
    let mut ordering = (0, 0, 0);
    for _ in if ordering_for_all { 0 } else { max_sub_layers_minus1 }..=max_sub_layers_minus1 {
        ordering = (b.ue()?, b.ue()?, b.ue()?);
    }
    let (max_dec_pic_buffering_minus1, max_num_reorder, max_latency_increase_plus1) = ordering;
    if max_dec_pic_buffering_minus1 > 15 || max_num_reorder > max_dec_pic_buffering_minus1 {
        return Err(bad("bad picture buffer size"));
    }
    let log2_min_cb_minus3 = b.ue()?;
    let log2_diff_max_min_cb = b.ue()?;
    let log2_min_tb_minus2 = b.ue()?;
    let log2_diff_max_min_tb = b.ue()?;
    if log2_min_cb_minus3 + 3 + log2_diff_max_min_cb > 6 || log2_min_tb_minus2 + 2 + log2_diff_max_min_tb > 5 {
        return Err(bad("bad block sizes"));
    }
    let max_transform_hierarchy_depth_inter = b.ue()?;
    let max_transform_hierarchy_depth_intra = b.ue()?;
    let scaling_list_enabled = b.flag()?;
    let scaling = if scaling_list_enabled { Some(if b.flag()? { ScalingLists::parse(&mut b)? } else { ScalingLists::default() }) } else { None };
    let amp = b.flag()?;
    let sample_adaptive_offset = b.flag()?;
    let pcm = if b.flag()? {
        Some(Pcm {
            bit_depth_luma: b.bits(4)? + 1,
            bit_depth_chroma: b.bits(4)? + 1,
            log2_min_size_minus3: b.ue()?,
            log2_diff_max_min_size: b.ue()?,
            loop_filter_disabled: b.flag()?,
        })
    } else {
        None
    };
    let set_count = b.ue()? as usize;
    if set_count > 64 {
        return Err(bad("too many reference picture sets"));
    }
    let mut short_term_sets = Vec::with_capacity(set_count);
    for i in 0..set_count {
        let rps = ShortTermRps::parse(&mut b, i, &short_term_sets, false)?;
        short_term_sets.push(rps);
    }
    let long_term_present = b.flag()?;
    let mut long_term_sps = Vec::new();
    if long_term_present {
        let count = b.ue()?;
        if count > 32 {
            return Err(bad("too many long-term pictures"));
        }
        for _ in 0..count {
            long_term_sps.push((b.bits(log2_max_poc_lsb)?, b.flag()?));
        }
    }
    let temporal_mvp = b.flag()?;
    let strong_intra_smoothing = b.flag()?;
    let vui_color = if b.flag()? { vui_color(&mut b)? } else { None };
    Ok(Sps {
        id,
        profile_idc,
        profile_compatibility,
        chroma_format_idc,
        separate_colour_plane,
        width,
        height,
        crop,
        bit_depth_luma,
        bit_depth_chroma,
        log2_max_poc_lsb,
        max_dec_pic_buffering_minus1,
        max_num_reorder,
        max_latency_increase_plus1,
        log2_min_cb_minus3,
        log2_diff_max_min_cb,
        log2_min_tb_minus2,
        log2_diff_max_min_tb,
        max_transform_hierarchy_depth_inter,
        max_transform_hierarchy_depth_intra,
        scaling_list_enabled,
        scaling,
        amp,
        sample_adaptive_offset,
        pcm,
        short_term_sets,
        long_term_present,
        long_term_sps,
        temporal_mvp,
        strong_intra_smoothing,
        vui_color,
    })
}

// ---- Picture parameter set (7.3.2.3) ------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tiles {
    pub columns: u32,
    pub rows: u32,
    /// column_width_minus1 and row_height_minus1 as sent (all but the last), when not uniform.
    pub explicit: Option<(Vec<u32>, Vec<u32>)>,
    pub loop_filter_across_tiles: bool,
}

impl Tiles {
    /// Every column's width and row's height in CTBs (6.5.1).
    pub fn sizes(&self, sps: &Sps) -> (Vec<u32>, Vec<u32>) {
        let (w, h) = (sps.width_ctbs(), sps.height_ctbs());
        let split = |count: u32, total: u32, given: Option<&Vec<u32>>| -> Vec<u32> {
            match given {
                Some(sizes) => {
                    let mut v: Vec<u32> = sizes.iter().map(|s| s + 1).collect();
                    v.push(total.saturating_sub(v.iter().sum()));
                    v
                }
                None => (0..count).map(|i| (i + 1) * total / count - i * total / count).collect(),
            }
        };
        let explicit = self.explicit.as_ref();
        (split(self.columns, w, explicit.map(|e| &e.0)), split(self.rows, h, explicit.map(|e| &e.1)))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pps {
    pub id: u32,
    pub sps_id: u32,
    pub dependent_slice_segments_enabled: bool,
    pub output_flag_present: bool,
    pub num_extra_slice_header_bits: u32,
    pub sign_data_hiding: bool,
    pub cabac_init_present: bool,
    pub num_ref_idx_l0_default: u32,
    pub num_ref_idx_l1_default: u32,
    pub init_qp_minus26: i32,
    pub constrained_intra_pred: bool,
    pub transform_skip: bool,
    pub cu_qp_delta_enabled: bool,
    pub diff_cu_qp_delta_depth: u32,
    pub cb_qp_offset: i32,
    pub cr_qp_offset: i32,
    pub slice_chroma_qp_offsets_present: bool,
    pub weighted_pred: bool,
    pub weighted_bipred: bool,
    pub transquant_bypass: bool,
    pub tiles: Option<Tiles>,
    pub entropy_coding_sync: bool,
    pub loop_filter_across_slices: bool,
    pub deblocking_override_enabled: bool,
    pub deblocking_disabled: bool,
    pub beta_offset_div2: i32,
    pub tc_offset_div2: i32,
    pub scaling: Option<ScalingLists>,
    pub lists_modification_present: bool,
    pub log2_parallel_merge_level_minus2: u32,
    pub slice_header_extension_present: bool,
}

impl Pps {
    /// The scaling lists in force: the PPS's, else the SPS's (None when they're off).
    pub fn scaling<'a>(&'a self, sps: &'a Sps) -> Option<&'a ScalingLists> {
        if !sps.scaling_list_enabled {
            return None;
        }
        self.scaling.as_ref().or(sps.scaling.as_ref())
    }
}

/// A picture parameter set, from its RBSP.
pub fn parse_pps(rbsp: &[u8]) -> Result<Pps> {
    let mut b = bits(rbsp);
    let id = b.ue()?;
    let sps_id = b.ue()?;
    if id > 63 || sps_id > 15 {
        return Err(bad("PPS id out of range"));
    }
    let dependent_slice_segments_enabled = b.flag()?;
    let output_flag_present = b.flag()?;
    let num_extra_slice_header_bits = b.bits(3)?;
    let sign_data_hiding = b.flag()?;
    let cabac_init_present = b.flag()?;
    let num_ref_idx_l0_default = b.ue()? + 1;
    let num_ref_idx_l1_default = b.ue()? + 1;
    if num_ref_idx_l0_default > 15 || num_ref_idx_l1_default > 15 {
        return Err(bad("too many reference indices"));
    }
    let init_qp_minus26 = b.se()?;
    let constrained_intra_pred = b.flag()?;
    let transform_skip = b.flag()?;
    let cu_qp_delta_enabled = b.flag()?;
    let diff_cu_qp_delta_depth = if cu_qp_delta_enabled { b.ue()? } else { 0 };
    let cb_qp_offset = b.se()?;
    let cr_qp_offset = b.se()?;
    if !(-12..=12).contains(&cb_qp_offset) || !(-12..=12).contains(&cr_qp_offset) || !(-90..=25).contains(&init_qp_minus26) {
        return Err(bad("QP offset out of range"));
    }
    let slice_chroma_qp_offsets_present = b.flag()?;
    let weighted_pred = b.flag()?;
    let weighted_bipred = b.flag()?;
    let transquant_bypass = b.flag()?;
    let tiles_enabled = b.flag()?;
    let entropy_coding_sync = b.flag()?;
    let tiles = if tiles_enabled {
        let columns = b.ue()? + 1;
        let rows = b.ue()? + 1;
        // VA-API has room for 20 columns and 22 rows, as many as any level allows.
        if columns > 20 || rows > 22 {
            return Err(bad("too many tiles"));
        }
        let explicit = if b.flag()? {
            None
        } else {
            let mut widths = Vec::new();
            for _ in 1..columns {
                widths.push(b.ue()?);
            }
            let mut heights = Vec::new();
            for _ in 1..rows {
                heights.push(b.ue()?);
            }
            Some((widths, heights))
        };
        let loop_filter_across_tiles = b.flag()?;
        Some(Tiles { columns, rows, explicit, loop_filter_across_tiles })
    } else {
        None
    };
    let loop_filter_across_slices = b.flag()?;
    let (mut deblocking_override_enabled, mut deblocking_disabled, mut beta_offset_div2, mut tc_offset_div2) = (false, false, 0, 0);
    if b.flag()? {
        deblocking_override_enabled = b.flag()?;
        deblocking_disabled = b.flag()?;
        if !deblocking_disabled {
            beta_offset_div2 = b.se()?;
            tc_offset_div2 = b.se()?;
        }
    }
    let scaling = if b.flag()? { Some(ScalingLists::parse(&mut b)?) } else { None };
    let lists_modification_present = b.flag()?;
    let log2_parallel_merge_level_minus2 = b.ue()?;
    let slice_header_extension_present = b.flag()?;
    if b.flag()? {
        // pps_extension_present_flag: the range, multilayer, 3D and SCC extensions change how
        // pictures decode, beyond what Main's parameters carry.
        let flags = b.bits(4)?;
        if flags != 0 {
            return Err(Error::Unsupported("HEVC range or screen content extensions through VA-API"));
        }
    }
    Ok(Pps {
        id,
        sps_id,
        dependent_slice_segments_enabled,
        output_flag_present,
        num_extra_slice_header_bits,
        sign_data_hiding,
        cabac_init_present,
        num_ref_idx_l0_default,
        num_ref_idx_l1_default,
        init_qp_minus26,
        constrained_intra_pred,
        transform_skip,
        cu_qp_delta_enabled,
        diff_cu_qp_delta_depth,
        cb_qp_offset,
        cr_qp_offset,
        slice_chroma_qp_offsets_present,
        weighted_pred,
        weighted_bipred,
        transquant_bypass,
        tiles,
        entropy_coding_sync,
        loop_filter_across_slices,
        deblocking_override_enabled,
        deblocking_disabled,
        beta_offset_div2,
        tc_offset_div2,
        scaling,
        lists_modification_present,
        log2_parallel_merge_level_minus2,
        slice_header_extension_present,
    })
}

// ---- Slice segment header (7.3.6) ---------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SliceType {
    B,
    P,
    I,
}

impl SliceType {
    /// slice_type as coded (Table 7-7): 0 B, 1 P, 2 I.
    pub fn number(self) -> u32 {
        match self {
            SliceType::B => 0,
            SliceType::P => 1,
            SliceType::I => 2,
        }
    }
}

/// One long-term picture of a slice header: its POC LSBs (or whole POC, with the MSB cycle),
/// and whether the picture refers to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LongTerm {
    pub poc_lsb: u32,
    pub used: bool,
    /// DeltaPocMsbCycleLt, when delta_poc_msb_present_flag.
    pub msb_cycle: Option<u32>,
}

/// One list entry of pred_weight_table(): delta_luma_weight and luma_offset, and per chroma
/// component delta_chroma_weight and delta_chroma_offset; `None` where the flag is 0.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Weight {
    pub luma: Option<(i32, i32)>,
    pub chroma: Option<[(i32, i32); 2]>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Weights {
    pub luma_log2_denom: u32,
    pub chroma_log2_denom: u32,
    pub l0: Vec<Weight>,
    pub l1: Vec<Weight>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SliceHeader {
    pub nal: NalHeader,
    pub first_in_picture: bool,
    pub no_output_of_prior_pics: bool,
    pub pps_id: u32,
    pub dependent: bool,
    pub segment_address: u32,
    pub slice_type: SliceType,
    pub pic_output: bool,
    pub colour_plane_id: u32,
    pub poc_lsb: u32,
    /// The short-term set in force (from the SPS or this header).
    pub short_term: ShortTermRps,
    /// Bits short_term_ref_pic_set() took in this header (0 if it came from the SPS).
    pub short_term_bits: u32,
    pub long_term: Vec<LongTerm>,
    pub temporal_mvp: bool,
    pub sao_luma: bool,
    pub sao_chroma: bool,
    pub num_ref_idx_l0_active: u32,
    pub num_ref_idx_l1_active: u32,
    pub list_entries_l0: Option<Vec<u32>>,
    pub list_entries_l1: Option<Vec<u32>>,
    pub mvd_l1_zero: bool,
    pub cabac_init: bool,
    pub collocated_from_l0: bool,
    pub collocated_ref_idx: u32,
    pub weights: Option<Weights>,
    pub max_num_merge_cand: u32,
    pub qp_delta: i32,
    pub cb_qp_offset: i32,
    pub cr_qp_offset: i32,
    pub deblocking_disabled: bool,
    pub beta_offset_div2: i32,
    pub tc_offset_div2: i32,
    pub loop_filter_across_slices: bool,
    pub num_entry_points: u32,
    /// Where slice_data() starts: bytes of the NAL unit (its header included) with emulation
    /// prevention bytes removed, as VA-API counts them, and how many of those the header had.
    pub data_offset: usize,
    pub header_emulation_bytes: usize,
}

impl SliceHeader {
    /// NumPicTotalCurr (7-55): the pictures this one may refer to.
    pub fn num_pic_total_curr(&self) -> u32 {
        let st = self.short_term.before.iter().chain(&self.short_term.after).filter(|(_, used)| *used).count();
        let lt = self.long_term.iter().filter(|l| l.used).count();
        (st + lt) as u32
    }
    pub fn is_intra(&self) -> bool {
        self.slice_type == SliceType::I
    }
}

fn pred_weight_table(b: &mut Bits, sh: &SliceHeader, chroma: bool) -> Result<Weights> {
    let luma_log2_denom = b.ue()?;
    if luma_log2_denom > 7 {
        return Err(bad("weight denominator out of range"));
    }
    let chroma_log2_denom = if chroma { luma_log2_denom as i32 + b.se()? } else { 0 };
    if !(0..=7).contains(&chroma_log2_denom) {
        return Err(bad("weight denominator out of range"));
    }
    let mut w = Weights { luma_log2_denom, chroma_log2_denom: chroma_log2_denom as u32, l0: Vec::new(), l1: Vec::new() };
    let lists = if sh.slice_type == SliceType::B { 2 } else { 1 };
    for list in 0..lists {
        let count = if list == 0 { sh.num_ref_idx_l0_active } else { sh.num_ref_idx_l1_active } as usize;
        // One layer and no current-picture referencing: no reference has this picture's POC,
        // so every flag is present.
        let mut luma = Vec::with_capacity(count);
        for _ in 0..count {
            luma.push(b.flag()?);
        }
        let mut chroma_flags = vec![false; count];
        if chroma {
            for f in &mut chroma_flags {
                *f = b.flag()?;
            }
        }
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let mut e = Weight::default();
            if luma[i] {
                let (dw, off) = (b.se()?, b.se()?);
                if !(-128..=127).contains(&dw) || !(-128..=127).contains(&off) {
                    return Err(bad("weight out of range"));
                }
                e.luma = Some((dw, off));
            }
            if chroma_flags[i] {
                let mut c = [(0, 0); 2];
                for x in &mut c {
                    let (dw, doff) = (b.se()?, b.se()?);
                    if !(-128..=127).contains(&dw) || !(-512..=511).contains(&doff) {
                        return Err(bad("weight out of range"));
                    }
                    *x = (dw, doff);
                }
                e.chroma = Some(c);
            }
            entries.push(e);
        }
        if list == 0 {
            w.l0 = entries;
        } else {
            w.l1 = entries;
        }
    }
    Ok(w)
}

/// Where RBSP byte `rbsp_bytes` (counted from the start of the NAL unit, header included) is in
/// the NAL unit as sent, and how many emulation prevention bytes come before it.
fn escaped_position(nal: &[u8], rbsp_bytes: usize) -> (usize, usize) {
    let (mut zeros, mut kept, mut skipped) = (0, 0, 0);
    for &byte in nal {
        if kept == rbsp_bytes {
            break;
        }
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            skipped += 1;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        kept += 1;
    }
    (kept + skipped, skipped)
}

/// A slice segment header, from the whole NAL unit as sent (header and emulation prevention
/// bytes in). `previous` is the picture's last independent slice segment's header, which a
/// dependent one takes most of its values from.
pub fn parse_slice_header(nal: &[u8], sps: &[Option<Sps>], pps: &[Option<Pps>], previous: Option<&SliceHeader>) -> Result<SliceHeader> {
    let header = NalHeader::parse(nal).ok_or_else(|| bad("bad NAL unit header"))?;
    let rbsp = super::h264::unescape(&nal[2..]);
    let mut b = bits(&rbsp);
    let first_in_picture = b.flag()?;
    let no_output_of_prior_pics = header.is_irap() && b.flag()?;
    let pps_id = b.ue()?;
    let p = pps.get(pps_id as usize).and_then(Option::as_ref).ok_or_else(|| bad("PPS missing"))?;
    let s = sps.get(p.sps_id as usize).and_then(Option::as_ref).ok_or_else(|| bad("SPS missing"))?;
    let mut dependent = false;
    let mut segment_address = 0;
    if !first_in_picture {
        if p.dependent_slice_segments_enabled {
            dependent = b.flag()?;
        }
        let ctbs = s.width_ctbs() * s.height_ctbs();
        segment_address = b.bits(ceil_log2(ctbs))?;
        if segment_address >= ctbs {
            return Err(bad("slice segment address out of range"));
        }
    }
    let mut sh = if dependent {
        let mut prev = previous.ok_or_else(|| bad("dependent slice segment with no slice before it"))?.clone();
        prev.nal = header;
        prev
    } else {
        SliceHeader {
            nal: header,
            first_in_picture,
            no_output_of_prior_pics,
            pps_id,
            dependent: false,
            segment_address,
            slice_type: SliceType::I,
            pic_output: true,
            colour_plane_id: 0,
            poc_lsb: 0,
            short_term: ShortTermRps::default(),
            short_term_bits: 0,
            long_term: Vec::new(),
            temporal_mvp: false,
            sao_luma: false,
            sao_chroma: false,
            num_ref_idx_l0_active: 0,
            num_ref_idx_l1_active: 0,
            list_entries_l0: None,
            list_entries_l1: None,
            mvd_l1_zero: false,
            cabac_init: false,
            collocated_from_l0: true,
            collocated_ref_idx: 0,
            weights: None,
            max_num_merge_cand: 5,
            qp_delta: 0,
            cb_qp_offset: 0,
            cr_qp_offset: 0,
            deblocking_disabled: p.deblocking_disabled,
            beta_offset_div2: p.beta_offset_div2,
            tc_offset_div2: p.tc_offset_div2,
            loop_filter_across_slices: p.loop_filter_across_slices,
            num_entry_points: 0,
            data_offset: 0,
            header_emulation_bytes: 0,
        }
    };
    sh.first_in_picture = first_in_picture;
    sh.no_output_of_prior_pics = no_output_of_prior_pics;
    sh.dependent = dependent;
    sh.segment_address = segment_address;
    if !dependent {
        for _ in 0..p.num_extra_slice_header_bits {
            b.flag()?; // slice_reserved_flag
        }
        sh.slice_type = match b.ue()? {
            0 => SliceType::B,
            1 => SliceType::P,
            2 => SliceType::I,
            _ => return Err(bad("bad slice type")),
        };
        if p.output_flag_present {
            sh.pic_output = b.flag()?;
        }
        if s.separate_colour_plane {
            sh.colour_plane_id = b.bits(2)?;
        }
        if !header.is_idr() {
            sh.poc_lsb = b.bits(s.log2_max_poc_lsb)?;
            if !b.flag()? {
                // short_term_ref_pic_set_sps_flag 0: a set of this header's own.
                let start = b.position();
                sh.short_term = ShortTermRps::parse(&mut b, s.short_term_sets.len(), &s.short_term_sets, true)?;
                sh.short_term_bits = (b.position() - start) as u32;
            } else {
                let count = s.short_term_sets.len() as u32;
                if count == 0 {
                    return Err(bad("no reference picture set to choose"));
                }
                let idx = b.bits(ceil_log2(count))?;
                sh.short_term = s.short_term_sets.get(idx as usize).cloned().ok_or_else(|| bad("reference picture set index out of range"))?;
            }
            if s.long_term_present {
                let from_sps = if s.long_term_sps.is_empty() { 0 } else { b.ue()? };
                let own = b.ue()?;
                if from_sps as usize > s.long_term_sps.len() || from_sps + own > 32 {
                    return Err(bad("too many long-term pictures"));
                }
                let mut cycle = 0u32;
                for i in 0..from_sps + own {
                    let (poc_lsb, used) = if i < from_sps {
                        let idx = if s.long_term_sps.len() > 1 { b.bits(ceil_log2(s.long_term_sps.len() as u32))? } else { 0 };
                        *s.long_term_sps.get(idx as usize).ok_or_else(|| bad("long-term index out of range"))?
                    } else {
                        (b.bits(s.log2_max_poc_lsb)?, b.flag()?)
                    };
                    // DeltaPocMsbCycleLt accumulates within each of the two groups (7-52).
                    let msb_cycle = if b.flag()? {
                        let delta = b.ue()?;
                        cycle = if i == 0 || i == from_sps { delta } else { cycle.saturating_add(delta) };
                        Some(cycle)
                    } else {
                        if i == 0 || i == from_sps {
                            cycle = 0;
                        }
                        None
                    };
                    sh.long_term.push(LongTerm { poc_lsb, used, msb_cycle });
                }
            }
            if s.temporal_mvp {
                sh.temporal_mvp = b.flag()?;
            }
        }
        if s.sample_adaptive_offset {
            sh.sao_luma = b.flag()?;
            if s.chroma_format_idc != 0 && !s.separate_colour_plane {
                sh.sao_chroma = b.flag()?;
            }
        }
        if sh.slice_type != SliceType::I {
            sh.num_ref_idx_l0_active = p.num_ref_idx_l0_default;
            sh.num_ref_idx_l1_active = if sh.slice_type == SliceType::B { p.num_ref_idx_l1_default } else { 0 };
            if b.flag()? {
                sh.num_ref_idx_l0_active = b.ue()? + 1;
                if sh.slice_type == SliceType::B {
                    sh.num_ref_idx_l1_active = b.ue()? + 1;
                }
            }
            if sh.num_ref_idx_l0_active > 15 || sh.num_ref_idx_l1_active > 15 {
                return Err(bad("too many reference indices"));
            }
            let total = sh.num_pic_total_curr();
            if total == 0 {
                return Err(bad("inter slice with no pictures to refer to"));
            }
            if p.lists_modification_present && total > 1 {
                let width = ceil_log2(total);
                if b.flag()? {
                    let mut entries = Vec::new();
                    for _ in 0..sh.num_ref_idx_l0_active {
                        entries.push(b.bits(width)?);
                    }
                    sh.list_entries_l0 = Some(entries);
                }
                if sh.slice_type == SliceType::B && b.flag()? {
                    let mut entries = Vec::new();
                    for _ in 0..sh.num_ref_idx_l1_active {
                        entries.push(b.bits(width)?);
                    }
                    sh.list_entries_l1 = Some(entries);
                }
            }
            if sh.slice_type == SliceType::B {
                sh.mvd_l1_zero = b.flag()?;
            }
            if p.cabac_init_present {
                sh.cabac_init = b.flag()?;
            }
            if sh.temporal_mvp {
                if sh.slice_type == SliceType::B {
                    sh.collocated_from_l0 = b.flag()?;
                }
                let active = if sh.collocated_from_l0 { sh.num_ref_idx_l0_active } else { sh.num_ref_idx_l1_active };
                if active > 1 {
                    sh.collocated_ref_idx = b.ue()?;
                    if sh.collocated_ref_idx >= active {
                        return Err(bad("collocated picture index out of range"));
                    }
                }
            }
            if (p.weighted_pred && sh.slice_type == SliceType::P) || (p.weighted_bipred && sh.slice_type == SliceType::B) {
                let chroma = s.chroma_format_idc != 0 && !s.separate_colour_plane;
                sh.weights = Some(pred_weight_table(&mut b, &sh, chroma)?);
            }
            let five_minus = b.ue()?;
            if five_minus > 4 {
                return Err(bad("bad merge candidate count"));
            }
            sh.max_num_merge_cand = 5 - five_minus;
        }
        sh.qp_delta = b.se()?;
        if p.slice_chroma_qp_offsets_present {
            sh.cb_qp_offset = b.se()?;
            sh.cr_qp_offset = b.se()?;
            if !(-12..=12).contains(&sh.cb_qp_offset) || !(-12..=12).contains(&sh.cr_qp_offset) {
                return Err(bad("chroma QP offset out of range"));
            }
        }
        if p.deblocking_override_enabled && b.flag()? {
            sh.deblocking_disabled = b.flag()?;
            if !sh.deblocking_disabled {
                sh.beta_offset_div2 = b.se()?;
                sh.tc_offset_div2 = b.se()?;
            }
        }
        if p.loop_filter_across_slices && (sh.sao_luma || sh.sao_chroma || !sh.deblocking_disabled) {
            sh.loop_filter_across_slices = b.flag()?;
        }
    }
    sh.num_entry_points = 0;
    if p.tiles.is_some() || p.entropy_coding_sync {
        sh.num_entry_points = b.ue()?;
        let limit = s.width_ctbs() * s.height_ctbs();
        if sh.num_entry_points > limit {
            return Err(bad("too many entry points"));
        }
        if sh.num_entry_points > 0 {
            let width = b.ue()? + 1;
            if width > 32 {
                return Err(bad("bad entry point offset size"));
            }
            for _ in 0..sh.num_entry_points {
                b.bits(width)?;
            }
        }
    }
    if p.slice_header_extension_present {
        let length = b.ue()?;
        if length > 256 {
            return Err(bad("slice header extension too long"));
        }
        for _ in 0..length {
            b.bits(8)?;
        }
    }
    // byte_alignment(): a one, then zeros to the byte boundary.
    if !b.flag()? {
        return Err(bad("bad slice header alignment"));
    }
    while !b.position().is_multiple_of(8) {
        b.flag()?;
    }
    sh.data_offset = 2 + b.position() / 8;
    sh.header_emulation_bytes = escaped_position(nal, sh.data_offset).1;
    Ok(sh)
}

// ---- Decoded picture buffer (8.3.1, 8.3.2, C.5.2) -----------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reference {
    None,
    Short,
    Long,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Picture {
    pub surface: VASurfaceID,
    pub poc: i32,
    pub reference: Reference,
    pub output_needed: bool,
    /// PicLatencyCount (C.5.2.3).
    pub latency: u32,
    pub pts: Duration,
    /// What of the surface is shown, and how.
    pub rect: (u32, u32, u32, u32),
    pub color: ColorInfo,
}

/// The pictures a picture may refer to (8.3.2), by surface: RefPicSetStCurrBefore,
/// RefPicSetStCurrAfter, RefPicSetLtCurr. `None` where the stream names one the buffer doesn't
/// have.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RefSets {
    pub before: Vec<Option<VASurfaceID>>,
    pub after: Vec<Option<VASurfaceID>>,
    pub long: Vec<Option<VASurfaceID>>,
}

#[derive(Default)]
pub struct Dpb {
    pub pictures: Vec<Picture>,
    /// PicOrderCntVal of the previous TemporalId-0 picture that isn't RASL, RADL or a sub-layer
    /// non-reference picture (8.3.1).
    prev_tid0_poc: i32,
}

impl Dpb {
    pub fn clear(&mut self) {
        self.pictures.clear();
        self.prev_tid0_poc = 0;
    }

    pub fn holds(&self, surface: VASurfaceID) -> bool {
        self.pictures.iter().any(|p| p.surface == surface)
    }

    /// PicOrderCntVal of the picture `sh` starts (8.3.1).
    pub fn poc(&mut self, sps: &Sps, sh: &SliceHeader, no_rasl_output: bool) -> i32 {
        let max = sps.max_poc_lsb();
        let lsb = sh.poc_lsb as i32;
        let msb = if sh.nal.is_irap() && no_rasl_output {
            0
        } else {
            let prev_lsb = self.prev_tid0_poc & (max - 1);
            let prev_msb = self.prev_tid0_poc - prev_lsb;
            if lsb < prev_lsb && prev_lsb - lsb >= max / 2 {
                prev_msb + max
            } else if lsb > prev_lsb && lsb - prev_lsb > max / 2 {
                prev_msb - max
            } else {
                prev_msb
            }
        };
        let poc = msb + lsb;
        let n = sh.nal;
        if n.temporal_id == 0 && !n.is_rasl() && !n.is_radl() && !n.is_sub_layer_non_reference() {
            self.prev_tid0_poc = poc;
        }
        poc
    }

    /// Applies the picture's reference picture set: what's referred to keeps (or becomes
    /// long-term) reference, everything else stops being one (8.3.2).
    pub fn apply_rps(&mut self, sps: &Sps, sh: &SliceHeader, poc: i32) -> RefSets {
        if sh.nal.is_idr() {
            for p in &mut self.pictures {
                p.reference = Reference::None;
            }
            return RefSets::default();
        }
        let max = sps.max_poc_lsb();
        let mut keep = vec![false; self.pictures.len()];
        let (mut before, mut after, mut long) = (Vec::new(), Vec::new(), Vec::new());
        // Long-term first: any reference picture can be named.
        let mut long_foll = Vec::new();
        for lt in &sh.long_term {
            let (target, whole) = match lt.msb_cycle {
                Some(cycle) => (lt.poc_lsb as i32 + poc - cycle as i32 * max - (poc & (max - 1)), true),
                None => (lt.poc_lsb as i32, false),
            };
            let found = self.pictures.iter().position(|p| p.reference != Reference::None && if whole { p.poc == target } else { p.poc & (max - 1) == target });
            if lt.used {
                long.push(found);
            } else {
                long_foll.push(found);
            }
        }
        for i in long.iter().chain(&long_foll).flatten() {
            keep[*i] = true;
            self.pictures[*i].reference = Reference::Long;
        }
        // Then short-term, among short-term reference pictures.
        let short = |pictures: &[Picture], target: i32| pictures.iter().position(|p| p.reference == Reference::Short && p.poc == target);
        for &(delta, used) in &sh.short_term.before {
            let found = short(&self.pictures, poc + delta);
            if let Some(i) = found {
                keep[i] = true;
            }
            if used {
                before.push(found);
            }
        }
        for &(delta, used) in &sh.short_term.after {
            let found = short(&self.pictures, poc + delta);
            if let Some(i) = found {
                keep[i] = true;
            }
            if used {
                after.push(found);
            }
        }
        for (p, keep) in self.pictures.iter_mut().zip(keep) {
            if !keep {
                p.reference = Reference::None;
            }
        }
        let surface = |i: &Option<usize>| i.map(|i| self.pictures[i].surface);
        RefSets { before: before.iter().map(surface).collect(), after: after.iter().map(surface).collect(), long: long.iter().map(surface).collect() }
    }

    /// Drops what's neither shown yet nor referred to.
    fn prune(&mut self) {
        self.pictures.retain(|p| p.output_needed || p.reference != Reference::None);
    }

    /// The "bumping" process (C.5.2.4): the waiting picture with the lowest POC is shown.
    fn bump_one(&mut self) -> Option<Picture> {
        let i = self.pictures.iter().enumerate().filter(|(_, p)| p.output_needed).min_by_key(|(_, p)| p.poc).map(|(i, _)| i)?;
        self.pictures[i].output_needed = false;
        let p = self.pictures[i];
        self.prune();
        Some(p)
    }

    fn waiting(&self) -> usize {
        self.pictures.iter().filter(|p| p.output_needed).count()
    }

    fn over_latency(&self, sps: &Sps) -> bool {
        sps.max_latency().is_some_and(|max| self.pictures.iter().any(|p| p.output_needed && p.latency >= max))
    }

    /// Every waiting picture, in output order; the buffer is left empty of them.
    pub fn flush(&mut self) -> Vec<Picture> {
        let mut out = Vec::new();
        while let Some(p) = self.bump_one() {
            out.push(p);
        }
        out
    }

    /// Before a picture is decoded, after its reference picture set (C.5.2.2): what has to be
    /// shown to make room. An IRAP picture starting a new sequence empties the buffer, showing
    /// what's left unless told not to.
    pub fn before_picture(&mut self, sps: &Sps, new_sequence: bool, no_output_of_prior_pics: bool) -> Vec<Picture> {
        if new_sequence {
            let out = if no_output_of_prior_pics { Vec::new() } else { self.flush() };
            self.pictures.clear();
            return out;
        }
        self.prune();
        let mut out = Vec::new();
        while self.waiting() > sps.max_num_reorder as usize || self.over_latency(sps) || self.pictures.len() > sps.max_dec_pic_buffering_minus1 as usize {
            match self.bump_one() {
                Some(p) => out.push(p),
                None => break,
            }
        }
        out
    }

    /// After a picture is decoded (C.5.2.3): it joins the buffer as a short-term reference, and
    /// whatever is now due is shown.
    pub fn add(&mut self, sps: &Sps, picture: Picture) -> Vec<Picture> {
        for p in &mut self.pictures {
            if p.output_needed {
                p.latency += 1;
            }
        }
        self.pictures.push(picture);
        let mut out = Vec::new();
        while self.waiting() > sps.max_num_reorder as usize || self.over_latency(sps) {
            match self.bump_one() {
                Some(p) => out.push(p),
                None => break,
            }
        }
        out
    }

    /// RefPicList0 and RefPicList1 (8.3.4), by surface, `None` for a missing picture.
    pub fn ref_lists(sets: &RefSets, sh: &SliceHeader) -> (Vec<Option<VASurfaceID>>, Vec<Option<VASurfaceID>>) {
        let build = |active: u32, first: &[Option<VASurfaceID>], second: &[Option<VASurfaceID>], entries: &Option<Vec<u32>>| -> Vec<Option<VASurfaceID>> {
            let total = first.len() + second.len() + sets.long.len();
            if active == 0 || total == 0 {
                return Vec::new();
            }
            let wanted = (active as usize).max(total);
            let mut temp = Vec::with_capacity(wanted);
            while temp.len() < wanted {
                for e in first.iter().chain(second).chain(&sets.long) {
                    if temp.len() == wanted {
                        break;
                    }
                    temp.push(*e);
                }
            }
            (0..active as usize).map(|i| entries.as_ref().map_or(temp[i], |e| temp.get(e[i] as usize).copied().flatten())).collect()
        };
        let l0 = build(sh.num_ref_idx_l0_active, &sets.before, &sets.after, &sh.list_entries_l0);
        let l1 = if sh.slice_type == SliceType::B { build(sh.num_ref_idx_l1_active, &sets.after, &sets.before, &sh.list_entries_l1) } else { Vec::new() };
        (l0, l1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nal_headers_read_as_the_spec_lays_them_out() {
        // An IDR_W_RADL, layer 0, TemporalId 0.
        let h = NalHeader::parse(&[0x26, 0x01]).unwrap();
        assert_eq!((h.kind, h.layer, h.temporal_id), (IDR_W_RADL, 0, 0));
        assert!(h.is_idr() && h.is_irap() && h.is_slice());
        // nuh_temporal_id_plus1 of 0 is forbidden.
        assert!(NalHeader::parse(&[0x02, 0x00]).is_none());
        // TRAIL_N (0) is a sub-layer non-reference picture, TRAIL_R (1) isn't.
        assert!(NalHeader::parse(&[0x00, 0x01]).unwrap().is_sub_layer_non_reference());
        assert!(!NalHeader::parse(&[0x02, 0x01]).unwrap().is_sub_layer_non_reference());
    }

    #[test]
    fn ceil_log2_sizes_the_fixed_length_codes() {
        assert_eq!([1, 2, 3, 4, 5, 8, 9].map(ceil_log2), [0, 1, 2, 2, 3, 3, 4]);
    }

    #[test]
    fn a_predicted_set_follows_equations_7_61_and_7_62() {
        // Reference set: S0 = {-1, -3}, S1 = {+2}; deltaRps = -1, every picture used.
        let reference = ShortTermRps { before: vec![(-1, true), (-3, true)], after: vec![(2, true)] };
        // inter_ref_pic_set_prediction_flag 1, delta_rps_sign 1, abs_delta_rps_minus1 0 (ue "1"),
        // then four used_by_curr_pic_flag ones: 1 1 1 1 1 1 1 = 0xFE.
        let data = [0b1111_1110];
        let mut b = bits(&data);
        let rps = ShortTermRps::parse(&mut b, 1, &[reference], false).unwrap();
        // S1's +2 becomes +1; the reference itself is -1; S0's -1, -3 become -2, -4.
        assert_eq!(rps.before, vec![(-1, true), (-2, true), (-4, true)]);
        assert_eq!(rps.after, vec![(1, true)]);
    }

    #[test]
    fn default_scaling_lists_are_tables_7_5_and_7_6() {
        let s = ScalingLists::default();
        assert_eq!(s.x4[5], [16; 16]);
        assert_eq!(s.x8[0][63], 115);
        assert_eq!(s.x32[3][63], 91);
        assert_eq!(s.dc32, [16; 6]);
    }

    #[test]
    fn the_escaped_offset_counts_emulation_prevention_bytes() {
        // 00 00 03 01: the 03 is dropped from the RBSP.
        let nal = [0x02, 0x01, 0x00, 0x00, 0x03, 0x01, 0xff];
        assert_eq!(escaped_position(&nal, 4), (4, 0));
        assert_eq!(escaped_position(&nal, 5), (6, 1));
    }

    #[test]
    fn uniform_tiles_split_as_6_5_1_says() {
        let tiles = Tiles { columns: 3, rows: 2, explicit: None, loop_filter_across_tiles: true };
        let mut sps = test_sps();
        sps.width = 10 * 64;
        sps.height = 5 * 64;
        assert_eq!(tiles.sizes(&sps), (vec![3, 3, 4], vec![2, 3]));
    }

    fn test_sps() -> Sps {
        Sps {
            id: 0,
            profile_idc: 1,
            profile_compatibility: 0,
            chroma_format_idc: 1,
            separate_colour_plane: false,
            width: 64,
            height: 64,
            crop: (0, 0, 0, 0),
            bit_depth_luma: 8,
            bit_depth_chroma: 8,
            log2_max_poc_lsb: 8,
            max_dec_pic_buffering_minus1: 4,
            max_num_reorder: 2,
            max_latency_increase_plus1: 0,
            log2_min_cb_minus3: 0,
            log2_diff_max_min_cb: 3,
            log2_min_tb_minus2: 0,
            log2_diff_max_min_tb: 3,
            max_transform_hierarchy_depth_inter: 0,
            max_transform_hierarchy_depth_intra: 0,
            scaling_list_enabled: false,
            scaling: None,
            amp: false,
            sample_adaptive_offset: false,
            pcm: None,
            short_term_sets: Vec::new(),
            long_term_present: false,
            long_term_sps: Vec::new(),
            temporal_mvp: false,
            strong_intra_smoothing: false,
            vui_color: None,
        }
    }

    #[test]
    fn poc_msb_wraps_both_ways() {
        let sps = test_sps(); // MaxPicOrderCntLsb 256
        let mut dpb = Dpb::default();
        // A CRA picture starting the stream: its MSB is 0.
        let mut sh = slice(CRA, 250);
        assert_eq!(dpb.poc(&sps, &sh, true), 250);
        sh.nal.kind = 1;
        sh.poc_lsb = 4;
        assert_eq!(dpb.poc(&sps, &sh, false), 260);
        sh.poc_lsb = 250;
        assert_eq!(dpb.poc(&sps, &sh, false), 250);
    }

    fn slice(kind: u8, poc_lsb: u32) -> SliceHeader {
        let nal = NalHeader { kind, layer: 0, temporal_id: 0 };
        SliceHeader {
            nal,
            first_in_picture: true,
            no_output_of_prior_pics: false,
            pps_id: 0,
            dependent: false,
            segment_address: 0,
            slice_type: SliceType::P,
            pic_output: true,
            colour_plane_id: 0,
            poc_lsb,
            short_term: ShortTermRps::default(),
            short_term_bits: 0,
            long_term: Vec::new(),
            temporal_mvp: false,
            sao_luma: false,
            sao_chroma: false,
            num_ref_idx_l0_active: 1,
            num_ref_idx_l1_active: 0,
            list_entries_l0: None,
            list_entries_l1: None,
            mvd_l1_zero: false,
            cabac_init: false,
            collocated_from_l0: true,
            collocated_ref_idx: 0,
            weights: None,
            max_num_merge_cand: 5,
            qp_delta: 0,
            cb_qp_offset: 0,
            cr_qp_offset: 0,
            deblocking_disabled: false,
            beta_offset_div2: 0,
            tc_offset_div2: 0,
            loop_filter_across_slices: false,
            num_entry_points: 0,
            data_offset: 0,
            header_emulation_bytes: 0,
        }
    }

    #[test]
    fn list0_repeats_the_sets_until_it_is_full() {
        let sets = RefSets { before: vec![Some(0)], after: vec![Some(1)], long: vec![Some(2)] };
        let mut sh = slice(1, 0);
        sh.slice_type = SliceType::B;
        sh.num_ref_idx_l0_active = 5;
        sh.num_ref_idx_l1_active = 2;
        let (l0, l1) = Dpb::ref_lists(&sets, &sh);
        assert_eq!(l0, vec![Some(0), Some(1), Some(2), Some(0), Some(1)]);
        assert_eq!(l1, vec![Some(1), Some(0)]);
        sh.list_entries_l0 = Some(vec![2, 2, 0, 1, 0]);
        assert_eq!(Dpb::ref_lists(&sets, &sh).0, vec![Some(2), Some(2), Some(0), Some(1), Some(0)]);
    }
}
