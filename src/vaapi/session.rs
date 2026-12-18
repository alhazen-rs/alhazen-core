//! What every codec's decoder shares: the display, a context with its surfaces for one stream
//! size, parameter buffers, and copying pictures off the GPU as I420.

use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::{Arc, Weak};
use std::time::Duration;

use super::display::Display;
use super::sys::*;
use crate::color::ColorInfo;
use crate::decode::{PixelLayout, YuvFrame, YuvPlanes, chroma_size};
use crate::{Error, Result};

/// What a session is made for: profile, picture size, surface count, and whether its surfaces
/// hold 10-bit samples (AV1's profile 0 is 8- or 10-bit alike).
pub type Key = (VAProfile, u32, u32, usize, bool);

/// Surfaces of one size, made together.
struct Pool {
    surfaces: Vec<VASurfaceID>,
    /// Their size: the picture's, rounded up to even.
    size: (u32, u32),
    ten_bit: bool,
}

/// A config and a context, with the surfaces pictures are decoded into.
struct Session {
    config: VAConfigID,
    context: VAContextID,
    pool: Pool,
    key: Key,
    limits: Limits,
}

pub struct Gpu {
    pub display: Display,
    session: Option<Session>,
    /// Surfaces of earlier sessions that pictures still need (VP9 references across a size
    /// change), kept until `release` finds them unused.
    retired: Vec<Pool>,
    /// Surfaces handed to the app as DMA-BUF: not decoded into while their frame lives.
    leases: Vec<(VASurfaceID, Weak<()>)>,
    /// Extra surfaces per session for the pictures the app holds (`set_exporting`).
    spares: usize,
}

/// Surfaces added to each session while exporting: the frame queue (4 by default) and the
/// renderer (the picture on screen and the one before) hold exported pictures.
const EXPORT_SPARES: usize = 8;

/// Parameter buffers for one picture, let go of when dropped.
pub struct Buffers<'a> {
    gpu: &'a Gpu,
    ids: Vec<VABufferID>,
}

impl Buffers<'_> {
    pub fn add<T>(&mut self, kind: VABufferType, data: &mut T) -> Result<()> {
        self.ids.push(self.gpu.buffer_bytes(kind, (data as *mut T).cast(), size_of::<T>())?);
        Ok(())
    }

    /// An array of `T`s as one buffer of `items.len()` elements (AV1's per-tile slice parameters).
    pub fn add_array<T>(&mut self, kind: VABufferType, items: &mut [T]) -> Result<()> {
        self.ids.push(self.gpu.buffer_elements(kind, items.as_mut_ptr().cast(), size_of::<T>(), items.len())?);
        Ok(())
    }

    pub fn add_bytes(&mut self, kind: VABufferType, data: &[u8]) -> Result<()> {
        // libva copies the bytes in, without writing to them.
        self.ids.push(self.gpu.buffer_bytes(kind, data.as_ptr().cast_mut().cast(), data.len())?);
        Ok(())
    }
}

impl Drop for Buffers<'_> {
    fn drop(&mut self) {
        for id in &self.ids {
            unsafe { (self.gpu.display.va.vaDestroyBuffer)(self.gpu.display.dpy, *id) };
        }
    }
}

impl Gpu {
    pub fn open() -> Result<Gpu> {
        Ok(Gpu { display: Display::open()?, session: None, retired: Vec::new(), leases: Vec::new(), spares: 0 })
    }

    /// Whether this libva can export surfaces as DMA-BUF (`vaExportSurfaceHandle`, libva 2.1).
    pub fn can_export(&self) -> bool {
        self.display.va.vaExportSurfaceHandle.is_some()
    }

    /// Pictures are to be exported (`export`): sessions made from now on get spare surfaces for
    /// the ones the app holds.
    pub fn set_exporting(&mut self) {
        self.spares = EXPORT_SPARES;
    }

    /// Whether the app still holds this surface's picture.
    fn leased(&self, surface: VASurfaceID) -> bool {
        self.leases.iter().any(|(s, lease)| *s == surface && lease.strong_count() > 0)
    }

