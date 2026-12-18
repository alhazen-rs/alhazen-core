//! Linux: decoded pictures handed over as DMA-BUF file descriptors (`FrameFormat::DmaBuf`), for
//! renderers that import them into EGL, Vulkan or Wayland without copying the picture.

use std::any::Any;
use std::fmt;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::Arc;
use std::time::Duration;

use crate::color::ColorInfo;

/// DRM fourcc codes (`drm_fourcc.h`) of the layouts decoders hand out.
pub mod fourcc {
    /// 8-bit 4:2:0: a luma plane, then one of interleaved Cb/Cr.
    pub const NV12: u32 = u32::from_le_bytes(*b"NV12");
    /// 10-bit 4:2:0 in 16-bit samples (value in the high 10 bits), planes laid out as NV12's.
    pub const P010: u32 = u32::from_le_bytes(*b"P010");
}

/// One memory object of a picture: a DMA-BUF file descriptor and how its memory is laid out.
pub struct DmaBufObject {
    fd: OwnedFd,
    /// Size of the object in bytes (0 if the driver didn't say).
    pub size: u32,
    /// DRM format modifier (tiling); `0` is linear.
    pub modifier: u64,
}

impl DmaBufObject {
    /// The file descriptor, valid while the frame lives. Import it (dup it to keep it longer).
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

/// One plane of a picture: where it sits in which object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmaBufPlane {
    /// Index into [`DmaBufFrame::objects`].
    pub object: usize,
    pub offset: u32,
    /// Bytes per row.
    pub pitch: u32,
}

struct Inner {
    width: u32,
    height: u32,
    drm_format: u32,
    objects: Vec<DmaBufObject>,
    planes: Vec<DmaBufPlane>,
    color: ColorInfo,
    pts: Duration,
    /// Keeps the decoder from decoding into this picture's memory while the frame lives.
    _lease: Box<dyn Any + Send + Sync>,
}

/// A decoded picture as DMA-BUF file descriptors. Cheap to clone; the decoder doesn't reuse the
/// picture's memory until every clone is dropped, so hold only the few frames you draw.
///
/// The picture is the top-left `width` x `height` of its planes, which may be larger.
#[derive(Clone)]
pub struct DmaBufFrame {
    inner: Arc<Inner>,
}

impl DmaBufFrame {
    #[allow(clippy::too_many_arguments, dead_code)]
    pub(crate) fn new(
        width: u32,
        height: u32,
        drm_format: u32,
        objects: Vec<(OwnedFd, u32, u64)>,
        planes: Vec<DmaBufPlane>,
        color: ColorInfo,
        pts: Duration,
        lease: Box<dyn Any + Send + Sync>,
    ) -> DmaBufFrame {
        let objects = objects.into_iter().map(|(fd, size, modifier)| DmaBufObject { fd, size, modifier }).collect();
        DmaBufFrame { inner: Arc::new(Inner { width, height, drm_format, objects, planes, color, pts, _lease: lease }) }
    }

    pub fn width(&self) -> u32 {
        self.inner.width
    }
    pub fn height(&self) -> u32 {
        self.inner.height
    }
    /// The DRM fourcc of the whole picture: [`fourcc::NV12`] or [`fourcc::P010`].
    pub fn drm_format(&self) -> u32 {
        self.inner.drm_format
    }
    pub fn objects(&self) -> &[DmaBufObject] {
        &self.inner.objects
    }
    /// Luma first, then chroma.
    pub fn planes(&self) -> &[DmaBufPlane] {
        &self.inner.planes
    }
    /// Matrix, range, primaries and transfer (HDR when PQ/HLG) of the samples.
    pub fn color(&self) -> &ColorInfo {
        &self.inner.color
    }
    pub fn pts(&self) -> Duration {
        self.inner.pts
    }
}

impl fmt::Debug for DmaBufFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let i = &self.inner;
        f.debug_struct("DmaBufFrame")
            .field("width", &i.width)
            .field("height", &i.height)
            .field("drm_format", &String::from_utf8_lossy(&i.drm_format.to_le_bytes()))
            .field("modifiers", &i.objects.iter().map(|o| o.modifier).collect::<Vec<_>>())
            .field("planes", &i.planes)
            .field("pts", &i.pts)
            .finish()
    }
}
