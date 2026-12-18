//! What VA-API leaves to the application for AV1: reading OBUs, the sequence header and frame
//! headers, and keeping what the eight reference slots carry from frame to frame (sizes, order
//! hints, loop filter deltas, segmentation, global motion, film grain). The GPU decodes the
//! tiles.
//!
//! Written from the AV1 Bitstream & Decoding Process Specification (v1.0.0 with errata 1);
//! section numbers are that document's. Large scale tile (tile list OBUs) isn't supported.

use super::h264::Bits;
use crate::{Error, Result};

fn bad(what: &str) -> Error {
    Error::Decode(format!("AV1: {what}"))
}

pub const NUM_REF_FRAMES: usize = 8;
pub const REFS_PER_FRAME: usize = 7;
pub const PRIMARY_REF_NONE: u32 = 7;
const LAST_FRAME: usize = 1;
const GOLDEN_FRAME: usize = 4;
const BWDREF_FRAME: usize = 5;
const ALTREF2_FRAME: usize = 6;
const ALTREF_FRAME: usize = 7;
const WARPEDMODEL_PREC_BITS: u32 = 16;
const SUPERRES_NUM: u32 = 8;
const SUPERRES_DENOM_MIN: u32 = 9;
const MAX_TILE_WIDTH: u32 = 4096;
const MAX_TILE_AREA: u32 = 4096 * 2304;
const MAX_TILE_ROWS: u32 = 64;
const MAX_TILE_COLS: u32 = 64;

// ---- Bit reading (4.10) -----------------------------------------------------------------------

/// The AV1 descriptors on top of the plain bit reader.
trait Av1Bits {
    fn f(&mut self, n: u32) -> Result<u32>;
    fn su(&mut self, n: u32) -> Result<i32>;
    fn ns(&mut self, n: u32) -> Result<u32>;
    fn uvlc(&mut self) -> Result<u32>;
    fn byte_alignment(&mut self) -> Result<()>;
}

impl Av1Bits for Bits<'_> {
    fn f(&mut self, n: u32) -> Result<u32> {
        self.bits(n)
    }
    /// su(n) (4.10.6).
    fn su(&mut self, n: u32) -> Result<i32> {
        let value = self.bits(n)? as i64;
        let sign = 1i64 << (n - 1);
        Ok(if value & sign != 0 { value - 2 * sign } else { value } as i32)
    }
    /// ns(n) (4.10.7): a value in 0..n, nearly uniformly coded.
    fn ns(&mut self, n: u32) -> Result<u32> {
        if n <= 1 {
            return Ok(0);
        }
        let w = 32 - n.leading_zeros(); // FloorLog2(n) + 1
        let m = (1u32 << w) - n;
        let v = self.bits(w - 1)?;
        if v < m {
            return Ok(v);
        }
        Ok((v << 1) - m + self.bits(1)?)
    }
    /// uvlc() (4.10.3).
    fn uvlc(&mut self) -> Result<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros >= 32 {
                return Ok(u32::MAX);
            }
        }
        Ok(((1u64 << zeros) - 1 + u64::from(self.bits(zeros)?)) as u32)
    }
    fn byte_alignment(&mut self) -> Result<()> {
        while !self.position().is_multiple_of(8) {
            self.flag()?;
        }
        Ok(())
    }
}

/// leb128() (4.10.5), from a byte slice: the value and how many bytes it took.
pub fn leb128(data: &[u8]) -> Option<(u64, usize)> {
    let mut value = 0u64;
    for (i, &byte) in data.iter().take(8).enumerate() {
        value |= u64::from(byte & 0x7f) << (i * 7);
        if byte & 0x80 == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

// ---- OBUs (5.3) -----------------------------------------------------------------------------

pub const OBU_SEQUENCE_HEADER: u8 = 1;
pub const OBU_TEMPORAL_DELIMITER: u8 = 2;
pub const OBU_FRAME_HEADER: u8 = 3;
pub const OBU_TILE_GROUP: u8 = 4;
pub const OBU_FRAME: u8 = 6;
pub const OBU_REDUNDANT_FRAME_HEADER: u8 = 7;

/// One OBU of a temporal unit: its header fields and payload.
#[derive(Clone, Copy, Debug)]
pub struct Obu<'a> {
    pub kind: u8,
    /// temporal_id and spatial_id, when the OBU has an extension header.
    pub layer: Option<(u32, u32)>,
    pub payload: &'a [u8],
}

/// The OBUs of `data` (low overhead format, 5.2: each with a size field, except perhaps the
/// last, which then runs to the end).
pub fn obus(data: &[u8]) -> Result<Vec<Obu<'_>>> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < data.len() {
        let header = data[at];
        if header & 0x80 != 0 {
            return Err(bad("OBU forbidden bit set"));
        }
        let kind = header >> 3 & 0xf;
        let extension = header & 4 != 0;
        let has_size = header & 2 != 0;
        at += 1;
        let layer = if extension {
            let e = *data.get(at).ok_or_else(|| bad("OBU header cut short"))?;
            at += 1;
            Some((u32::from(e >> 5), u32::from(e >> 3 & 3)))
        } else {
            None
        };
        let size = if has_size {
            let (size, used) = leb128(&data[at..]).ok_or_else(|| bad("bad OBU size"))?;
            at += used;
            usize::try_from(size).map_err(|_| bad("bad OBU size"))?
        } else {
            data.len() - at
        };
        let end = at.checked_add(size).filter(|e| *e <= data.len()).ok_or_else(|| bad("OBU runs past its data"))?;
        out.push(Obu { kind, layer, payload: &data[at..end] });
        at = end;
    }
    Ok(out)
}

// ---- Sequence header (5.5) ------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SequenceHeader {
    pub profile: u32,
    pub still_picture: bool,
    pub reduced_still_picture_header: bool,
    pub operating_point_idc: u32,
    pub decoder_model_info_present: bool,
    pub equal_picture_interval: bool,
    pub buffer_removal_time_length: u32,
    pub frame_presentation_time_length: u32,
    /// decoder_model_present_for_this_op and operating_point_idc, per operating point.
    pub operating_points: Vec<(bool, u32)>,
    pub frame_width_bits: u32,
    pub frame_height_bits: u32,
    pub max_frame_width: u32,
    pub max_frame_height: u32,
    pub frame_id_numbers_present: bool,
    pub delta_frame_id_length: u32,
    pub frame_id_length: u32,
    pub use_128x128_superblock: bool,
    pub enable_filter_intra: bool,
    pub enable_intra_edge_filter: bool,
    pub enable_interintra_compound: bool,
    pub enable_masked_compound: bool,
    pub enable_warped_motion: bool,
    pub enable_dual_filter: bool,
    pub enable_order_hint: bool,
    pub enable_jnt_comp: bool,
    pub enable_ref_frame_mvs: bool,
    /// 0, 1, or 2 for SELECT_SCREEN_CONTENT_TOOLS.
    pub seq_force_screen_content_tools: u32,
    /// 0, 1, or 2 for SELECT_INTEGER_MV.
    pub seq_force_integer_mv: u32,
    pub order_hint_bits: u32,
    pub enable_superres: bool,
    pub enable_cdef: bool,
    pub enable_restoration: bool,
    pub color: ColorConfig,
    pub film_grain_params_present: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorConfig {
    pub bit_depth: u32,
    pub mono_chrome: bool,
    pub color_description_present: bool,
    pub color_primaries: u32,
    pub transfer_characteristics: u32,
    pub matrix_coefficients: u32,
    pub color_range: bool,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub chroma_sample_position: u32,
    pub separate_uv_delta_q: bool,
}

impl SequenceHeader {
    pub fn num_planes(&self) -> u32 {
        if self.color.mono_chrome { 1 } else { 3 }
    }
}