    /// Makes the session `key` asks for, unless that's the one there. True if it's new: no
    /// surface of the last one is valid any more.
    pub fn session(&mut self, key: Key) -> Result<bool> {
        self.session_keeping(key, |_| false)
    }

    /// `session`, but the last session's surfaces stay valid while `held` claims any of them
    /// (until `release`). The context is made anew, as ffmpeg does on a size change.
    pub fn session_keeping(&mut self, key: Key, held: impl Fn(VASurfaceID) -> bool) -> Result<bool> {
        if self.session.as_ref().is_some_and(|s| s.key == key) {
            return Ok(false);
        }
        if let Some(old) = self.end_session() {
            self.retired.push(old);
        }
        self.release(held);
        let (profile, w, h, count, deep) = key;
        let count = count + self.spares;
        let (va, dpy) = (self.display.va, self.display.dpy);
        let format = if deep { VA_RT_FORMAT_YUV420_10 } else { VA_RT_FORMAT_YUV420 };
        let mut config = VA_INVALID_ID;
        let mut attribs = [VAConfigAttrib { type_: VAConfigAttribRTFormat, value: format }];
        self.display.check(unsafe { (va.vaCreateConfig)(dpy, profile, VAEntrypointVLD, attribs.as_mut_ptr(), 1, &mut config) }, "config")?;
        let limits = self.limits(config);
        // Outside them, the next backend takes over, as ffmpeg's falls back to software. (A larger
        // surface doesn't help: NVIDIA's driver refuses the picture itself.)
        if w > limits.max.0 || h > limits.max.1 || w < limits.min.0 || h < limits.min.1 {
            unsafe { (va.vaDestroyConfig)(dpy, config) };
            return Err(Error::Unsupported("a picture size the GPU doesn't decode"));
        }
        // Even, so both chroma planes cover the picture.
        let size = (w.next_multiple_of(2), h.next_multiple_of(2));
        let mut surfaces = vec![VA_INVALID_SURFACE; count];
        if let Err(e) = self.display.check(unsafe { (va.vaCreateSurfaces)(dpy, format, size.0, size.1, surfaces.as_mut_ptr(), count as u32, std::ptr::null_mut(), 0) }, "surfaces") {
            unsafe { (va.vaDestroyConfig)(dpy, config) };
            return Err(e);
        }
        let mut context = VA_INVALID_ID;
        if let Err(e) = self.display.check(unsafe { (va.vaCreateContext)(dpy, config, size.0 as i32, size.1 as i32, VA_PROGRESSIVE as i32, surfaces.as_mut_ptr(), count as i32, &mut context) }, "context") {
            unsafe {
                (va.vaDestroySurfaces)(dpy, surfaces.as_mut_ptr(), count as i32);
                (va.vaDestroyConfig)(dpy, config);
            }
            return Err(e);
        }
        self.session = Some(Session { config, context, pool: Pool { surfaces, size, ten_bit: deep }, key, limits });
        Ok(true)
    }

    /// Ends the session; its surfaces stay valid while pictures need them (until `release`).
    pub fn retire(&mut self) {
        if let Some(old) = self.end_session() {
            self.retired.push(old);
        }
    }

    /// The size of the session's surfaces.
    pub fn surface_size(&self) -> Option<(u32, u32)> {
        self.session.as_ref().map(|s| s.pool.size)
    }

    /// Whether the session for `profile` takes a picture of `w`x`h` as it is: no larger than its
    /// surfaces and within the driver's limits. (VP9 changes size between keyframes; Mesa's
    /// decoder follows each picture's size within one context, and only there keeps the
    /// references and probabilities it holds for the stream.)
    pub fn takes(&self, profile: VAProfile, w: u32, h: u32) -> bool {
        self.session.as_ref().is_some_and(|s| {
            let (pw, ph) = s.pool.size;
            s.key.0 == profile && w <= pw && h <= ph && w >= s.limits.min.0 && h >= s.limits.min.1 && w <= s.limits.max.0 && h <= s.limits.max.1
        })
    }

