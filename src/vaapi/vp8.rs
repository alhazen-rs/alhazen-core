//! Reading VP8 frame headers (RFC 6386, sections 9 and 19.2), and the state that carries over
//! between frames. The GPU decodes the macroblocks, starting from where the header ends.

use super::vp8_tables::{DEFAULT_COEFF, DEFAULT_MV, UPDATE_COEFF, UPDATE_MV};
use crate::{Error, Result};

fn bad(what: &str) -> Error {
    Error::Decode(format!("VP8: {what}"))
}

/// The arithmetic decoder of section 7.3. Past the end it reads zeros, as libvpx does.
pub struct Bool<'a> {
    data: &'a [u8],
    /// Bits taken from the data so far, past the 8 in `value`.
    shifted: usize,
    /// The next 8 bits of the stream, less what's been decoded.
    value: u32,
    range: u32,
}

impl<'a> Bool<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Bool { data, shifted: 0, value: u32::from(data.first().copied().unwrap_or(0)), range: 255 }
    }

    fn next_bit(&self) -> u32 {
        let at = self.shifted + 8;
        self.data.get(at / 8).map_or(0, |b| u32::from(b >> (7 - at % 8) & 1))
    }

    pub fn get(&mut self, prob: u8) -> bool {
        let split = 1 + (((self.range - 1) * u32::from(prob)) >> 8);
        // The split is on whole bytes, so the bits after the first 8 don't matter here.
        let bit = self.value >= split;
        if bit {
            self.value -= split;
            self.range -= split;
        } else {
            self.range = split;
        }
        while self.range < 128 {
            self.value = self.value << 1 | self.next_bit();
            self.range <<= 1;
            self.shifted += 1;
        }
        bit
    }

    fn flag(&mut self) -> bool {
        self.get(128)
    }

    fn bits(&mut self, n: u32) -> u32 {
        (0..n).fold(0, |v, _| v << 1 | u32::from(self.flag()))
    }

    /// A magnitude, then its sign.
    fn signed(&mut self, n: u32) -> i32 {
        let v = self.bits(n) as i32;
        if self.flag() { -v } else { v }
    }

    /// A signed number, or `None` when it isn't sent.
    fn optional(&mut self, n: u32) -> Option<i32> {
        self.flag().then(|| self.signed(n))
    }

    /// Where it stands: range, value, how many bits of the current byte are left, and bits used.
    pub fn position(&self) -> (u8, u8, u8, usize) {
        (self.range as u8, self.value as u8, ((8 - self.shifted % 8) % 8) as u8, self.shifted)
    }
}

/// The probabilities a frame may keep, or only use itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Probs {
    pub coeff: [[[[u8; 11]; 3]; 8]; 4],
    pub mv: [[u8; 19]; 2],
    pub y_mode: [u8; 4],
    pub uv_mode: [u8; 3],
}

impl Default for Probs {
    fn default() -> Self {
        Probs { coeff: DEFAULT_COEFF, mv: DEFAULT_MV, y_mode: [112, 86, 140, 37], uv_mode: [162, 101, 204] }
    }
}

/// What carries over from one frame to the next.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub width: u32,
    pub height: u32,
    pub probs: Probs,
    pub segment_absolute: bool,
    pub segment_quant: [i32; 4],
    pub segment_filter: [i32; 4],
    pub ref_deltas: [i32; 4],
    pub mode_deltas: [i32; 4],
    pub sign_bias_golden: bool,
    pub sign_bias_alt: bool,
}

/// What a golden or altref slot takes from another, before this picture goes anywhere.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CopyFrom {
    #[default]
    Nothing,
    Last,
    /// Golden from altref, altref from golden.
    Other,
}