fn color_config(b: &mut Bits, profile: u32) -> Result<ColorConfig> {
    let high_bitdepth = b.flag()?;
    let bit_depth = if profile == 2 && high_bitdepth {
        if b.flag()? { 12 } else { 10 }
    } else if high_bitdepth {
        10
    } else {
        8
    };
    let mono_chrome = profile != 1 && b.flag()?;
    let color_description_present = b.flag()?;
    let (color_primaries, transfer_characteristics, matrix_coefficients) = if color_description_present { (b.f(8)?, b.f(8)?, b.f(8)?) } else { (2, 2, 2) };
    let mut c = ColorConfig {
        bit_depth,
        mono_chrome,
        color_description_present,
        color_primaries,
        transfer_characteristics,
        matrix_coefficients,
        color_range: false,
        subsampling_x: true,
        subsampling_y: true,
        chroma_sample_position: 0,
        separate_uv_delta_q: false,
    };
    if mono_chrome {
        c.color_range = b.flag()?;
        return Ok(c);
    }
    // BT.709 primaries, sRGB transfer and the identity matrix: 4:4:4 RGB.
    if color_primaries == 1 && transfer_characteristics == 13 && matrix_coefficients == 0 {
        c.color_range = true;
        c.subsampling_x = false;
        c.subsampling_y = false;
    } else {
        c.color_range = b.flag()?;
        match profile {
            0 => {}
            1 => (c.subsampling_x, c.subsampling_y) = (false, false),
            _ if bit_depth == 12 => {
                c.subsampling_x = b.flag()?;
                c.subsampling_y = c.subsampling_x && b.flag()?;
            }
            _ => (c.subsampling_x, c.subsampling_y) = (true, false),
        }
        if c.subsampling_x && c.subsampling_y {
            c.chroma_sample_position = b.f(2)?;
        }
    }
    c.separate_uv_delta_q = b.flag()?;
    Ok(c)
}

pub fn parse_sequence_header(payload: &[u8]) -> Result<SequenceHeader> {
    let mut b = Bits::named(payload, "AV1");
    let profile = b.f(3)?;
    if profile > 2 {
        return Err(bad("unknown profile"));
    }
    let still_picture = b.flag()?;
    let reduced_still_picture_header = b.flag()?;
    let mut decoder_model_info_present = false;
    let mut equal_picture_interval = false;
    let mut buffer_removal_time_length = 0;
    let mut frame_presentation_time_length = 0;
    let mut operating_points = Vec::new();
    if reduced_still_picture_header {
        b.f(5)?; // seq_level_idx[0]
        operating_points.push((false, 0));
    } else {
        if b.flag()? {
            // timing_info()
            b.f(32)?;
            b.f(32)?;
            equal_picture_interval = b.flag()?;
            if equal_picture_interval {
                b.uvlc()?;
            }
            decoder_model_info_present = b.flag()?;
        } else {
            decoder_model_info_present = false;
        }
        let mut buffer_delay_length = 0;
        if decoder_model_info_present {
            buffer_delay_length = b.f(5)? + 1;
            b.f(32)?; // num_units_in_decoding_tick
            buffer_removal_time_length = b.f(5)? + 1;
            frame_presentation_time_length = b.f(5)? + 1;
        }
        let initial_display_delay_present = b.flag()?;
        let count = b.f(5)? + 1;
        for _ in 0..count {
            let idc = b.f(12)?;
            let level = b.f(5)?;
            if level > 7 {
                b.flag()?; // seq_tier
            }
            let mut model_present = false;
            if decoder_model_info_present {
                model_present = b.flag()?;
                if model_present {
                    b.f(buffer_delay_length)?; // decoder_buffer_delay
                    b.f(buffer_delay_length)?; // encoder_buffer_delay
                    b.flag()?; // low_delay_mode_flag
                }
            }
            if initial_display_delay_present && b.flag()? {
                b.f(4)?;
            }
            operating_points.push((model_present, idc));
        }
    }
    let operating_point_idc = operating_points[0].1;
    let frame_width_bits = b.f(4)? + 1;
    let frame_height_bits = b.f(4)? + 1;
    let max_frame_width = b.f(frame_width_bits)? + 1;
    let max_frame_height = b.f(frame_height_bits)? + 1;
    let frame_id_numbers_present = !reduced_still_picture_header && b.flag()?;
    let (mut delta_frame_id_length, mut frame_id_length) = (0, 0);
    if frame_id_numbers_present {
        delta_frame_id_length = b.f(4)? + 2;
        frame_id_length = b.f(3)? + 1 + delta_frame_id_length;
    }
    let use_128x128_superblock = b.flag()?;
    let enable_filter_intra = b.flag()?;
    let enable_intra_edge_filter = b.flag()?;
    let mut s = SequenceHeader {
        profile,
        still_picture,
        reduced_still_picture_header,
        operating_point_idc,
        decoder_model_info_present,
        equal_picture_interval,
        buffer_removal_time_length,
        frame_presentation_time_length,
        operating_points,
        frame_width_bits,
        frame_height_bits,
        max_frame_width,
        max_frame_height,
        frame_id_numbers_present,
        delta_frame_id_length,
        frame_id_length,
        use_128x128_superblock,
        enable_filter_intra,
        enable_intra_edge_filter,
        enable_interintra_compound: false,
        enable_masked_compound: false,
        enable_warped_motion: false,
        enable_dual_filter: false,
        enable_order_hint: false,
        enable_jnt_comp: false,
        enable_ref_frame_mvs: false,
        seq_force_screen_content_tools: 2,
        seq_force_integer_mv: 2,
        order_hint_bits: 0,
        enable_superres: false,
        enable_cdef: false,
        enable_restoration: false,
        color: ColorConfig {
            bit_depth: 8,
            mono_chrome: false,
            color_description_present: false,
            color_primaries: 2,
            transfer_characteristics: 2,
            matrix_coefficients: 2,
            color_range: false,
            subsampling_x: true,
            subsampling_y: true,
            chroma_sample_position: 0,
            separate_uv_delta_q: false,
        },
        film_grain_params_present: false,
    };
    if !reduced_still_picture_header {
        s.enable_interintra_compound = b.flag()?;
        s.enable_masked_compound = b.flag()?;
        s.enable_warped_motion = b.flag()?;
        s.enable_dual_filter = b.flag()?;
        s.enable_order_hint = b.flag()?;
        if s.enable_order_hint {
            s.enable_jnt_comp = b.flag()?;
            s.enable_ref_frame_mvs = b.flag()?;
        }
        s.seq_force_screen_content_tools = if b.flag()? { 2 } else { b.f(1)? };
        s.seq_force_integer_mv = if s.seq_force_screen_content_tools > 0 {
            if b.flag()? { 2 } else { b.f(1)? }
        } else {
            2
        };
        if s.enable_order_hint {
            s.order_hint_bits = b.f(3)? + 1;
        }
    }
    s.enable_superres = b.flag()?;
    s.enable_cdef = b.flag()?;
    s.enable_restoration = b.flag()?;
    s.color = color_config(&mut b, profile)?;
    s.film_grain_params_present = b.flag()?;
    Ok(s)
}

// ---- Frame header (5.9) -------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FrameType {
    #[default]
    Key,
    Inter,
    IntraOnly,
    Switch,
}

impl FrameType {
    pub fn number(self) -> u32 {
        self as u32
    }
    fn from(v: u32) -> FrameType {
        match v {
            0 => FrameType::Key,
            1 => FrameType::Inter,
            2 => FrameType::IntraOnly,
            _ => FrameType::Switch,
        }
    }
}