    /// The smallest and largest pictures a config takes, as far as the driver says (Mesa gives no
    /// minimum; NVIDIA's gives 128x128 for VP9).
    fn limits(&self, config: VAConfigID) -> Limits {
        let (va, dpy) = (self.display.va, self.display.dpy);
        let mut limits = Limits { min: (1, 1), max: (u32::MAX, u32::MAX) };
        let mut count = 0;
        if unsafe { (va.vaQuerySurfaceAttributes)(dpy, config, std::ptr::null_mut(), &mut count) } != VA_STATUS_SUCCESS as i32 {
            return limits;
        }
        // SAFETY: a C struct of numbers; zero is a valid value for all of it.
        let mut attribs: Vec<VASurfaceAttrib> = vec![unsafe { std::mem::zeroed() }; count as usize];
        if unsafe { (va.vaQuerySurfaceAttributes)(dpy, config, attribs.as_mut_ptr(), &mut count) } != VA_STATUS_SUCCESS as i32 {
            return limits;
        }
        for a in attribs.iter().take(count as usize).filter(|a| a.value.type_ == VAGenericValueTypeInteger) {
            // SAFETY: an integer, as its type says.
            let v = unsafe { a.value.value.i };
            let Ok(v) = u32::try_from(v) else { continue };
            let t = a.type_;
            if t == VASurfaceAttribMinWidth {
                limits.min.0 = v.max(1);
            } else if t == VASurfaceAttribMinHeight {
                limits.min.1 = v.max(1);
            } else if t == VASurfaceAttribMaxWidth && v > 0 {
                limits.max.0 = v;
            } else if t == VASurfaceAttribMaxHeight && v > 0 {
                limits.max.1 = v;
            }
        }
        limits
    }

    /// Destroys the context and config; the surfaces are the caller's.
    fn end_session(&mut self) -> Option<Pool> {
        let s = self.session.take()?;
        let (va, dpy) = (self.display.va, self.display.dpy);
        unsafe {
            (va.vaDestroyContext)(dpy, s.context);
            (va.vaDestroyConfig)(dpy, s.config);
        }
        Some(s.pool)
    }

    fn destroy(&self, mut pool: Pool) {
        unsafe { (self.display.va.vaDestroySurfaces)(self.display.dpy, pool.surfaces.as_mut_ptr(), pool.surfaces.len() as i32) };
    }

    /// Destroys the earlier sessions' surfaces that `held` no longer claims, pool by pool.
    pub fn release(&mut self, held: impl Fn(VASurfaceID) -> bool) {
        self.leases.retain(|(_, lease)| lease.strong_count() > 0);
        let leased: Vec<VASurfaceID> = self.leases.iter().map(|(s, _)| *s).collect();
        let (keep, done): (Vec<Pool>, Vec<Pool>) = std::mem::take(&mut self.retired).into_iter().partition(|p| p.surfaces.iter().any(|s| held(*s) || leased.contains(s)));
        self.retired = keep;
        for pool in done {
            self.destroy(pool);
        }
    }

    fn current(&self) -> Result<&Session> {
        self.session.as_ref().ok_or_else(|| Error::Decode("VA-API: no context".into()))
    }

    /// A surface `held` doesn't claim.
    pub fn free_surface(&self, held: impl Fn(VASurfaceID) -> bool) -> Option<VASurfaceID> {
        self.session.as_ref()?.pool.surfaces.iter().copied().find(|s| !held(*s) && !self.leased(*s))
    }

    /// A decoded surface's picture for the app: exported as DMA-BUF when `export` and the picture
    /// starts at the surface's corner, else copied off the GPU as I420 (`read`).
    pub fn output(&mut self, surface: VASurfaceID, crop: (u32, u32, u32, u32), color: ColorInfo, pts: Duration, ten_bit: bool, export: bool) -> Result<crate::decode::DecodedFrame> {
        if export && crop.0 == 0 && crop.1 == 0 {
            return self.export(surface, (crop.2, crop.3), color, pts).map(crate::decode::DecodedFrame::DmaBuf);
        }
        self.read(surface, crop, color, pts, ten_bit).map(crate::decode::DecodedFrame::Yuv)
    }

