//! NVDEC pictures as DMA-BUF (`OutputPrefs::dmabuf`). NVDEC's own surfaces can't be exported,
//! so each picture is copied on the GPU into CUDA memory that was exported once, as linear
//! NV12/P010. The CPU never touches the picture.

use std::ffi::c_void;
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::{Arc, Weak};
use std::time::Duration;

use super::device::check;
use super::sys::*;
use crate::color::ColorInfo;
use crate::dmabuf::{DmaBufFrame, DmaBufPlane, fourcc};
use crate::{Error, Result};

/// Buffers at most: the frame queue (4) and the renderer (2) hold pictures, plus room to decode.
const MAX_BUFFERS: usize = 10;
/// Rows start at this alignment, as GPUs importing linear memory expect.
const PITCH_ALIGN: usize = 256;
/// Exported ranges must be page aligned; CUDA's large allocations are 2 MiB aligned.
const SIZE_ALIGN: usize = 2 << 20;

struct Buffer {
    ptr: CUdeviceptr,
    len: usize,
    /// Bytes per row, luma rows (even), bit depth above 8.
    layout: (usize, usize, bool),
    fd: OwnedFd,
    /// Alive while the app holds a frame of this buffer.
    lease: Weak<()>,
}

#[derive(Default)]
pub(super) struct Exporter {
    buffers: Vec<Buffer>,
}

impl Exporter {
    /// The mapped picture (`pitch`, NV12 or P016, chroma after the even luma rows) copied into a
    /// free exported buffer and handed out as a frame of `size`.
    #[allow(clippy::too_many_arguments)]
    pub fn export(&mut self, api: &Api, src: CUdeviceptr, pitch: usize, size: (u32, u32), deep: bool, color: ColorInfo, pts: Duration) -> Result<DmaBufFrame> {
        let bps = if deep { 2 } else { 1 };
        let (w, h) = (size.0 as usize, size.1 as usize);
        let luma_rows = (h + 1) & !1;
        let layout = ((w * bps).next_multiple_of(PITCH_ALIGN), luma_rows, deep);
        let i = match self.buffers.iter().position(|b| b.layout == layout && b.lease.strong_count() == 0) {
            Some(i) => i,
            None => self.add(api, layout)?,
        };
        let b = &mut self.buffers[i];
        let (out_pitch, rows, _) = b.layout;
        let copy = |from: CUdeviceptr, to: CUdeviceptr, rows: usize| -> Result<()> {
            // SAFETY: a C struct of numbers; zero is a valid value for all of it.
            let mut m: CUDA_MEMCPY2D = unsafe { std::mem::zeroed() };
            m.srcMemoryType = CU_MEMORYTYPE_DEVICE;
            m.srcDevice = from;
            m.srcPitch = pitch;
            m.dstMemoryType = CU_MEMORYTYPE_DEVICE;
            m.dstDevice = to;
            m.dstPitch = out_pitch;
            m.WidthInBytes = w * bps;
            m.Height = rows;
            // SAFETY: the source is the mapped picture (pitch × rows); the destination our buffer,
            // sized for `rows` rows of `out_pitch` at that offset. Synchronous: done on return.
            check(unsafe { (api.cuMemcpy2D)(&m) }, "copy picture for DMA-BUF")
        };
        copy(src, b.ptr, h)?;
        let chroma = out_pitch * rows;
        copy(src + (pitch * luma_rows) as CUdeviceptr, b.ptr + chroma as CUdeviceptr, h.div_ceil(2))?;
        let lease = Arc::new(());
        b.lease = Arc::downgrade(&lease);
        let fd = b.fd.try_clone().map_err(|e| Error::Decode(format!("NVDEC: duplicating a DMA-BUF fd: {e}")))?;
        let planes = vec![DmaBufPlane { object: 0, offset: 0, pitch: out_pitch as u32 }, DmaBufPlane { object: 0, offset: chroma as u32, pitch: out_pitch as u32 }];
        let format = if deep { fourcc::P010 } else { fourcc::NV12 };
        Ok(DmaBufFrame::new(size.0, size.1, format, vec![(fd, b.len as u32, 0)], planes, color, pts, Box::new(lease)))
    }

    /// A new buffer for `layout`, exported once; its index.
    fn add(&mut self, api: &Api, layout: (usize, usize, bool)) -> Result<usize> {
        // Buffers of another size that nothing holds go first.
        self.free_where(api, |b| b.layout != layout && b.lease.strong_count() == 0);
        if self.buffers.len() >= MAX_BUFFERS {
            return Err(Error::Decode("NVDEC: every DMA-BUF picture is still held by the app".into()));
        }
        let export = api.cuMemGetHandleForAddressRange.ok_or(Error::Unsupported("DMA-BUF export (CUDA older than 11.7)"))?;
        let (out_pitch, rows, _) = layout;
        let len = (out_pitch * (rows + rows / 2)).next_multiple_of(SIZE_ALIGN);
        let mut ptr = 0;
        // SAFETY: out-pointer valid; context current (the caller's).
        check(unsafe { (api.cuMemAlloc)(&mut ptr, len) }, "allocate a DMA-BUF picture")?;
        let mut fd: std::ffi::c_int = -1;
        // SAFETY: the whole allocation, 2 MiB aligned, exported as a new file descriptor.
        let exported = check(unsafe { export((&raw mut fd).cast::<c_void>(), ptr, len, CU_MEM_RANGE_HANDLE_TYPE_DMA_BUF_FD, 0) }, "export as DMA-BUF");
        if let Err(e) = exported.and_then(|()| if fd >= 0 { Ok(()) } else { Err(Error::Decode("NVDEC: no DMA-BUF fd".into())) }) {
            // SAFETY: allocated above, freed once.
            unsafe { (api.cuMemFree)(ptr) };
            return Err(e);
        }
        // SAFETY: a new fd the driver opened for us.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        self.buffers.push(Buffer { ptr, len, layout, fd, lease: Weak::new() });
        Ok(self.buffers.len() - 1)
    }

    fn free_where(&mut self, api: &Api, done: impl Fn(&Buffer) -> bool) {
        self.buffers.retain(|b| {
            if done(b) {
                // SAFETY: allocated by `cuMemAlloc`, freed once; nothing holds a frame of it.
                unsafe { (api.cuMemFree)(b.ptr) };
                false
            } else {
                true
            }
        });
    }

    /// Frees the buffers the app no longer holds; the rest are left allocated (their frames'
    /// fds still point at them). Context current.
    pub fn release(&mut self, api: &Api) {
        self.free_where(api, |b| b.lease.strong_count() == 0);
        // shortcut: buffers still held when the decoder goes are leaked (at most MAX_BUFFERS per
        // decoder, only when it's dropped mid-playback); upgrade to a process-wide pool if that shows up.
        self.buffers.clear();
    }
}