/// Segmentation_Feature_Bits, _Signed and _Max (5.9.14).
const SEG_FEATURE_BITS: [u32; 8] = [8, 6, 6, 6, 6, 3, 0, 0];
const SEG_FEATURE_SIGNED: [bool; 8] = [true, true, true, true, true, false, false, false];
const SEG_FEATURE_MAX: [i32; 8] = [255, 63, 63, 63, 63, 7, 0, 0];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Segmentation {
    pub enabled: bool,
    pub update_map: bool,
    pub temporal_update: bool,
    pub update_data: bool,
    /// FeatureEnabled as a bit mask per segment, and FeatureData.
    pub feature_mask: [u8; 8],
    pub feature_data: [[i16; 8]; 8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoopFilterDeltas {
    pub ref_deltas: [i8; 8],
    pub mode_deltas: [i8; 2],
}

impl Default for LoopFilterDeltas {
    /// The values setup_past_independence() gives (7.20... 6.8.10).
    fn default() -> Self {
        LoopFilterDeltas { ref_deltas: [1, 0, 0, 0, -1, 0, -1, -1], mode_deltas: [0, 0] }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct FilmGrain {
    pub apply_grain: bool,
    pub grain_seed: u32,
    pub update_grain: bool,
    pub num_y_points: usize,
    pub point_y_value: [u8; 14],
    pub point_y_scaling: [u8; 14],
    pub chroma_scaling_from_luma: bool,
    pub num_cb_points: usize,
    pub point_cb_value: [u8; 10],
    pub point_cb_scaling: [u8; 10],
    pub num_cr_points: usize,
    pub point_cr_value: [u8; 10],
    pub point_cr_scaling: [u8; 10],
    pub grain_scaling_minus_8: u32,
    pub ar_coeff_lag: u32,
    /// ar_coeffs_*_plus_128 minus 128.
    pub ar_coeffs_y: [i8; 24],
    pub ar_coeffs_cb: [i8; 25],
    pub ar_coeffs_cr: [i8; 25],
    pub ar_coeff_shift_minus_6: u32,
    pub grain_scale_shift: u32,
    pub cb_mult: u32,
    pub cb_luma_mult: u32,
    pub cb_offset: u32,
    pub cr_mult: u32,
    pub cr_luma_mult: u32,
    pub cr_offset: u32,
    pub overlap_flag: bool,
    pub clip_to_restricted_range: bool,
}

/// Global motion of one reference frame: GmType and gm_params.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlobalMotion {
    /// 0 identity, 1 translation, 2 rotzoom, 3 affine.
    pub kind: u32,
    pub params: [i32; 6],
}

impl Default for GlobalMotion {
    fn default() -> Self {
        GlobalMotion { kind: 0, params: DEFAULT_GM_PARAMS }
    }
}

const DEFAULT_GM_PARAMS: [i32; 6] = [0, 0, 1 << WARPEDMODEL_PREC_BITS, 0, 0, 1 << WARPEDMODEL_PREC_BITS];

/// How the frame is split into tiles (5.9.15).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TileInfo {
    pub uniform: bool,
    pub cols: u32,
    pub rows: u32,
    pub cols_log2: u32,
    pub rows_log2: u32,
    /// Width of each column and height of each row, in superblocks.
    pub col_sbs: Vec<u32>,
    pub row_sbs: Vec<u32>,
    pub context_update_tile_id: u32,
    pub tile_size_bytes: u32,
}

/// A frame header (uncompressed_header()), with the values it takes from the reference slots
/// filled in.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FrameHeader {
    pub show_existing_frame: bool,
    pub frame_to_show_map_idx: usize,
    pub frame_type: FrameType,
    pub show_frame: bool,
    pub showable_frame: bool,
    pub error_resilient_mode: bool,
    pub disable_cdf_update: bool,
    pub allow_screen_content_tools: bool,
    pub force_integer_mv: bool,
    pub current_frame_id: u32,
    pub frame_size_override: bool,
    pub order_hint: u32,
    pub primary_ref_frame: u32,
    pub refresh_frame_flags: u32,
    pub ref_frame_idx: [usize; REFS_PER_FRAME],
    pub allow_high_precision_mv: bool,
    pub use_ref_frame_mvs: bool,
    pub allow_intrabc: bool,
    pub frame_width: u32,
    pub frame_height: u32,
    pub upscaled_width: u32,
    pub render_width: u32,
    pub render_height: u32,
    pub use_superres: bool,
    pub superres_denom: u32,
    pub mi_cols: u32,
    pub mi_rows: u32,
    /// 0..=3, or 4 for SWITCHABLE.
    pub interpolation_filter: u32,
    pub is_motion_mode_switchable: bool,
    pub disable_frame_end_update_cdf: bool,
    pub tiles: TileInfo,
    pub base_q_idx: u32,
    pub delta_q_y_dc: i32,
    pub delta_q_u_dc: i32,
    pub delta_q_u_ac: i32,
    pub delta_q_v_dc: i32,
    pub delta_q_v_ac: i32,
    pub using_qmatrix: bool,
    pub qm_y: u32,
    pub qm_u: u32,
    pub qm_v: u32,
    pub segmentation: Segmentation,
    pub delta_q_present: bool,
    pub delta_q_res: u32,
    pub delta_lf_present: bool,
    pub delta_lf_res: u32,
    pub delta_lf_multi: bool,
    pub coded_lossless: bool,
    pub all_lossless: bool,
    pub loop_filter_level: [u32; 4],
    pub loop_filter_sharpness: u32,
    pub loop_filter_delta_enabled: bool,
    pub loop_filter_delta_update: bool,
    pub loop_filter_deltas: LoopFilterDeltas,
    pub cdef_damping_minus_3: u32,
    pub cdef_bits: u32,
    /// Primary strength and secondary strength as coded (3 stands for 4), per entry.
    pub cdef_y: [(u32, u32); 8],
    pub cdef_uv: [(u32, u32); 8],
    /// FrameRestorationType per plane: 0 none, 1 Wiener, 2 self-guided, 3 switchable.
    pub restoration_type: [u32; 3],
    pub lr_unit_shift: u32,
    pub lr_uv_shift: u32,
    /// 0 ONLY_4X4, 1 TX_MODE_LARGEST, 2 TX_MODE_SELECT.
    pub tx_mode: u32,
    pub reference_select: bool,
    pub skip_mode_present: bool,
    pub allow_warped_motion: bool,
    pub reduced_tx_set: bool,
    /// Per reference frame LAST_FRAME..ALTREF_FRAME (index 0 is LAST).
    pub global_motion: [GlobalMotion; REFS_PER_FRAME],
    pub film_grain: FilmGrain,
}

impl FrameHeader {
    pub fn is_intra(&self) -> bool {
        matches!(self.frame_type, FrameType::Key | FrameType::IntraOnly)
    }
}

/// What a reference slot holds of the frame last stored there (7.20), as far as headers go.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SlotState {
    pub valid: bool,
    pub frame_id: u32,
    pub frame_type: FrameType,
    pub upscaled_width: u32,
    pub frame_width: u32,
    pub frame_height: u32,
    pub render_width: u32,
    pub render_height: u32,
    pub order_hint: u32,
    pub global_motion: [GlobalMotion; REFS_PER_FRAME],
    pub loop_filter_deltas: LoopFilterDeltas,
    pub segmentation: Segmentation,
    pub film_grain: FilmGrain,
    pub bit_depth: u32,
}

/// The reference slots' header state, carried from frame to frame.
#[derive(Clone, Debug, Default)]
pub struct State {
    pub slots: [SlotState; NUM_REF_FRAMES],
}

/// One reading of the frame header: the header, and the operating point's layer, for
/// buffer_removal_time.
pub struct HeaderContext<'a> {
    pub seq: &'a SequenceHeader,
    pub layer: Option<(u32, u32)>,
}

impl State {
    fn relative_dist(seq: &SequenceHeader, a: u32, b: u32) -> i32 {
        if !seq.enable_order_hint {
            return 0;
        }
        let bits = seq.order_hint_bits;
        let diff = a as i32 - b as i32;
        let m = 1i32 << (bits - 1);
        (diff & (m - 1)) - (diff & m)
    }