    /// A surface's picture as DMA-BUF file descriptors, one composed layer (NV12 or P010). The
    /// surface isn't decoded into again until the frame and its clones are dropped.
    pub fn export(&mut self, surface: VASurfaceID, (width, height): (u32, u32), color: ColorInfo, pts: Duration) -> Result<crate::dmabuf::DmaBufFrame> {
        let (va, dpy) = (self.display.va, self.display.dpy);
        let export = va.vaExportSurfaceHandle.ok_or(Error::Unsupported("DMA-BUF export (libva older than 2.1)"))?;
        self.display.check(unsafe { (va.vaSyncSurface)(dpy, surface) }, "sync")?;
        // One layer of the whole picture (Mesa); else a layer per plane (NVIDIA's driver exports
        // only that way), the same memory either way: luma, then interleaved chroma.
        let mut d = VADRMPRIMESurfaceDescriptor::default();
        let mut call = |layers: u32| unsafe { export(dpy, surface, VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2, VA_EXPORT_SURFACE_READ_ONLY | layers, (&raw mut d).cast()) };
        let mut status = call(VA_EXPORT_SURFACE_COMPOSED_LAYERS);
        if status != VA_STATUS_SUCCESS as i32 {
            status = call(VA_EXPORT_SURFACE_SEPARATE_LAYERS);
        }
        self.display.check(status, "export")?;
        // SAFETY: each fd is a new one libva opened for us; owning them closes them on every path.
        let fds: Vec<OwnedFd> = d.objects[..(d.num_objects as usize).min(4)].iter().map(|o| unsafe { OwnedFd::from_raw_fd(o.fd) }).collect();
        let layers = &d.layers[..(d.num_layers as usize).min(4)];
        let planes: Vec<crate::dmabuf::DmaBufPlane> = layers
            .iter()
            .flat_map(|l| (0..(l.num_planes as usize).min(4)).map(move |i| crate::dmabuf::DmaBufPlane { object: l.object_index[i] as usize, offset: l.offset[i], pitch: l.pitch[i] }))
            .collect();
        let drm_format = match layers {
            [one] => one.drm_format,
            // R8 + GR88 is NV12's memory; R16 + GR1616 is P010's.
            [luma, _] if luma.drm_format == u32::from_le_bytes(*b"R8  ") => crate::dmabuf::fourcc::NV12,
            [luma, _] if luma.drm_format == u32::from_le_bytes(*b"R16 ") => crate::dmabuf::fourcc::P010,
            _ => return Err(Error::Decode(format!("VA-API: export gave {} layers of an unknown layout", layers.len()))),
        };
        if planes.len() != 2 || planes.iter().any(|p| p.object >= fds.len()) {
            return Err(Error::Decode(format!("VA-API: export gave {} planes, not luma and chroma", planes.len())));
        }
        let objects = fds.into_iter().zip(&d.objects).map(|(fd, o)| (fd, o.size, o.drm_format_modifier)).collect();
        let lease = Arc::new(());
        self.leases.retain(|(_, l)| l.strong_count() > 0);
        self.leases.push((surface, Arc::downgrade(&lease)));
        Ok(crate::dmabuf::DmaBufFrame::new(width, height, drm_format, objects, planes, color, pts, Box::new(lease)))
    }

