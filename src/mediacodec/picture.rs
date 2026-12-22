//! MediaCodec's output buffers as planar YUV pictures.

use crate::decode::YuvPlanes;
use crate::{Error, Result};

/// `MediaCodecInfo.CodecCapabilities` colour formats decoders hand out to native code.
pub const PLANAR: i32 = 19;
pub const PACKED_PLANAR: i32 = 20;
pub const SEMI_PLANAR: i32 = 21;
pub const PACKED_SEMI_PLANAR: i32 = 39;
pub const P010: i32 = 54;
/// "Any 4:2:0 layout you can describe", in the format's `image-data`: what to ask for.
pub const FLEXIBLE: i32 = 0x7F42_0888;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Plane {
    /// First sample, in bytes from the start of the buffer.
    pub offset: usize,
    /// Bytes from one sample to the next, and from one row to the next.
    pub col: usize,
    pub row: usize,
}

/// Where a 4:2:0 picture's samples are in an output buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub planes: [Plane; 3],
    /// 16-bit samples with the 10 significant bits at the top (P010), else 8-bit.
    pub deep: bool,
}

impl Layout {
    /// A colour format with a fixed arrangement: rows of `stride` bytes, chroma after
    /// `slice_height` of them.
    pub fn fixed(color_format: i32, stride: usize, slice_height: usize) -> Result<Layout> {
        let chroma = stride * slice_height;
        let plane = |offset, col, row| Plane { offset, col, row };
        Ok(match color_format {
            SEMI_PLANAR | PACKED_SEMI_PLANAR => Layout { planes: [plane(0, 1, stride), plane(chroma, 2, stride), plane(chroma + 1, 2, stride)], deep: false },
            P010 => Layout { planes: [plane(0, 2, stride), plane(chroma, 4, stride), plane(chroma + 2, 4, stride)], deep: true },
            PLANAR | PACKED_PLANAR => {
                let row = stride.div_ceil(2);
                Layout { planes: [plane(0, 1, stride), plane(chroma, 1, row), plane(chroma + row * slice_height.div_ceil(2), 1, row)], deep: false }
            }
            _ => return Err(Error::Unsupported("MediaCodec's output format (a vendor layout)")),
        })
    }

    /// The format's `image-data`: a `MediaImage2` (type, planes, width, height, bit depth, bits
    /// per sample, then per plane its offset, column and row steps and subsampling), all 32-bit.
    /// `None` unless it is 4:2:0 YUV in 8 bits, or 10 of 16.
    pub fn described(image: &[u8]) -> Option<Layout> {
        let word = |i: usize| Some(u32::from_ne_bytes(image.get(i * 4..i * 4 + 4)?.try_into().ok()?));
        const YUV: u32 = 1;
        if word(0)? != YUV || word(1)? != 3 {
            return None;
        }
        let deep = match (word(4)?, word(5)?) {
            (8, 8) => false,
            (10, 16) => true,
            _ => return None,
        };
        let mut planes = [Plane::default(); 3];
        for (i, p) in planes.iter_mut().enumerate() {
            let at = 6 + i * 5;
            let sub = if i == 0 { 1 } else { 2 };
            if (word(at + 3)?, word(at + 4)?) != (sub, sub) {
                return None;
            }
            // Steps are signed; no decoder stores pictures backwards.
            let step = |w: u32| usize::try_from(w as i32).ok().filter(|s| *s > 0);
            *p = Plane { offset: word(at)? as usize, col: step(word(at + 1)?)?, row: step(word(at + 2)?)? };
        }
        Some(Layout { planes, deep })
    }
}

/// The visible part of the picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Crop {
    pub left: usize,
    pub top: usize,
    pub width: usize,
    pub height: usize,
}

/// Android copies `size / 2` chroma columns and rows, so at an odd size the last ones are left
/// unwritten: they take their neighbours' values.
fn mend_odd_edges<T: Copy>(planes: &mut [Vec<T>; 3], crop: &Crop) {
    let (cw, ch) = (crop.width.div_ceil(2), crop.height.div_ceil(2));
    for p in &mut planes[1..] {
        if (crop.left + crop.width) % 2 == 1 && cw > 1 {
            for row in p.chunks_exact_mut(cw) {
                row[cw - 1] = row[cw - 2];
            }
        }
        if (crop.top + crop.height) % 2 == 1 && ch > 1 {
            p.copy_within((ch - 2) * cw..(ch - 1) * cw, (ch - 1) * cw);
        }
    }
}