    /// set_frame_refs() (7.8): the references of a frame using short signaling.
    fn set_frame_refs(&self, seq: &SequenceHeader, h: &mut FrameHeader, last: usize, gold: usize) -> Result<()> {
        let mut idx = [-1i32; REFS_PER_FRAME];
        idx[0] = last as i32;
        idx[GOLDEN_FRAME - LAST_FRAME] = gold as i32;
        let mut used = [false; NUM_REF_FRAMES];
        used[last] = true;
        used[gold] = true;
        let cur = 1i32 << (seq.order_hint_bits - 1);
        let shifted: [i32; NUM_REF_FRAMES] = std::array::from_fn(|i| cur + Self::relative_dist(seq, self.slots[i].order_hint, h.order_hint));
        if shifted[last] >= cur || shifted[gold] >= cur {
            return Err(bad("bad short reference signaling"));
        }
        let pick = |used: &[bool; NUM_REF_FRAMES], take: &dyn Fn(i32, Option<i32>) -> bool| {
            let mut best: Option<(usize, i32)> = None;
            for i in 0..NUM_REF_FRAMES {
                let hint = shifted[i];
                if !used[i] && take(hint, best.map(|b| b.1)) {
                    best = Some((i, hint));
                }
            }
            best.map(|b| b.0)
        };
        let latest_backward = |hint: i32, best: Option<i32>| hint >= cur && best.is_none_or(|b| hint >= b);
        let earliest_backward = |hint: i32, best: Option<i32>| hint >= cur && best.is_none_or(|b| hint < b);
        let latest_forward = |hint: i32, best: Option<i32>| hint < cur && best.is_none_or(|b| hint >= b);
        if let Some(r) = pick(&used, &latest_backward) {
            idx[ALTREF_FRAME - LAST_FRAME] = r as i32;
            used[r] = true;
        }
        if let Some(r) = pick(&used, &earliest_backward) {
            idx[BWDREF_FRAME - LAST_FRAME] = r as i32;
            used[r] = true;
        }
        if let Some(r) = pick(&used, &earliest_backward) {
            idx[ALTREF2_FRAME - LAST_FRAME] = r as i32;
            used[r] = true;
        }
        for frame in [2, 3, BWDREF_FRAME, ALTREF2_FRAME, ALTREF_FRAME] {
            if idx[frame - LAST_FRAME] < 0
                && let Some(r) = pick(&used, &latest_forward)
            {
                idx[frame - LAST_FRAME] = r as i32;
                used[r] = true;
            }
        }
        // Whatever's left refers to the frame with the earliest order hint.
        let mut earliest: Option<(usize, i32)> = None;
        for (i, hint) in shifted.iter().enumerate() {
            if earliest.is_none_or(|e| *hint < e.1) {
                earliest = Some((i, *hint));
            }
        }
        let fallback = earliest.map_or(0, |e| e.0);
        for (slot, i) in h.ref_frame_idx.iter_mut().zip(idx) {
            *slot = if i < 0 { fallback } else { i as usize };
        }
        Ok(())
    }

    /// The frame header in `b`, uncompressed_header() (5.9.2) and what it takes from the slots.
    pub fn frame_header(&self, ctx: &HeaderContext, b: &mut Bits) -> Result<FrameHeader> {
        let seq = ctx.seq;
        let mut h = FrameHeader::default();
        let id_len = seq.frame_id_length;
        let all_frames = (1u32 << NUM_REF_FRAMES) - 1;
        let temporal_point_info = |b: &mut Bits| -> Result<()> {
            b.f(seq.frame_presentation_time_length)?;
            Ok(())
        };
        if seq.reduced_still_picture_header {
            h.frame_type = FrameType::Key;
            h.show_frame = true;
        } else {
            h.show_existing_frame = b.flag()?;
            if h.show_existing_frame {
                h.frame_to_show_map_idx = b.f(3)? as usize;
                if seq.decoder_model_info_present && !seq.equal_picture_interval {
                    temporal_point_info(b)?;
                }
                if seq.frame_id_numbers_present {
                    b.f(id_len)?; // display_frame_id
                }
                let slot = &self.slots[h.frame_to_show_map_idx];
                if !slot.valid {
                    return Err(bad("shows a frame that isn't there"));
                }
                h.frame_type = slot.frame_type;
                h.refresh_frame_flags = if h.frame_type == FrameType::Key { all_frames } else { 0 };
                h.film_grain = slot.film_grain;
                h.show_frame = true;
                return Ok(h);
            }
            h.frame_type = FrameType::from(b.f(2)?);
            h.show_frame = b.flag()?;
            if h.show_frame && seq.decoder_model_info_present && !seq.equal_picture_interval {
                temporal_point_info(b)?;
            }
            h.showable_frame = if h.show_frame { h.frame_type != FrameType::Key } else { b.flag()? };
            h.error_resilient_mode = if h.frame_type == FrameType::Switch || (h.frame_type == FrameType::Key && h.show_frame) { true } else { b.flag()? };
        }
        // A shown key frame resets the slots' order hints (as far as this frame sees them).
        let mut slots = self.slots;
        if h.frame_type == FrameType::Key && h.show_frame {
            for s in &mut slots {
                s.valid = false;
                s.order_hint = 0;
            }
        }
        h.disable_cdf_update = b.flag()?;
        h.allow_screen_content_tools = if seq.seq_force_screen_content_tools == 2 { b.flag()? } else { seq.seq_force_screen_content_tools == 1 };
        h.force_integer_mv = if h.allow_screen_content_tools {
            if seq.seq_force_integer_mv == 2 { b.flag()? } else { seq.seq_force_integer_mv == 1 }
        } else {
            false
        };
        if h.is_intra() {
            h.force_integer_mv = true;
        }
        if seq.frame_id_numbers_present {
            h.current_frame_id = b.f(id_len)?;
            // mark_ref_frames(): slots too far back in frame id terms are no longer valid.
            let diff_len = seq.delta_frame_id_length;
            for s in &mut slots {
                if h.frame_type == FrameType::Key && h.show_frame {
                    continue;
                }
                let cur = h.current_frame_id;
                if cur > 1 << diff_len {
                    if s.frame_id > cur || s.frame_id < cur - (1 << diff_len) {
                        s.valid = false;
                    }
                } else if s.frame_id > cur && s.frame_id < (1 << id_len) + cur - (1 << diff_len) {
                    s.valid = false;
                }
            }
        }
        h.frame_size_override = if h.frame_type == FrameType::Switch {
            true
        } else if seq.reduced_still_picture_header {
            false
        } else {
            b.flag()?
        };
        h.order_hint = b.f(seq.order_hint_bits)?;
        h.primary_ref_frame = if h.is_intra() || h.error_resilient_mode { PRIMARY_REF_NONE } else { b.f(3)? };
        if seq.decoder_model_info_present && b.flag()? {
            // buffer_removal_time_present_flag
            for &(model_present, idc) in &seq.operating_points {
                if model_present {
                    let (temporal, spatial) = ctx.layer.unwrap_or((0, 0));
                    let in_temporal = idc >> temporal & 1 == 1;
                    let in_spatial = idc >> (spatial + 8) & 1 == 1;
                    if idc == 0 || (in_temporal && in_spatial) {
                        b.f(seq.buffer_removal_time_length)?;
                    }
                }
            }
        }
        h.refresh_frame_flags = if h.frame_type == FrameType::Switch || (h.frame_type == FrameType::Key && h.show_frame) { all_frames } else { b.f(8)? };
        if (!h.is_intra() || h.refresh_frame_flags != all_frames) && h.error_resilient_mode && seq.enable_order_hint {
            for s in &mut slots {
                let hint = b.f(seq.order_hint_bits)?;
                if hint != s.order_hint || !s.valid {
                    // A frame that's missing; the stream says what its order hint was.
                    s.order_hint = hint;
                    s.valid = false;
                }
            }
        }
        if h.is_intra() {
            self.frame_size(seq, &mut h, b)?;
            render_size(&mut h, b)?;
            if h.allow_screen_content_tools && h.upscaled_width == h.frame_width {
                h.allow_intrabc = b.flag()?;
            }
        } else {
            let short = seq.enable_order_hint && b.flag()?;
            if short {
                let last = b.f(3)? as usize;
                let gold = b.f(3)? as usize;
                let view = State { slots };
                view.set_frame_refs(seq, &mut h, last, gold)?;
            }
            for idx in h.ref_frame_idx.iter_mut() {
                if !short {
                    *idx = b.f(3)? as usize;
                }
                if seq.frame_id_numbers_present {
                    b.f(seq.delta_frame_id_length)?; // delta_frame_id_minus_1
                }
            }
            if h.frame_size_override && !h.error_resilient_mode {
                // frame_size_with_refs()
                let mut found = false;
                for i in 0..REFS_PER_FRAME {
                    if b.flag()? {
                        let s = &slots[h.ref_frame_idx[i]];
                        h.upscaled_width = s.upscaled_width;
                        h.frame_width = s.upscaled_width;
                        h.frame_height = s.frame_height;
                        h.render_width = s.render_width;
                        h.render_height = s.render_height;
                        found = true;
                        break;
                    }
                }
                if found {
                    superres_params(seq, &mut h, b)?;
                    compute_image_size(&mut h);
                } else {
                    self.frame_size(seq, &mut h, b)?;
                    render_size(&mut h, b)?;
                }
            } else {
                self.frame_size(seq, &mut h, b)?;
                render_size(&mut h, b)?;
            }
            h.allow_high_precision_mv = if h.force_integer_mv { false } else { b.flag()? };
            h.interpolation_filter = if b.flag()? { 4 } else { b.f(2)? };
            h.is_motion_mode_switchable = b.flag()?;
            h.use_ref_frame_mvs = if h.error_resilient_mode || !seq.enable_ref_frame_mvs { false } else { b.flag()? };
        }
        h.disable_frame_end_update_cdf = if seq.reduced_still_picture_header || h.disable_cdf_update { true } else { b.flag()? };
        // What the primary reference frame carries over (load_previous()), or the defaults
        // (setup_past_independence()).
        let previous = (h.primary_ref_frame != PRIMARY_REF_NONE).then(|| slots[h.ref_frame_idx[h.primary_ref_frame as usize]]);
        let prev_gm = previous.map_or([GlobalMotion::default(); REFS_PER_FRAME], |p| p.global_motion);
        h.loop_filter_deltas = previous.map_or_else(LoopFilterDeltas::default, |p| p.loop_filter_deltas);
        let prev_segmentation = previous.map(|p| p.segmentation).unwrap_or_default();
        h.tiles = tile_info(seq, &h, b)?;
        quantization_params(seq, &mut h, b)?;
        segmentation_params(&mut h, b, prev_segmentation)?;
        // delta_q_params() and delta_lf_params()
        if h.base_q_idx > 0 {
            h.delta_q_present = b.flag()?;
        }
        if h.delta_q_present {
            h.delta_q_res = b.f(2)?;
            if !h.allow_intrabc {
                h.delta_lf_present = b.flag()?;
            }
            if h.delta_lf_present {
                h.delta_lf_res = b.f(2)?;
                h.delta_lf_multi = b.flag()?;
            }
        }
        h.coded_lossless = (0..8).all(|segment| {
            let q = qindex(&h, segment);
            q == 0 && h.delta_q_y_dc == 0 && h.delta_q_u_ac == 0 && h.delta_q_u_dc == 0 && h.delta_q_v_ac == 0 && h.delta_q_v_dc == 0
        });
        h.all_lossless = h.coded_lossless && h.frame_width == h.upscaled_width;
        loop_filter_params(seq, &mut h, b)?;
        cdef_params(seq, &mut h, b)?;
        lr_params(seq, &mut h, b)?;
        h.tx_mode = if h.coded_lossless {
            0
        } else if b.flag()? {
            2
        } else {
            1
        };
        h.reference_select = !h.is_intra() && b.flag()?;
        if self.skip_mode_allowed(seq, &h, &slots) {
            h.skip_mode_present = b.flag()?;
        }
        h.allow_warped_motion = !(h.is_intra() || h.error_resilient_mode || !seq.enable_warped_motion) && b.flag()?;
        h.reduced_tx_set = b.flag()?;
        global_motion_params(&mut h, b, &prev_gm)?;
        film_grain_params(seq, &mut h, b, &slots)?;
        Ok(h)
    }