    pub fn buffers(&self) -> Buffers<'_> {
        Buffers { gpu: self, ids: Vec::new() }
    }

    fn buffer_bytes(&self, kind: VABufferType, data: *mut core::ffi::c_void, size: usize) -> Result<VABufferID> {
        self.buffer_elements(kind, data, size, 1)
    }

    fn buffer_elements(&self, kind: VABufferType, data: *mut core::ffi::c_void, size: usize, count: usize) -> Result<VABufferID> {
        let context = self.current()?.context;
        let mut id = VA_INVALID_ID;
        self.display.check(unsafe { (self.display.va.vaCreateBuffer)(self.display.dpy, context, kind, size as u32, count as u32, data, &mut id) }, "buffer")?;
        Ok(id)
    }

    pub fn begin(&self, surface: VASurfaceID) -> Result<()> {
        let context = self.current()?.context;
        self.display.check(unsafe { (self.display.va.vaBeginPicture)(self.display.dpy, context, surface) }, "begin")
    }

    /// Renders `buffers` (VA-API copies them in) and lets go of them.
    pub fn render(&self, mut buffers: Buffers) -> Result<()> {
        let context = self.current()?.context;
        self.display.check(unsafe { (self.display.va.vaRenderPicture)(self.display.dpy, context, buffers.ids.as_mut_ptr(), buffers.ids.len() as i32) }, "render")
    }

    pub fn end(&self) -> Result<()> {
        let context = self.current()?.context;
        self.display.check(unsafe { (self.display.va.vaEndPicture)(self.display.dpy, context) }, "end")
    }

    /// A whole picture at once. It's ended even when rendering fails, so the context can take
    /// the next one.
    pub fn decode(&self, surface: VASurfaceID, buffers: Buffers) -> Result<()> {
        self.begin(surface)?;
        let rendered = self.render(buffers);
        let ended = self.end();
        rendered.and(ended)
    }

    /// The pool a surface belongs to, this session's or an earlier one's.
    fn pool_of(&self, surface: VASurfaceID) -> Option<&Pool> {
        self.session.iter().map(|s| &s.pool).chain(&self.retired).find(|p| p.surfaces.contains(&surface))
    }

    /// A surface's picture as I420: `(x, y, w, h)` of it, `x` and `y` even. 10-bit surfaces
    /// give 16-bit samples with `ten_bit`, else their high 8 bits (as NVDEC's do).
    pub fn read(&self, surface: VASurfaceID, crop: (u32, u32, u32, u32), color: ColorInfo, pts: Duration, ten_bit: bool) -> Result<YuvFrame> {
        let (va, dpy) = (self.display.va, self.display.dpy);
        let pool = self.pool_of(surface).ok_or_else(|| Error::Decode("VA-API: picture of no session".into()))?;
        let ((coded_w, coded_h), deep) = (pool.size, pool.ten_bit);
        let fourcc = if deep { VA_FOURCC_P010 } else { VA_FOURCC_NV12 };
        self.display.check(unsafe { (va.vaSyncSurface)(dpy, surface) }, "sync")?;
        // SAFETY: a C struct of numbers, filled by libva.
        let mut image: VAImage = unsafe { std::mem::zeroed() };
        let derived = unsafe { (va.vaDeriveImage)(dpy, surface, &mut image) } == VA_STATUS_SUCCESS as i32;
        if !derived || image.format.fourcc != fourcc {
            if derived {
                unsafe { (va.vaDestroyImage)(dpy, image.image_id) };
            }
            // No direct view of the surface (or not in its own format): copied into an image of
            // our own.
            let mut format: VAImageFormat = unsafe { std::mem::zeroed() };
            format.fourcc = fourcc;
            format.byte_order = 1;
            format.bits_per_pixel = if deep { 24 } else { 12 };
            self.display.check(unsafe { (va.vaCreateImage)(dpy, &mut format, coded_w as i32, coded_h as i32, &mut image) }, "image")?;
            if let Err(e) = self.display.check(unsafe { (va.vaGetImage)(dpy, surface, 0, 0, coded_w, coded_h, image.image_id) }, "get image") {
                unsafe { (va.vaDestroyImage)(dpy, image.image_id) };
                return Err(e);
            }
        }
        let mut mapped = std::ptr::null_mut();
        let result = self.display.check(unsafe { (va.vaMapBuffer)(dpy, image.buf, &mut mapped) }, "map").and_then(|()| {
            // SAFETY: the mapped image holds `data_size` bytes, planes at their offsets and pitches.
            let bytes = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), image.data_size as usize) };
            let planes = match (deep, ten_bit) {
                (false, _) => nv12_to_i420(bytes, &image, crop).map(YuvPlanes::U8),
                (true, false) => p010_to_i420(bytes, &image, crop, |s| (s >> 8) as u8).map(YuvPlanes::U8),
                (true, true) => p010_to_i420(bytes, &image, crop, |s| s >> 6).map(YuvPlanes::U16),
            };
            unsafe { (va.vaUnmapBuffer)(dpy, image.buf) };
            planes.ok_or_else(|| Error::Decode("VA-API: picture larger than its surface".into()))
        });
        unsafe { (va.vaDestroyImage)(dpy, image.image_id) };
        let planes = result?;
        let (w, h) = (crop.2, crop.3);
        let cw = chroma_size(PixelLayout::I420, w, h).0 as usize;
        let bit_depth = if matches!(planes, YuvPlanes::U16(_)) { 10 } else { 8 };
        Ok(YuvFrame { width: w, height: h, layout: PixelLayout::I420, planes, strides: [w as usize, cw, cw], bit_depth, color, pts })
    }
}