/// Copies the visible picture out of `data` as I420: 8-bit, or 10-bit for deep pictures when
/// `ten_bit` (shifted to 8 bits otherwise). Returns the planes, their bit depth and strides.
pub fn read(data: &[u8], layout: &Layout, crop: &Crop, ten_bit: bool) -> Result<(YuvPlanes, u8, [usize; 3])> {
    let (cw, ch) = (crop.width.div_ceil(2), crop.height.div_ceil(2));
    let places = [(crop.left, crop.top, crop.width, crop.height), (crop.left / 2, crop.top / 2, cw, ch), (crop.left / 2, crop.top / 2, cw, ch)];
    let strides = [crop.width, cw, cw];
    let bytes = if layout.deep { 2 } else { 1 };
    // Each plane's visible rows, from their first sample to the end of their last.
    let rows = |i: usize| {
        let (p, (left, top, w, h)) = (layout.planes[i], places[i]);
        (0..h).map(move |y| {
            let start = p.offset + (top + y) * p.row + left * p.col;
            data.get(start..start + (w.max(1) - 1) * p.col + bytes)
                .ok_or_else(|| Error::Decode(format!("MediaCodec: {} bytes are too few for {layout:?} {crop:?}", data.len())))
        })
    };
    let size = |i: usize| places[i].2 * places[i].3;
    if layout.deep {
        let mut planes = [0, 1, 2].map(|i| Vec::with_capacity(size(i)));
        for (i, out) in planes.iter_mut().enumerate() {
            for row in rows(i) {
                out.extend(row?.chunks(layout.planes[i].col).map(|s| u16::from_le_bytes([s[0], s[1]]) >> 6));
            }
        }
        mend_odd_edges(&mut planes, crop);
        if ten_bit {
            return Ok((YuvPlanes::U16(planes), 10, strides));
        }
        return Ok((YuvPlanes::U8(planes.map(|p| p.into_iter().map(|s| (s >> 2) as u8).collect())), 8, strides));
    }
    let mut planes = [0, 1, 2].map(|i| Vec::with_capacity(size(i)));
    for (i, out) in planes.iter_mut().enumerate() {
        for row in rows(i) {
            match layout.planes[i].col {
                1 => out.extend_from_slice(row?),
                col => out.extend(row?.iter().step_by(col)),
            }
        }
    }
    mend_odd_edges(&mut planes, crop);
    Ok((YuvPlanes::U8(planes), 8, strides))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CROP: Crop = Crop { left: 2, top: 2, width: 5, height: 3 };

    fn u8_planes(p: YuvPlanes) -> [Vec<u8>; 3] {
        match p {
            YuvPlanes::U8(p) => p,
            YuvPlanes::U16(_) => panic!("8-bit expected"),
        }
    }

    /// A `MediaImage2` with these planes.
    fn image(bits: [u32; 2], planes: [[u32; 3]; 3]) -> Vec<u8> {
        let mut words = vec![1, 3, 16, 8, bits[0], bits[1]];
        for (i, p) in planes.iter().enumerate() {
            let sub = if i == 0 { 1 } else { 2 };
            words.extend([p[0], p[1], p[2], sub, sub]);
        }
        words.resize(26, 0);
        words.into_iter().flat_map(u32::to_ne_bytes).collect()
    }

    /// NV12, 16-byte rows, 8 of them: samples say where they are.
    fn nv12() -> Vec<u8> {
        let mut data: Vec<u8> = (0..128).collect();
        data.extend((0..32).flat_map(|i| [100 + i, 200 + i]));
        data
    }

    #[test]
    fn nv12_with_padding_and_crop() {
        let layout = Layout::fixed(SEMI_PLANAR, 16, 8).unwrap();
        let (planes, depth, strides) = read(&nv12(), &layout, &CROP, false).unwrap();
        let [y, u, v] = u8_planes(planes);
        assert_eq!((depth, strides), (8, [5, 3, 3]));
        assert_eq!(y, [34, 35, 36, 37, 38, 50, 51, 52, 53, 54, 66, 67, 68, 69, 70]);
        // Both sizes are odd: the last column and row repeat the ones before.
        assert_eq!(u, [109, 110, 110, 109, 110, 110]);
        assert_eq!(v, [209, 210, 210, 209, 210, 210]);
    }

    #[test]
    fn i420_planes_follow_each_other() {
        let mut data = vec![7u8; 128];
        data.extend((0..32).chain(100..132));
        let layout = Layout::fixed(PLANAR, 16, 8).unwrap();
        let [y, u, v] = u8_planes(read(&data, &layout, &CROP, true).unwrap().0);
        assert_eq!(y, [7; 15]);
        assert_eq!(u, [9, 10, 10, 9, 10, 10]);
        assert_eq!(v, [109, 110, 110, 109, 110, 110]);
    }

    #[test]
    fn p010_keeps_or_drops_the_low_bits() {
        let data: Vec<u8> = (0..192u16).flat_map(|i| (i << 6).to_le_bytes()).collect();
        let layout = Layout::fixed(P010, 32, 8).unwrap();
        let (YuvPlanes::U16([y, u, v]), 10, _) = read(&data, &layout, &CROP, true).unwrap() else { panic!("10-bit expected") };
        assert_eq!(y[..5], [34, 35, 36, 37, 38]);
        assert_eq!((u[0], v[0], u[1]), (146, 147, 148));
        let [y, ..] = u8_planes(read(&data, &layout, &CROP, false).unwrap().0);
        assert_eq!(y[..5], [8, 8, 9, 9, 9]);
    }

    #[test]
    fn a_described_layout_is_the_fixed_one() {
        let nv12 = image([8, 8], [[0, 1, 16], [128, 2, 16], [129, 2, 16]]);
        assert_eq!(Layout::described(&nv12), Layout::fixed(SEMI_PLANAR, 16, 8).ok());
        let p010 = image([10, 16], [[0, 2, 32], [256, 4, 32], [258, 4, 32]]);
        assert_eq!(Layout::described(&p010), Layout::fixed(P010, 32, 8).ok());
        assert_eq!(Layout::described(&nv12[..60]), None, "cut short");
        assert_eq!(Layout::described(&image([12, 16], [[0, 2, 32]; 3])), None);
    }

    #[test]
    fn short_buffers_and_vendor_layouts_are_errors() {
        assert!(read(&[0; 100], &Layout::fixed(SEMI_PLANAR, 16, 8).unwrap(), &CROP, false).is_err());
        assert!(matches!(Layout::fixed(0x7FA3_0C04, 16, 8), Err(Error::Unsupported(_))));
    }
}