    /// frame_size() (5.9.5), with superres_params() and compute_image_size().
    fn frame_size(&self, seq: &SequenceHeader, h: &mut FrameHeader, b: &mut Bits) -> Result<()> {
        if h.frame_size_override {
            h.frame_width = b.f(seq.frame_width_bits)? + 1;
            h.frame_height = b.f(seq.frame_height_bits)? + 1;
        } else {
            h.frame_width = seq.max_frame_width;
            h.frame_height = seq.max_frame_height;
        }
        h.upscaled_width = h.frame_width;
        superres_params(seq, h, b)?;
        compute_image_size(h);
        Ok(())
    }

    /// skip_mode_params() (5.9.22): whether skip_mode_present is coded.
    fn skip_mode_allowed(&self, seq: &SequenceHeader, h: &FrameHeader, slots: &[SlotState; NUM_REF_FRAMES]) -> bool {
        if h.is_intra() || !h.reference_select || !seq.enable_order_hint {
            return false;
        }
        let dist = |a: u32, b: u32| Self::relative_dist(seq, a, b);
        let (mut forward, mut backward): (Option<u32>, Option<u32>) = (None, None);
        for &idx in &h.ref_frame_idx {
            let hint = slots[idx].order_hint;
            if dist(hint, h.order_hint) < 0 {
                if forward.is_none_or(|f| dist(hint, f) > 0) {
                    forward = Some(hint);
                }
            } else if dist(hint, h.order_hint) > 0 && backward.is_none_or(|bw| dist(hint, bw) < 0) {
                backward = Some(hint);
            }
        }
        let Some(forward) = forward else { return false };
        if backward.is_some() {
            return true;
        }
        h.ref_frame_idx.iter().any(|&idx| dist(slots[idx].order_hint, forward) < 0)
    }

    /// The reference frame update process (7.20): the slots `h.refresh_frame_flags` names take
    /// this frame's state.
    pub fn update(&mut self, seq: &SequenceHeader, h: &FrameHeader) {
        if h.show_existing_frame {
            if h.frame_type == FrameType::Key {
                // The shown key frame is loaded (7.21), then stored in every slot.
                let shown = self.slots[h.frame_to_show_map_idx];
                self.slots = [shown; NUM_REF_FRAMES];
            }
            return;
        }
        let state = SlotState {
            valid: true,
            frame_id: h.current_frame_id,
            frame_type: h.frame_type,
            upscaled_width: h.upscaled_width,
            frame_width: h.frame_width,
            frame_height: h.frame_height,
            render_width: h.render_width,
            render_height: h.render_height,
            order_hint: h.order_hint,
            global_motion: h.global_motion,
            loop_filter_deltas: h.loop_filter_deltas,
            segmentation: h.segmentation,
            film_grain: h.film_grain,
            bit_depth: seq.color.bit_depth,
        };
        if h.frame_type == FrameType::IntraOnly && h.refresh_frame_flags == 0xff {
            log::debug!("AV1: intra-only frame refreshing every slot");
        }
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if h.refresh_frame_flags >> i & 1 == 1 {
                *slot = state;
            }
        }
    }
}

fn superres_params(seq: &SequenceHeader, h: &mut FrameHeader, b: &mut Bits) -> Result<()> {
    h.use_superres = seq.enable_superres && b.flag()?;
    h.superres_denom = if h.use_superres { b.f(3)? + SUPERRES_DENOM_MIN } else { SUPERRES_NUM };
    h.upscaled_width = h.frame_width;
    h.frame_width = (h.upscaled_width * SUPERRES_NUM + h.superres_denom / 2) / h.superres_denom;
    Ok(())
}

fn compute_image_size(h: &mut FrameHeader) {
    h.mi_cols = 2 * h.frame_width.div_ceil(8);
    h.mi_rows = 2 * h.frame_height.div_ceil(8);
}

fn render_size(h: &mut FrameHeader, b: &mut Bits) -> Result<()> {
    if b.flag()? {
        h.render_width = b.f(16)? + 1;
        h.render_height = b.f(16)? + 1;
    } else {
        h.render_width = h.upscaled_width;
        h.render_height = h.frame_height;
    }
    Ok(())
}