#[derive(Clone, Copy)]
struct Limits {
    min: (u32, u32),
    max: (u32, u32),
}

impl Drop for Gpu {
    fn drop(&mut self) {
        if let Some(pool) = self.end_session() {
            self.destroy(pool);
        }
        self.release(|_| false);
    }
}

fn nv12_to_i420(bytes: &[u8], image: &VAImage, (x, y, w, h): (u32, u32, u32, u32)) -> Option<[Vec<u8>; 3]> {
    let (cw, ch) = chroma_size(PixelLayout::I420, w, h);
    let (y_pitch, uv_pitch) = (image.pitches[0] as usize, image.pitches[1] as usize);
    let (y_off, uv_off) = (image.offsets[0] as usize, image.offsets[1] as usize);
    let mut luma = Vec::with_capacity((w * h) as usize);
    for row in 0..h as usize {
        let start = y_off + (row + y as usize) * y_pitch + x as usize;
        luma.extend_from_slice(bytes.get(start..start + w as usize)?);
    }
    let (mut u, mut v) = (Vec::with_capacity((cw * ch) as usize), Vec::with_capacity((cw * ch) as usize));
    for row in 0..ch as usize {
        let start = uv_off + (row + y as usize / 2) * uv_pitch + (x as usize / 2) * 2;
        for pair in bytes.get(start..start + cw as usize * 2)?.as_chunks::<2>().0 {
            u.push(pair[0]);
            v.push(pair[1]);
        }
    }
    Some([luma, u, v])
}

/// P010 (little-endian 16-bit samples, the value in the high 10 bits) to I420, each sample
/// through `sample`.
fn p010_to_i420<T>(bytes: &[u8], image: &VAImage, (x, y, w, h): (u32, u32, u32, u32), sample: impl Fn(u16) -> T) -> Option<[Vec<T>; 3]> {
    let (cw, ch) = chroma_size(PixelLayout::I420, w, h);
    let (y_pitch, uv_pitch) = (image.pitches[0] as usize, image.pitches[1] as usize);
    let (y_off, uv_off) = (image.offsets[0] as usize, image.offsets[1] as usize);
    let read = |pair: &[u8; 2]| sample(u16::from_le_bytes(*pair));
    let mut luma = Vec::with_capacity((w * h) as usize);
    for row in 0..h as usize {
        let start = y_off + (row + y as usize) * y_pitch + x as usize * 2;
        luma.extend(bytes.get(start..start + w as usize * 2)?.as_chunks::<2>().0.iter().map(read));
    }
    let (mut u, mut v) = (Vec::with_capacity((cw * ch) as usize), Vec::with_capacity((cw * ch) as usize));
    for row in 0..ch as usize {
        let start = uv_off + (row + y as usize / 2) * uv_pitch + (x as usize / 2) * 4;
        for quad in bytes.get(start..start + cw as usize * 4)?.as_chunks::<4>().0 {
            u.push(read(&[quad[0], quad[1]]));
            v.push(read(&[quad[2], quad[3]]));
        }
    }
    Some([luma, u, v])
}
