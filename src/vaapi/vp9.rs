//! Reading VP9 frame headers (the VP9 bitstream specification, sections 6 and 7): the
//! uncompressed header, the state that carries over between frames, and superframes. The GPU's
//! driver reads the rest.

use super::vp9_tables::{AC, AC_10, DC, DC_10};
use crate::{Error, Result};

fn bad(what: &str) -> Error {
    Error::Decode(format!("VP9: {what}"))
}

/// The frames in a packet: a superframe's (Annex B), or the packet itself.
pub fn frames(data: &[u8]) -> Vec<&[u8]> {
    split_superframe(data).unwrap_or_else(|| vec![data])
}

fn split_superframe(data: &[u8]) -> Option<Vec<&[u8]>> {
    let marker = *data.last()?;
    if marker & 0xe0 != 0xc0 {
        return None;
    }
    let count = (marker & 7) as usize + 1;
    let bytes = ((marker >> 3) & 3) as usize + 1;
    let index_start = data.len().checked_sub(2 + count * bytes)?;
    if data[index_start] != marker {
        return None;
    }
    let mut out = Vec::with_capacity(count);
    let mut at = 0usize;
    for entry in data[index_start + 1..data.len() - 1].chunks_exact(bytes) {
        let size = entry.iter().rev().fold(0usize, |n, b| n << 8 | *b as usize);
        let frame = data[..index_start].get(at..at.checked_add(size)?)?;
        if size > 0 {
            out.push(frame);
        }
        at += size;
    }
    Some(out)
}

struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn flag(&mut self) -> Result<bool> {
        let byte = *self.data.get(self.at / 8).ok_or_else(|| bad("header cut short"))?;
        let bit = byte >> (7 - self.at % 8) & 1;
        self.at += 1;
        Ok(bit == 1)
    }

    fn bits(&mut self, n: u32) -> Result<u32> {
        (0..n).try_fold(0, |v, _| Ok(v << 1 | u32::from(self.flag()?)))
    }

    /// A magnitude, then its sign.
    fn signed(&mut self, n: u32) -> Result<i32> {
        let v = self.bits(n)? as i32;
        Ok(if self.flag()? { -v } else { v })
    }

    /// A probability, 255 when it isn't sent.
    fn prob(&mut self) -> Result<u8> {
        Ok(if self.flag()? { self.bits(8)? as u8 } else { 255 })
    }
}

/// What a segment changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Segment {
    pub quant: Option<i32>,
    pub filter: Option<i32>,
    pub reference: Option<u8>,
    pub skip: bool,
}

/// What carries over from one frame's header to the next's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub ref_deltas: [i32; 4],
    pub mode_deltas: [i32; 2],
    pub segments: [Segment; 8],
    pub absolute: bool,
    /// The last colour description (frames without one share it).
    pub color: Color,
    /// The size of the picture in each reference slot.
    pub sizes: [Option<(u32, u32)>; 8],
    /// The last segment map's coding (tree and prediction probabilities, temporal or not): kept
    /// until a frame sends a new one, as libvpx and ffmpeg keep them.
    pub seg_tree: [u8; 7],
    pub seg_pred: [u8; 3],
    pub seg_temporal: bool,
}