/// tile_log2() (5.9.15): the smallest k with blk_size << k >= target.
fn tile_log2(blk_size: u32, target: u32) -> u32 {
    let mut k = 0;
    while (blk_size << k) < target {
        k += 1;
    }
    k
}

fn tile_info(seq: &SequenceHeader, h: &FrameHeader, b: &mut Bits) -> Result<TileInfo> {
    let (sb_cols, sb_rows, sb_shift) = if seq.use_128x128_superblock { ((h.mi_cols + 31) >> 5, (h.mi_rows + 31) >> 5, 5) } else { ((h.mi_cols + 15) >> 4, (h.mi_rows + 15) >> 4, 4) };
    let sb_size = sb_shift + 2;
    let max_tile_width_sb = MAX_TILE_WIDTH >> sb_size;
    let mut max_tile_area_sb = MAX_TILE_AREA >> (2 * sb_size);
    let min_log2_tile_cols = tile_log2(max_tile_width_sb, sb_cols);
    let max_log2_tile_cols = tile_log2(1, sb_cols.min(MAX_TILE_COLS));
    let max_log2_tile_rows = tile_log2(1, sb_rows.min(MAX_TILE_ROWS));
    let min_log2_tiles = min_log2_tile_cols.max(tile_log2(max_tile_area_sb, sb_rows * sb_cols));
    let mut t = TileInfo { uniform: b.flag()?, ..Default::default() };
    if t.uniform {
        t.cols_log2 = min_log2_tile_cols;
        while t.cols_log2 < max_log2_tile_cols && b.flag()? {
            t.cols_log2 += 1;
        }
        let width = (sb_cols + (1 << t.cols_log2) - 1) >> t.cols_log2;
        let mut start = 0;
        while start < sb_cols {
            t.col_sbs.push(width.min(sb_cols - start));
            start += width;
        }
        let min_log2_tile_rows = min_log2_tiles.saturating_sub(t.cols_log2);
        t.rows_log2 = min_log2_tile_rows;
        while t.rows_log2 < max_log2_tile_rows && b.flag()? {
            t.rows_log2 += 1;
        }
        let height = (sb_rows + (1 << t.rows_log2) - 1) >> t.rows_log2;
        let mut start = 0;
        while start < sb_rows {
            t.row_sbs.push(height.min(sb_rows - start));
            start += height;
        }
    } else {
        let mut widest = 0;
        let mut start = 0;
        while start < sb_cols {
            let max_width = (sb_cols - start).min(max_tile_width_sb);
            let size = b.ns(max_width)? + 1;
            widest = widest.max(size);
            t.col_sbs.push(size);
            start += size;
        }
        t.cols_log2 = tile_log2(1, t.col_sbs.len() as u32);
        max_tile_area_sb = if min_log2_tiles > 0 { (sb_rows * sb_cols) >> (min_log2_tiles + 1) } else { sb_rows * sb_cols };
        let max_tile_height_sb = (max_tile_area_sb / widest.max(1)).max(1);
        let mut start = 0;
        while start < sb_rows {
            let max_height = (sb_rows - start).min(max_tile_height_sb);
            let size = b.ns(max_height)? + 1;
            t.row_sbs.push(size);
            start += size;
        }
        t.rows_log2 = tile_log2(1, t.row_sbs.len() as u32);
    }
    t.cols = t.col_sbs.len() as u32;
    t.rows = t.row_sbs.len() as u32;
    if t.cols > MAX_TILE_COLS || t.rows > MAX_TILE_ROWS {
        return Err(bad("too many tiles"));
    }
    if t.cols_log2 > 0 || t.rows_log2 > 0 {
        t.context_update_tile_id = b.f(t.rows_log2 + t.cols_log2)?;
        t.tile_size_bytes = b.f(2)? + 1;
        if t.context_update_tile_id >= t.cols * t.rows {
            return Err(bad("context update tile out of range"));
        }
    }
    Ok(t)
}

fn read_delta_q(b: &mut Bits) -> Result<i32> {
    if b.flag()? { b.su(7) } else { Ok(0) }
}

fn quantization_params(seq: &SequenceHeader, h: &mut FrameHeader, b: &mut Bits) -> Result<()> {
    h.base_q_idx = b.f(8)?;
    h.delta_q_y_dc = read_delta_q(b)?;
    if seq.num_planes() > 1 {
        let diff_uv_delta = seq.color.separate_uv_delta_q && b.flag()?;
        h.delta_q_u_dc = read_delta_q(b)?;
        h.delta_q_u_ac = read_delta_q(b)?;
        if diff_uv_delta {
            h.delta_q_v_dc = read_delta_q(b)?;
            h.delta_q_v_ac = read_delta_q(b)?;
        } else {
            h.delta_q_v_dc = h.delta_q_u_dc;
            h.delta_q_v_ac = h.delta_q_u_ac;
        }
    }
    h.using_qmatrix = b.flag()?;
    if h.using_qmatrix {
        h.qm_y = b.f(4)?;
        h.qm_u = b.f(4)?;
        h.qm_v = if seq.color.separate_uv_delta_q { b.f(4)? } else { h.qm_u };
    }
    Ok(())
}

fn segmentation_params(h: &mut FrameHeader, b: &mut Bits, previous: Segmentation) -> Result<()> {
    let s = &mut h.segmentation;
    s.enabled = b.flag()?;
    if !s.enabled {
        *s = Segmentation::default();
        return Ok(());
    }
    if h.primary_ref_frame == PRIMARY_REF_NONE {
        s.update_map = true;
        s.temporal_update = false;
        s.update_data = true;
    } else {
        s.update_map = b.flag()?;
        s.temporal_update = s.update_map && b.flag()?;
        s.update_data = b.flag()?;
    }
    if s.update_data {
        for i in 0..8 {
            s.feature_mask[i] = 0;
            for j in 0..8 {
                let mut value = 0;
                if b.flag()? {
                    s.feature_mask[i] |= 1 << j;
                    let max = SEG_FEATURE_MAX[j];
                    value = if SEG_FEATURE_SIGNED[j] {
                        b.su(1 + SEG_FEATURE_BITS[j])?.clamp(-max, max)
                    } else {
                        (b.f(SEG_FEATURE_BITS[j])? as i32).clamp(0, max)
                    };
                }
                s.feature_data[i][j] = value as i16;
            }
        }
    } else {
        // Kept from the primary reference frame (load_segmentation_params()).
        s.feature_mask = previous.feature_mask;
        s.feature_data = previous.feature_data;
    }
    Ok(())
}

/// get_qindex(1, segment) (7.12.2): the segment's quantizer, ignoring delta q.
fn qindex(h: &FrameHeader, segment: usize) -> u32 {
    let s = &h.segmentation;
    if s.enabled && s.feature_mask[segment] & 1 != 0 {
        (h.base_q_idx as i32 + i32::from(s.feature_data[segment][0])).clamp(0, 255) as u32
    } else {
        h.base_q_idx
    }
}

fn loop_filter_params(seq: &SequenceHeader, h: &mut FrameHeader, b: &mut Bits) -> Result<()> {
    if h.coded_lossless || h.allow_intrabc {
        h.loop_filter_level = [0; 4];
        h.loop_filter_deltas = LoopFilterDeltas::default();
        return Ok(());
    }
    h.loop_filter_level[0] = b.f(6)?;
    h.loop_filter_level[1] = b.f(6)?;
    if seq.num_planes() > 1 && (h.loop_filter_level[0] != 0 || h.loop_filter_level[1] != 0) {
        h.loop_filter_level[2] = b.f(6)?;
        h.loop_filter_level[3] = b.f(6)?;
    }
    h.loop_filter_sharpness = b.f(3)?;
    h.loop_filter_delta_enabled = b.flag()?;
    if h.loop_filter_delta_enabled {
        h.loop_filter_delta_update = b.flag()?;
        if h.loop_filter_delta_update {
            for d in &mut h.loop_filter_deltas.ref_deltas {
                if b.flag()? {
                    *d = b.su(7)? as i8;
                }
            }
            for d in &mut h.loop_filter_deltas.mode_deltas {
                if b.flag()? {
                    *d = b.su(7)? as i8;
                }
            }
        }
    }
    Ok(())
}

