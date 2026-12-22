//! MediaCodec's output buffers as planar YUV pictures.

use crate::decode::{PixelLayout, YuvPlanes};
use crate::{Error, Result};

/// `MediaCodecInfo.CodecCapabilities` colour formats decoders hand out to native code.
pub const PLANAR: i32 = 19;
pub const PACKED_PLANAR: i32 = 20;
pub const SEMI_PLANAR: i32 = 21;
pub const PACKED_SEMI_PLANAR: i32 = 39;
pub const P010: i32 = 54;
/// "Any 4:2:0 layout you can describe": what to ask for. Never what comes out.
pub const FLEXIBLE: i32 = 0x7F42_0888;

/// Where the picture is in an output buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub color_format: i32,
    /// Bytes per luma row, and rows from the start of luma to the start of chroma.
    pub stride: usize,
    pub slice_height: usize,
    /// The visible picture's top left corner and size.
    pub left: usize,
    pub top: usize,
    pub width: usize,
    pub height: usize,
}

/// Copies the visible picture out of `data` as I420: 8-bit, or 10-bit for P010 (shifted to
/// 8 bits unless `ten_bit`). Returns the planes, their bit depth and strides.
pub fn read(data: &[u8], g: &Geometry, ten_bit: bool) -> Result<(YuvPlanes, u8, [usize; 3])> {
    let (w, h) = (g.width, g.height);
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let short = || Error::Decode(format!("MediaCodec buffer of {} bytes is too small for {g:?}", data.len()));
    let row = |start: usize, len: usize| data.get(start..start + len).ok_or_else(short);
    let chroma = g.stride * g.slice_height;
    let strides = [w, cw, cw];
    let (left, top) = (g.left / 2, g.top / 2);
    match g.color_format {
        P010 => {
            let samples = |bytes: &[u8]| -> Vec<u16> { bytes.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b) >> 6).collect() };
            let mut planes = [Vec::with_capacity(w * h), Vec::with_capacity(cw * ch), Vec::with_capacity(cw * ch)];
            for y in 0..h {
                planes[0].extend(samples(row((y + g.top) * g.stride + g.left * 2, w * 2)?));
            }
            for y in 0..ch {
                for uv in samples(row(chroma + (y + top) * g.stride + left * 4, cw * 4)?).as_chunks::<2>().0 {
                    planes[1].push(uv[0]);
                    planes[2].push(uv[1]);
                }
            }
            if ten_bit {
                Ok((YuvPlanes::U16(planes), 10, strides))
            } else {
                Ok((YuvPlanes::U8(planes.map(|p| p.into_iter().map(|s| (s >> 2) as u8).collect())), 8, strides))
            }
        }
        PLANAR | PACKED_PLANAR | SEMI_PLANAR | PACKED_SEMI_PLANAR => {
            let mut planes = [Vec::with_capacity(w * h), Vec::with_capacity(cw * ch), Vec::with_capacity(cw * ch)];
            for y in 0..h {
                planes[0].extend_from_slice(row((y + g.top) * g.stride + g.left, w)?);
            }
            if matches!(g.color_format, SEMI_PLANAR | PACKED_SEMI_PLANAR) {
                for y in 0..ch {
                    for uv in row(chroma + (y + top) * g.stride + left * 2, cw * 2)?.as_chunks::<2>().0 {
                        planes[1].push(uv[0]);
                        planes[2].push(uv[1]);
                    }
                }
            } else {
                let stride = g.stride.div_ceil(2);
                for (i, start) in [(1, chroma), (2, chroma + stride * g.slice_height.div_ceil(2))] {
                    for y in 0..ch {
                        planes[i].extend_from_slice(row(start + (y + top) * stride + left, cw)?);
                    }
                }
            }
            Ok((YuvPlanes::U8(planes), 8, strides))
        }
        _ => Err(Error::Unsupported("MediaCodec's output format (a vendor layout)")),
    }
}

/// The layout every picture is read into.
pub const LAYOUT: PixelLayout = PixelLayout::I420;

#[cfg(test)]
mod tests {
    use super::*;

    /// A 5x3 picture at (2, 2) in an 8-row buffer with 16-byte rows; samples say where they are.
    fn geometry(color_format: i32, stride: usize) -> Geometry {
        Geometry { color_format, stride, slice_height: 8, left: 2, top: 2, width: 5, height: 3 }
    }

    fn u8_planes(p: YuvPlanes) -> [Vec<u8>; 3] {
        match p {
            YuvPlanes::U8(p) => p,
            YuvPlanes::U16(_) => panic!("8-bit expected"),
        }
    }

    #[test]
    fn nv12_with_padding_and_crop() {
        let mut data = vec![0u8; 16 * 12];
        for y in 0..8 {
            for x in 0..16 {
                data[y * 16 + x] = (y * 16 + x) as u8;
            }
        }
        for y in 0..4 {
            for x in 0..8 {
                data[128 + y * 16 + x * 2] = 100 + (y * 8 + x) as u8;
                data[128 + y * 16 + x * 2 + 1] = 200 + (y * 8 + x) as u8;
            }
        }
        let (planes, depth, strides) = read(&data, &geometry(SEMI_PLANAR, 16), false).unwrap();
        let [y, u, v] = u8_planes(planes);
        assert_eq!((depth, strides), (8, [5, 3, 3]));
        assert_eq!(y, [34, 35, 36, 37, 38, 50, 51, 52, 53, 54, 66, 67, 68, 69, 70]);
        assert_eq!(u, [109, 110, 111, 117, 118, 119]);
        assert_eq!(v, [209, 210, 211, 217, 218, 219]);
    }

    #[test]
    fn i420_planes_follow_each_other() {
        let mut data = vec![7u8; 16 * 12];
        for i in 0..32 {
            data[128 + i] = i as u8;
            data[160 + i] = 100 + i as u8;
        }
        let [y, u, v] = u8_planes(read(&data, &geometry(PLANAR, 16), true).unwrap().0);
        assert_eq!(y, [7; 15]);
        assert_eq!(u, [9, 10, 11, 17, 18, 19]);
        assert_eq!(v, [109, 110, 111, 117, 118, 119]);
    }

    #[test]
    fn p010_keeps_or_drops_the_low_bits() {
        let mut data = vec![0u8; 32 * 12];
        for (i, s) in data.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            *s = (((i % 1024) as u16) << 6).to_le_bytes();
        }
        let g = geometry(P010, 32);
        let (YuvPlanes::U16([y, u, v]), 10, _) = read(&data, &g, true).unwrap() else { panic!("10-bit expected") };
        assert_eq!(y[..5], [34, 35, 36, 37, 38]);
        assert_eq!((u[0], v[0], u[1]), (146, 147, 148));
        let [y, ..] = u8_planes(read(&data, &g, false).unwrap().0);
        assert_eq!(y[..5], [8, 8, 9, 9, 9]);
    }

    #[test]
    fn short_buffers_and_vendor_layouts_are_errors() {
        assert!(read(&[0; 100], &geometry(SEMI_PLANAR, 16), false).is_err());
        assert!(matches!(read(&[0; 1000], &geometry(0x7FA3_0C04, 16), false), Err(Error::Unsupported(_))));
    }
}