impl Default for State {
    fn default() -> Self {
        State { ref_deltas: [1, 0, -1, -1], mode_deltas: [0; 2], segments: Default::default(), absolute: false, color: Color::default(), sizes: [None; 8], seg_tree: [255; 7], seg_pred: [255; 3], seg_temporal: false }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color {
    pub bit_depth: u32,
    pub space: u8,
    pub full_range: bool,
    pub subsampling: (bool, bool),
}

impl Default for Color {
    fn default() -> Self {
        Color { bit_depth: 8, space: 0, full_range: false, subsampling: (true, true) }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Header {
    pub profile: u8,
    pub key: bool,
    pub show: bool,
    pub error_resilient: bool,
    pub intra_only: bool,
    pub reset_context: u32,
    /// The slots this picture goes into, as bits.
    pub refresh: u8,
    /// The slots of LAST, GOLDEN and ALTREF, and whether each is a backward reference.
    pub refs: [usize; 3],
    pub sign_bias: [bool; 3],
    pub width: u32,
    pub height: u32,
    pub high_precision_mv: bool,
    /// As libvpx counts: 0 regular, 1 smooth, 2 sharp, 3 bilinear, 4 switchable.
    pub filter: u32,
    pub refresh_context: bool,
    pub parallel: bool,
    pub context: u32,
    pub filter_level: u32,
    pub sharpness: u32,
    pub delta_enabled: bool,
    pub base_q: i32,
    pub y_dc: i32,
    pub uv_dc: i32,
    pub uv_ac: i32,
    pub segmentation: bool,
    pub update_map: bool,
    pub temporal_update: bool,
    pub tree_probs: [u8; 7],
    pub pred_probs: [u8; 3],
    pub tile_cols: u32,
    pub tile_rows: u32,
    /// Bytes of this header, and of the compressed one after it.
    pub size: usize,
    pub compressed_size: usize,
}

pub enum Frame {
    /// Shows a slot's picture again.
    Existing(usize),
    New(Box<Header>),
}

impl Header {
    pub fn intra(&self) -> bool {
        self.key || self.intra_only
    }

    pub fn lossless(&self) -> bool {
        self.base_q == 0 && self.y_dc == 0 && self.uv_dc == 0 && self.uv_ac == 0
    }

    /// A segment's quantizer steps: luma AC and DC, chroma AC and DC.
    pub fn quant(&self, state: &State, segment: usize) -> [i16; 4] {
        let q = match state.segments[segment].quant.filter(|_| self.segmentation) {
            Some(v) if state.absolute => v,
            Some(v) => self.base_q + v,
            None => self.base_q,
        };
        let at = |delta: i32| (q.clamp(0, 255) + delta).clamp(0, 255) as usize;
        let (ac, dc) = if state.color.bit_depth == 10 { (&AC_10, &DC_10) } else { (&AC, &DC) };
        [ac[at(0)], dc[at(self.y_dc)], ac[at(self.uv_ac)], dc[at(self.uv_dc)]]
    }

    /// A segment's loop filter levels by reference and mode (8.8.1).
    pub fn levels(&self, state: &State, segment: usize) -> [[u8; 2]; 4] {
        let base = self.filter_level as i32;
        let level = match state.segments[segment].filter.filter(|_| self.segmentation) {
            Some(v) if state.absolute => v,
            Some(v) => base + v,
            None => base,
        }
        .clamp(0, 63);
        if !self.delta_enabled {
            return [[level as u8; 2]; 4];
        }
        let shift = level >> 5;
        core::array::from_fn(|r| {
            core::array::from_fn(|m| {
                let mode = if r == 0 { 0 } else { state.mode_deltas[m] };
                (level + ((state.ref_deltas[r] + mode) << shift)).clamp(0, 63) as u8
            })
        })
    }
}

/// Reads a frame's header, keeping what carries over in `state`.
pub fn parse(data: &[u8], state: &mut State) -> Result<Frame> {
    let b = &mut Bits { data, at: 0 };
    if b.bits(2)? != 2 {
        return Err(bad("not a frame"));
    }
    let mut h = Header { profile: (b.bits(1)? | b.bits(1)? << 1) as u8, ..Header::default() };
    if h.profile == 3 && b.flag()? {
        return Err(bad("unknown profile"));
    }
    if b.flag()? {
        return Ok(Frame::Existing(b.bits(3)? as usize));
    }
    h.key = !b.flag()?;
    h.show = b.flag()?;
    h.error_resilient = b.flag()?;
    if h.key {
        sync(b)?;
        state.color = color(b, h.profile)?;
        size(b, &mut h)?;
        render_size(b)?;
        h.refresh = 0xff;
    } else {
        h.intra_only = !h.show && b.flag()?;
        h.reset_context = if h.error_resilient { 0 } else { b.bits(2)? };
        if h.intra_only {
            sync(b)?;
            state.color = if h.profile > 0 { color(b, h.profile)? } else { Color::default() };
            h.refresh = b.bits(8)? as u8;
            size(b, &mut h)?;
            render_size(b)?;
        } else {
            h.refresh = b.bits(8)? as u8;
            for i in 0..3 {
                h.refs[i] = b.bits(3)? as usize;
                h.sign_bias[i] = b.flag()?;
            }
            let mut found = false;
            for slot in h.refs {
                if b.flag()? {
                    (h.width, h.height) = state.sizes[slot].ok_or_else(|| bad("reference missing"))?;
                    found = true;
                    break;
                }
            }
            if !found {
                size(b, &mut h)?;
            }
            render_size(b)?;
            h.high_precision_mv = b.flag()?;
            h.filter = if b.flag()? { 4 } else { [1, 0, 2, 3][b.bits(2)? as usize] };
        }
    }
    if h.error_resilient {
        h.parallel = true;
    } else {
        h.refresh_context = b.flag()?;
        h.parallel = b.flag()?;
    }
    h.context = b.bits(2)?;
    if h.intra() || h.error_resilient {
        let fresh = State::default();
        state.ref_deltas = fresh.ref_deltas;
        state.mode_deltas = fresh.mode_deltas;
        state.segments = fresh.segments;
        state.absolute = false;
        if h.intra() {
            h.context = 0;
        }
    }
    h.filter_level = b.bits(6)?;
    h.sharpness = b.bits(3)?;
    h.delta_enabled = b.flag()?;
    if h.delta_enabled && b.flag()? {
        for d in state.ref_deltas.iter_mut().chain(&mut state.mode_deltas) {
            if b.flag()? {
                *d = b.signed(6)?;
            }
        }
    }
    h.base_q = b.bits(8)? as i32;
    for d in [&mut h.y_dc, &mut h.uv_dc, &mut h.uv_ac] {
        *d = if b.flag()? { b.signed(4)? } else { 0 };
    }
    segmentation(b, &mut h, state)?;
    let columns = h.width.div_ceil(64);
    let mut min = 0;
    while 64 << min < columns {
        min += 1;
    }
    let mut max = 1;
    while columns >> max >= 4 {
        max += 1;
    }
    max -= 1;
    h.tile_cols = min;
    while h.tile_cols < max && b.flag()? {
        h.tile_cols += 1;
    }
    h.tile_rows = b.bits(1)?;
    if h.tile_rows == 1 {
        h.tile_rows += b.bits(1)?;
    }
    h.compressed_size = b.bits(16)? as usize;
    h.size = b.at.div_ceil(8);
    if h.compressed_size == 0 || h.size + h.compressed_size > data.len() {
        return Err(bad("header cut short"));
    }
    Ok(Frame::New(Box::new(h)))
}

fn sync(b: &mut Bits) -> Result<()> {
    if b.bits(24)? == 0x49_83_42 { Ok(()) } else { Err(bad("no sync code")) }
}

fn color(b: &mut Bits, profile: u8) -> Result<Color> {
    let bit_depth = match (profile >= 2, profile >= 2 && b.flag()?) {
        (false, _) => 8,
        (true, false) => 10,
        (true, true) => 12,
    };
    let space = b.bits(3)? as u8;
    let odd = profile & 1 == 1;
    let (full_range, subsampling) = if space != 7 {
        (b.flag()?, if odd { (b.flag()?, b.flag()?) } else { (true, true) })
    } else if odd {
        (true, (false, false))
    } else {
        return Err(bad("RGB in a 4:2:0 profile"));
    };
    if odd && b.flag()? {
        return Err(bad("reserved bit set"));
    }
    Ok(Color { bit_depth, space, full_range, subsampling })
}

fn size(b: &mut Bits, h: &mut Header) -> Result<()> {
    h.width = b.bits(16)? + 1;
    h.height = b.bits(16)? + 1;
    Ok(())
}

/// The size to show it at: players go by the container's instead.
fn render_size(b: &mut Bits) -> Result<()> {
    if b.flag()? {
        b.bits(32)?;
    }
    Ok(())
}

fn segmentation(b: &mut Bits, h: &mut Header, state: &mut State) -> Result<()> {
    h.segmentation = b.flag()?;
    if h.segmentation {
        h.update_map = b.flag()?;
        if h.update_map {
            for p in &mut state.seg_tree {
                *p = b.prob()?;
            }
            state.seg_temporal = b.flag()?;
            if state.seg_temporal {
                for p in &mut state.seg_pred {
                    *p = b.prob()?;
                }
            }
        }
    }
    // Sent as ffmpeg sends them, whether used or not: drivers are tested against it.
    h.tree_probs = state.seg_tree;
    h.temporal_update = state.seg_temporal;
    h.pred_probs = if state.seg_temporal { state.seg_pred } else { [255; 3] };
    if !h.segmentation {
        return Ok(());
    }
    if b.flag()? {
        state.absolute = b.flag()?;
        for s in &mut state.segments {
            *s = Segment::default();
            if b.flag()? {
                s.quant = Some(b.signed(8)?);
            }
            if b.flag()? {
                s.filter = Some(b.signed(6)?);
            }
            if b.flag()? {
                s.reference = Some(b.bits(2)? as u8);
            }
            s.skip = b.flag()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn superframes_come_apart() {
        // Two frames of 3 and 2 bytes, one-byte sizes.
        let data = [1, 2, 3, 4, 5, 0xc1, 3, 2, 0xc1];
        assert_eq!(frames(&data), [&data[..3], &data[3..5]]);
        assert_eq!(frames(&data[..5]), [&data[..5]], "no index: one frame");
        let lies = [1, 2, 0xc1, 3, 2, 0xc1];
        assert_eq!(frames(&lies), [&lies[..]], "sizes past the end: not an index");
        assert!(frames(&[0xc0])[0].len() == 1, "too short for an index");
    }

    #[test]
    fn garbage_is_an_error_not_a_crash() {
        let mut seed = 1u32;
        for len in 0..200 {
            let data: Vec<u8> = (0..len)
                .map(|i| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    if i == 0 { 0x80 | (seed >> 25) as u8 & 0x3f } else { (seed >> 24) as u8 }
                })
                .collect();
            for f in frames(&data) {
                let _ = parse(f, &mut State::default());
            }
        }
    }

    #[test]
    fn filter_levels_follow_deltas_and_segments() {
        let mut state = State::default();
        let mut h = Header { filter_level: 40, delta_enabled: true, ..Header::default() };
        assert_eq!(h.levels(&state, 0), [[42; 2], [40; 2], [38; 2], [38; 2]], "deltas double from level 32");
        h.delta_enabled = false;
        h.segmentation = true;
        state.segments[2].filter = Some(-50);
        assert_eq!(h.levels(&state, 2), [[0; 2]; 4]);
    }

    #[test]
    fn quantizers_clamp() {
        let state = State::default();
        let h = Header { base_q: 255, y_dc: 15, ..Header::default() };
        assert_eq!(h.quant(&state, 0), [1828, 1336, 1828, 1336]);
        assert!(Header::default().lossless());
    }
}