fn cdef_params(seq: &SequenceHeader, h: &mut FrameHeader, b: &mut Bits) -> Result<()> {
    if h.coded_lossless || h.allow_intrabc || !seq.enable_cdef {
        h.cdef_bits = 0;
        h.cdef_y = [(0, 0); 8];
        h.cdef_uv = [(0, 0); 8];
        h.cdef_damping_minus_3 = 0;
        return Ok(());
    }
    h.cdef_damping_minus_3 = b.f(2)?;
    h.cdef_bits = b.f(2)?;
    for i in 0..1 << h.cdef_bits {
        h.cdef_y[i] = (b.f(4)?, b.f(2)?);
        if seq.num_planes() > 1 {
            h.cdef_uv[i] = (b.f(4)?, b.f(2)?);
        }
    }
    Ok(())
}

fn lr_params(seq: &SequenceHeader, h: &mut FrameHeader, b: &mut Bits) -> Result<()> {
    h.restoration_type = [0; 3];
    if h.all_lossless || h.allow_intrabc || !seq.enable_restoration {
        return Ok(());
    }
    // Remap_Lr_Type: lr_type 0 none, 1 switchable, 2 Wiener, 3 self-guided.
    const REMAP: [u32; 4] = [0, 3, 1, 2];
    let (mut uses_lr, mut uses_chroma_lr) = (false, false);
    for (i, lr_type) in h.restoration_type.iter_mut().enumerate().take(seq.num_planes() as usize) {
        *lr_type = REMAP[b.f(2)? as usize];
        if *lr_type != 0 {
            uses_lr = true;
            uses_chroma_lr |= i > 0;
        }
    }
    if uses_lr {
        if seq.use_128x128_superblock {
            h.lr_unit_shift = b.f(1)? + 1;
        } else {
            h.lr_unit_shift = b.f(1)?;
            if h.lr_unit_shift != 0 {
                h.lr_unit_shift += b.f(1)?;
            }
        }
        if seq.color.subsampling_x && seq.color.subsampling_y && uses_chroma_lr {
            h.lr_uv_shift = b.f(1)?;
        }
    }
    Ok(())
}

// ---- Global motion (5.9.24, 5.9.25, 5.9.26-28) --------------------------------------------

fn inverse_recenter(r: i32, v: i32) -> i32 {
    if v > 2 * r {
        v
    } else if v & 1 == 1 {
        r - ((v + 1) >> 1)
    } else {
        r + (v >> 1)
    }
}

/// decode_subexp() (5.9.28).
fn decode_subexp(b: &mut Bits, num_syms: i32) -> Result<i32> {
    let (mut i, mut mk, k) = (0, 0i32, 3);
    loop {
        let b2 = if i != 0 { k + i - 1 } else { k };
        let a = 1i32 << b2;
        if num_syms <= mk + 3 * a {
            return Ok(b.ns((num_syms - mk) as u32)? as i32 + mk);
        }
        if b.flag()? {
            i += 1;
            mk += a;
        } else {
            return Ok(b.f(b2 as u32)? as i32 + mk);
        }
    }
}

/// decode_signed_subexp_with_ref(low, high, r) (5.9.26, 5.9.27).
fn decode_signed_subexp_with_ref(b: &mut Bits, low: i32, high: i32, r: i32) -> Result<i32> {
    let mx = high - low;
    let r = r - low;
    let v = decode_subexp(b, mx)?;
    let x = if (r << 1) <= mx { inverse_recenter(r, v) } else { mx - 1 - inverse_recenter(mx - 1 - r, v) };
    Ok(x + low)
}

fn global_motion_params(h: &mut FrameHeader, b: &mut Bits, previous: &[GlobalMotion; REFS_PER_FRAME]) -> Result<()> {
    h.global_motion = [GlobalMotion::default(); REFS_PER_FRAME];
    if h.is_intra() {
        return Ok(());
    }
    for (r, prev) in previous.iter().enumerate() {
        let kind = if b.flag()? {
            if b.flag()? {
                2
            } else if b.flag()? {
                1
            } else {
                3
            }
        } else {
            0
        };
        h.global_motion[r].kind = kind;
        let mut read = |idx: usize, h: &mut FrameHeader| -> Result<()> {
            let (mut abs_bits, mut prec_bits) = (12u32, 15u32);
            if idx < 2 {
                if kind == 1 {
                    let lower = u32::from(!h.allow_high_precision_mv);
                    abs_bits = 9 - lower;
                    prec_bits = 3 - lower;
                } else {
                    abs_bits = 12;
                    prec_bits = 6;
                }
            }
            let prec_diff = WARPEDMODEL_PREC_BITS - prec_bits;
            let round = if idx % 3 == 2 { 1i32 << WARPEDMODEL_PREC_BITS } else { 0 };
            let sub = if idx % 3 == 2 { 1i32 << prec_bits } else { 0 };
            let mx = 1i32 << abs_bits;
            let reference = (prev.params[idx] >> prec_diff) - sub;
            h.global_motion[r].params[idx] = (decode_signed_subexp_with_ref(b, -mx, mx + 1, reference)? << prec_diff) + round;
            Ok(())
        };
        if kind >= 2 {
            read(2, h)?;
            read(3, h)?;
            if kind == 3 {
                read(4, h)?;
                read(5, h)?;
            } else {
                h.global_motion[r].params[4] = -h.global_motion[r].params[3];
                h.global_motion[r].params[5] = h.global_motion[r].params[2];
            }
        }
        if kind >= 1 {
            read(0, h)?;
            read(1, h)?;
        }
    }
    Ok(())
}

/// Div_Lut (7.11.3.7): 2^14 * 256 / (256 + i), rounded.
fn div_lut(i: u32) -> i64 {
    let d = 256 + i64::from(i);
    ((1i64 << 22) + d / 2) / d
}

fn round2signed(x: i64, n: u32) -> i64 {
    if n == 0 {
        return x;
    }
    if x >= 0 { (x + (1 << (n - 1))) >> n } else { -((-x + (1 << (n - 1))) >> n) }
}

/// Whether a global motion's warp is valid (the shear setup of 7.11.3.6), which VA-API wants
/// told.
pub fn warp_valid(params: &[i32; 6]) -> bool {
    let p: [i64; 6] = params.map(i64::from);
    if p[2] <= 0 {
        return false;
    }
    let alpha0 = (p[2] - (1 << WARPEDMODEL_PREC_BITS)).clamp(-32768, 32767);
    let beta0 = p[3].clamp(-32768, 32767);
    // resolve_divisor(p[2])
    let d = p[2];
    let n = 63 - d.leading_zeros();
    let e = d - (1i64 << n);
    let f = if n > 8 { round2signed(e, n - 8) } else { e << (8 - n) };
    let div_shift = n + 14;
    let div_factor = div_lut(f as u32);
    let v = p[4] << WARPEDMODEL_PREC_BITS;
    let gamma0 = round2signed(v * div_factor, div_shift).clamp(-32768, 32767);
    let w = p[3] * p[4];
    let delta0 = (p[5] - round2signed(w * div_factor, div_shift) - (1 << WARPEDMODEL_PREC_BITS)).clamp(-32768, 32767);
    let reduce = |x: i64| round2signed(x, 6) << 6;
    let (alpha, beta, gamma, delta) = (reduce(alpha0), reduce(beta0), reduce(gamma0), reduce(delta0));
    4 * alpha.abs() + 7 * beta.abs() < 1 << 16 && 4 * gamma.abs() + 4 * delta.abs() < 1 << 16
}

// ---- Film grain (5.9.30) ------------------------------------------------------------------