impl CopyFrom {
    fn of(n: u32) -> CopyFrom {
        match n {
            1 => CopyFrom::Last,
            2 => CopyFrom::Other,
            _ => CopyFrom::Nothing,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Header {
    pub key: bool,
    pub version: u8,
    pub show: bool,
    pub segmentation: bool,
    pub update_map: bool,
    pub update_data: bool,
    pub tree_probs: [u8; 3],
    pub simple_filter: bool,
    pub filter_level: u32,
    pub sharpness: u32,
    pub delta_enabled: bool,
    pub delta_update: bool,
    pub base_q: i32,
    /// Luma DC, second-order luma DC and AC, chroma DC and AC.
    pub q_deltas: [i32; 5],
    pub refresh_golden: bool,
    pub refresh_alt: bool,
    pub refresh_last: bool,
    pub copy_golden: CopyFrom,
    pub copy_alt: CopyFrom,
    /// The probabilities to decode this frame with.
    pub probs: Probs,
    pub skip: bool,
    pub prob_skip: u8,
    pub prob_intra: u8,
    pub prob_last: u8,
    pub prob_golden: u8,
    /// Bytes before the first partition.
    pub data_offset: usize,
    /// Where the header ends in the first partition (see [`Bool::position`]).
    pub position: (u8, u8, u8, usize),
    /// The rest of the first partition, then each token partition, in bytes.
    pub partitions: Vec<u32>,
}

impl Header {
    /// A segment's quantizer indices, in the order VA-API wants: luma AC and DC, second-order
    /// luma DC and AC, chroma DC and AC.
    pub fn quant(&self, state: &State, segment: usize) -> [u16; 6] {
        let q = match (self.segmentation, state.segment_absolute) {
            (false, _) => self.base_q,
            (true, true) => state.segment_quant[segment],
            (true, false) => self.base_q + state.segment_quant[segment],
        }
        .clamp(0, 127);
        let d = &self.q_deltas;
        [0, d[0], d[1], d[2], d[3], d[4]].map(|delta| (q + delta).clamp(0, 127) as u16)
    }

    pub fn level(&self, state: &State, segment: usize) -> u8 {
        let base = self.filter_level as i32;
        match (self.segmentation, state.segment_absolute) {
            (false, _) => base,
            (true, true) => state.segment_filter[segment],
            (true, false) => base + state.segment_filter[segment],
        }
        .clamp(0, 63) as u8
    }
}

/// Reads a frame's header, keeping what carries over in `state`.
pub fn parse(data: &[u8], state: &mut State) -> Result<Header> {
    let [b0, b1, b2, ..] = *data else { return Err(bad("frame cut short")) };
    let tag = u32::from(b0) | u32::from(b1) << 8 | u32::from(b2) << 16;
    let key = tag & 1 == 0;
    let version = (tag >> 1 & 7) as u8;
    if version > 3 {
        return Err(bad("unknown version"));
    }
    let first_size = (tag >> 5) as usize;
    let data_offset = if key { 10 } else { 3 };
    let body = data.get(data_offset..).ok_or_else(|| bad("frame cut short"))?;
    let first = body.get(..first_size).ok_or_else(|| bad("first partition cut short"))?;
    if key {
        if data[3..6] != [0x9d, 0x01, 0x2a] {
            return Err(bad("no start code"));
        }
        // The top two bits are a scale to show it at, which players don't follow.
        let width = u32::from(u16::from_le_bytes([data[6], data[7]]) & 0x3fff);
        let height = u32::from(u16::from_le_bytes([data[8], data[9]]) & 0x3fff);
        if width == 0 || height == 0 {
            return Err(bad("empty picture"));
        }
        *state = State { width, height, ..State::default() };
    }
    let b = &mut Bool::new(first);
    if key {
        // Colour space and clamping: one of each is defined, and the output's the same.
        b.bits(2);
    }
    let segmentation = b.flag();
    let (mut update_map, mut update_data, mut tree_probs) = (false, false, [255; 3]);
    if segmentation {
        update_map = b.flag();
        update_data = b.flag();
        if update_data {
            state.segment_absolute = b.flag();
            for q in &mut state.segment_quant {
                *q = b.optional(7).unwrap_or(0);
            }
            for f in &mut state.segment_filter {
                *f = b.optional(6).unwrap_or(0);
            }
        }
        if update_map {
            for p in &mut tree_probs {
                if b.flag() {
                    *p = b.bits(8) as u8;
                }
            }
        }
    }
    let simple_filter = b.flag();
    let filter_level = b.bits(6);
    let sharpness = b.bits(3);
    let delta_enabled = b.flag();
    let delta_update = delta_enabled && b.flag();
    if delta_update {
        for d in state.ref_deltas.iter_mut().chain(&mut state.mode_deltas) {
            if let Some(v) = b.optional(6) {
                *d = v;
            }
        }
    }
    let token_partitions = 1usize << b.bits(2);
    let base_q = b.bits(7) as i32;
    let q_deltas = core::array::from_fn(|_| b.optional(4).unwrap_or(0));
    let (mut refresh_golden, mut refresh_alt) = (true, true);
    let (mut copy_golden, mut copy_alt) = (CopyFrom::Nothing, CopyFrom::Nothing);
    if !key {
        refresh_golden = b.flag();
        refresh_alt = b.flag();
        if !refresh_golden {
            copy_golden = CopyFrom::of(b.bits(2));
        }
        if !refresh_alt {
            copy_alt = CopyFrom::of(b.bits(2));
        }
        state.sign_bias_golden = b.flag();
        state.sign_bias_alt = b.flag();
    }
    let keep_probs = b.flag();
    let refresh_last = key || b.flag();
    let mut probs = state.probs.clone();
    for (planes, updates) in probs.coeff.iter_mut().zip(&UPDATE_COEFF) {
        for (bands, updates) in planes.iter_mut().zip(updates) {
            for (contexts, updates) in bands.iter_mut().zip(updates) {
                for (p, update) in contexts.iter_mut().zip(updates) {
                    if b.get(*update) {
                        *p = b.bits(8) as u8;
                    }
                }
            }
        }
    }
    let skip = b.flag();
    let prob_skip = if skip { b.bits(8) as u8 } else { 0 };
    let (mut prob_intra, mut prob_last, mut prob_golden) = (0, 0, 0);
    if !key {
        prob_intra = b.bits(8) as u8;
        prob_last = b.bits(8) as u8;
        prob_golden = b.bits(8) as u8;
        if b.flag() {
            for p in &mut probs.y_mode {
                *p = b.bits(8) as u8;
            }
        }
        if b.flag() {
            for p in &mut probs.uv_mode {
                *p = b.bits(8) as u8;
            }
        }
        for (vector, updates) in probs.mv.iter_mut().zip(&UPDATE_MV) {
            for (p, update) in vector.iter_mut().zip(updates) {
                if b.get(*update) {
                    let x = b.bits(7) as u8;
                    *p = if x == 0 { 1 } else { x << 1 };
                }
            }
        }
    }
    let position = b.position();
    let first_left = first_size.checked_sub(position.3.div_ceil(8)).ok_or_else(|| bad("header longer than its partition"))?;

    // Every token partition but the last has its size sent, after the first partition.
    let sizes_at = first_size;
    let mut at = sizes_at + 3 * (token_partitions - 1);
    let sizes = body.get(sizes_at..at).ok_or_else(|| bad("partition sizes cut short"))?;
    let mut partitions = vec![first_left as u32];
    for &[a, b, c] in sizes.as_chunks::<3>().0 {
        let size = usize::from(a) | usize::from(b) << 8 | usize::from(c) << 16;
        if body.len() - at < size {
            return Err(bad("token partition cut short"));
        }
        partitions.push(size as u32);
        at += size;
    }
    partitions.push((body.len() - at) as u32);

    if keep_probs {
        state.probs = probs.clone();
    }
    Ok(Header {
        key,
        version,
        show: tag >> 4 & 1 == 1,
        segmentation,
        update_map,
        update_data,
        tree_probs,
        simple_filter,
        filter_level,
        sharpness,
        delta_enabled,
        delta_update,
        base_q,
        q_deltas,
        refresh_golden,
        refresh_alt,
        refresh_last,
        copy_golden,
        copy_alt,
        probs,
        skip,
        prob_skip,
        prob_intra,
        prob_last,
        prob_golden,
        data_offset,
        position,
        partitions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn even_odds_read_plain_bits() {
        // A value under half is a 0, over half a 1, and where it stands is counted in bits.
        let mut b = Bool::new(&[0, 0, 0]);
        assert!(!b.flag());
        assert_eq!(b.position(), (128, 0, 0, 0));
        assert!(!b.flag());
        assert_eq!(b.position(), (128, 0, 7, 1));
        assert!(Bool::new(&[0xff; 3]).flag());
        assert!(!Bool::new(&[]).flag(), "past the end: zeros");
    }

    #[test]
    fn garbage_is_an_error_not_a_crash() {
        let mut seed = 1u32;
        for len in 0..400 {
            let mut data: Vec<u8> = (0..len)
                .map(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (seed >> 24) as u8
                })
                .collect();
            let _ = parse(&data, &mut State::default());
            // The same as a small first partition, so reading gets past the tag.
            if let [a, b, c, ..] = &mut data[..] {
                (*a, *b, *c) = (*a & 0x1f | 0x20, 2, 0);
                let _ = parse(&data, &mut State::default());
            }
        }
    }
}