fn film_grain_params(seq: &SequenceHeader, h: &mut FrameHeader, b: &mut Bits, slots: &[SlotState; NUM_REF_FRAMES]) -> Result<()> {
    h.film_grain = FilmGrain::default();
    if !seq.film_grain_params_present || (!h.show_frame && !h.showable_frame) {
        return Ok(());
    }
    if !b.flag()? {
        return Ok(()); // apply_grain 0
    }
    let seed = b.f(16)?;
    let update = h.frame_type != FrameType::Inter || b.flag()?;
    if !update {
        // load_grain_params(film_grain_params_ref_idx), keeping this frame's seed.
        let from = b.f(3)? as usize;
        if !h.ref_frame_idx.contains(&from) {
            return Err(bad("film grain from a frame not referred to"));
        }
        h.film_grain = slots[from].film_grain;
        h.film_grain.grain_seed = seed;
        h.film_grain.apply_grain = true;
        h.film_grain.update_grain = false;
        return Ok(());
    }
    let mut g = FilmGrain { apply_grain: true, grain_seed: seed, update_grain: true, ..Default::default() };
    g.num_y_points = b.f(4)? as usize;
    if g.num_y_points > 14 {
        return Err(bad("too many film grain points"));
    }
    for i in 0..g.num_y_points {
        g.point_y_value[i] = b.f(8)? as u8;
        g.point_y_scaling[i] = b.f(8)? as u8;
    }
    let c = &seq.color;
    g.chroma_scaling_from_luma = !c.mono_chrome && b.flag()?;
    if !(c.mono_chrome || g.chroma_scaling_from_luma || (c.subsampling_x && c.subsampling_y && g.num_y_points == 0)) {
        g.num_cb_points = b.f(4)? as usize;
        if g.num_cb_points > 10 {
            return Err(bad("too many film grain points"));
        }
        for i in 0..g.num_cb_points {
            g.point_cb_value[i] = b.f(8)? as u8;
            g.point_cb_scaling[i] = b.f(8)? as u8;
        }
        g.num_cr_points = b.f(4)? as usize;
        if g.num_cr_points > 10 {
            return Err(bad("too many film grain points"));
        }
        for i in 0..g.num_cr_points {
            g.point_cr_value[i] = b.f(8)? as u8;
            g.point_cr_scaling[i] = b.f(8)? as u8;
        }
    }
    g.grain_scaling_minus_8 = b.f(2)?;
    g.ar_coeff_lag = b.f(2)?;
    let num_pos_luma = (2 * g.ar_coeff_lag * (g.ar_coeff_lag + 1)) as usize;
    let num_pos_chroma = if g.num_y_points > 0 {
        for c in g.ar_coeffs_y.iter_mut().take(num_pos_luma) {
            *c = (b.f(8)? as i32 - 128) as i8;
        }
        num_pos_luma + 1
    } else {
        num_pos_luma
    };
    if g.chroma_scaling_from_luma || g.num_cb_points > 0 {
        for c in g.ar_coeffs_cb.iter_mut().take(num_pos_chroma) {
            *c = (b.f(8)? as i32 - 128) as i8;
        }
    }
    if g.chroma_scaling_from_luma || g.num_cr_points > 0 {
        for c in g.ar_coeffs_cr.iter_mut().take(num_pos_chroma) {
            *c = (b.f(8)? as i32 - 128) as i8;
        }
    }
    g.ar_coeff_shift_minus_6 = b.f(2)?;
    g.grain_scale_shift = b.f(2)?;
    if g.num_cb_points > 0 {
        g.cb_mult = b.f(8)?;
        g.cb_luma_mult = b.f(8)?;
        g.cb_offset = b.f(9)?;
    }
    if g.num_cr_points > 0 {
        g.cr_mult = b.f(8)?;
        g.cr_luma_mult = b.f(8)?;
        g.cr_offset = b.f(9)?;
    }
    g.overlap_flag = b.flag()?;
    g.clip_to_restricted_range = b.flag()?;
    h.film_grain = g;
    Ok(())
}

// ---- Tile groups (5.11.1) -----------------------------------------------------------------

/// One tile of a tile group: its position and where its data is in the tile group's payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tile {
    pub row: u32,
    pub col: u32,
    pub offset: usize,
    pub size: usize,
}

/// The tiles of a tile group OBU's payload (`data`), and whether it holds the frame's last.
pub fn tile_group(tiles: &TileInfo, data: &[u8]) -> Result<(Vec<Tile>, bool)> {
    let mut b = Bits::named(data, "AV1");
    let num_tiles = tiles.cols * tiles.rows;
    let present = num_tiles > 1 && b.flag()?;
    let (start, end) = if present {
        let bits = tiles.cols_log2 + tiles.rows_log2;
        (b.f(bits)?, b.f(bits)?)
    } else {
        (0, num_tiles - 1)
    };
    if start > end || end >= num_tiles {
        return Err(bad("bad tile group"));
    }
    b.byte_alignment()?;
    let mut at = b.position() / 8;
    let mut out = Vec::new();
    for n in start..=end {
        let size = if n == end {
            data.len().checked_sub(at).ok_or_else(|| bad("tile group cut short"))?
        } else {
            let bytes = tiles.tile_size_bytes as usize;
            let field = data.get(at..at + bytes).ok_or_else(|| bad("tile group cut short"))?;
            let size = field.iter().rev().fold(0usize, |v, byte| v << 8 | usize::from(*byte)) + 1;
            at += bytes;
            size
        };
        if at + size > data.len() {
            return Err(bad("tile runs past its tile group"));
        }
        out.push(Tile { row: n / tiles.cols, col: n % tiles.cols, offset: at, size });
        at += size;
    }
    Ok((out, end == num_tiles - 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leb128_reads_little_endian_groups_of_seven() {
        assert_eq!(leb128(&[0x05]), Some((5, 1)));
        assert_eq!(leb128(&[0x80 | 0x10, 0x01]), Some((0x90, 2)));
        assert_eq!(leb128(&[0x80]), None);
    }

    #[test]
    fn ns_codes_nearly_uniformly() {
        // n = 5: w = 3, m = 3; values 0..3 in 2 bits, 3 and 4 as 2 bits + 1.
        let data = [0b1000_0000];
        assert_eq!(Bits::named(&data, "AV1").ns(5).unwrap(), 2);
        let data = [0b1110_0000];
        assert_eq!(Bits::named(&data, "AV1").ns(5).unwrap(), 4);
    }

    #[test]
    fn su_reads_twos_complement() {
        let data = [0b1111_1110];
        assert_eq!(Bits::named(&data, "AV1").su(7).unwrap(), -1);
    }

    #[test]
    fn decode_subexp_adds_mk_to_the_final_bits() {
        // numSyms 20: k = 3, a = 8, 20 <= 0 + 24, so ns(20) straight away: w = 5, m = 12,
        // 4 bits 1011 = 11 < 12.
        let data = [0b1011_0000];
        assert_eq!(decode_subexp(&mut Bits::named(&data, "AV1"), 20).unwrap(), 11);
        // numSyms 100: first a = 8 doesn't cover it; more bit 1 (mk 8), then b2 = 3, a = 8,
        // 100 > 8 + 24; more bit 1 (mk 16), b2 = 4, a = 16, 100 > 16 + 48; more 1 (mk 32),
        // b2 = 5, a = 32, 100 <= 32 + 96: ns(68) = w 7, m 60, 6 bits 000011 = 3 -> 3 + 32.
        let data = [0b1110_0001, 0b1000_0000];
        assert_eq!(decode_subexp(&mut Bits::named(&data, "AV1"), 100).unwrap(), 35);
    }

    #[test]
    fn div_lut_matches_the_spec_table_ends() {
        assert_eq!(div_lut(0), 16384);
        assert_eq!(div_lut(1), 16320);
        assert_eq!(div_lut(2), 16257);
        assert_eq!(div_lut(256), 8192);
    }

    #[test]
    fn identity_warp_is_valid() {
        assert!(warp_valid(&DEFAULT_GM_PARAMS));
        // A huge shear isn't.
        assert!(!warp_valid(&[0, 0, 1 << 16, 1 << 15, 0, 1 << 16]));
    }

    #[test]
    fn tile_log2_is_the_smallest_covering_shift() {
        assert_eq!(tile_log2(1, 5), 3);
        assert_eq!(tile_log2(64, 64), 0);
        assert_eq!(tile_log2(64, 65), 1);
    }
}
