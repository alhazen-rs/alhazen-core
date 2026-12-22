//! Owned MediaCodec and MediaFormat objects, and which decoders the device has.

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::sync::Mutex;

use super::is_software;
use super::sys::{self, Api, BufferInfo, api};
use crate::hw::select::HwCodec;
use crate::{Error, Result};

pub fn mime(codec: HwCodec) -> Option<&'static CStr> {
    Some(match codec {
        HwCodec::H264 => c"video/avc",
        HwCodec::Hevc => c"video/hevc",
        HwCodec::Vp8 => c"video/x-vnd.on2.vp8",
        HwCodec::Vp9 => c"video/x-vnd.on2.vp9",
        HwCodec::Av1 => c"video/av01",
        _ => return None,
    })
}

/// Android's own software decoder, where nothing else here decodes the codec: for streams the
/// device's hardware turns out not to take (10-bit HEVC on cheaper phones).
pub fn software(codec: HwCodec) -> Option<&'static CStr> {
    match codec {
        HwCodec::H264 => Some(c"c2.android.avc.decoder"),
        HwCodec::Hevc => Some(c"c2.android.hevc.decoder"),
        _ => None,
    }
}

/// Whether the device's preferred decoder for `codec` exists and runs on its hardware; asked
/// once per codec, by creating it.
pub fn decoder(codec: HwCodec) -> Option<bool> {
    static KNOWN: Mutex<Option<HashMap<HwCodec, Option<bool>>>> = Mutex::new(None);
    let mime = mime(codec)?;
    *KNOWN.lock().unwrap().get_or_insert_default().entry(codec).or_insert_with(|| {
        let c = Codec::new(mime, None).ok()?;
        let name = c.name();
        log::info!("MediaCodec {}: {}", mime.to_string_lossy(), name.as_deref().unwrap_or("(unnamed)"));
        // Before Android 9 it doesn't say; those devices' own decoders come first in the list.
        Some(name.is_none_or(|n| !is_software(&n)))
    })
}

/// Whether the device's preferred decoder takes pictures this big, asked once per codec and size.
/// Up to 1080p they all do.
pub fn takes_size(codec: HwCodec, width: u32, height: u32) -> bool {
    type Known = HashMap<(HwCodec, u32, u32), bool>;
    static KNOWN: Mutex<Option<Known>> = Mutex::new(None);
    if width as u64 * height as u64 <= 1920 * 1088 {
        return true;
    }
    let Some(mime) = mime(codec) else { return false };
    *KNOWN.lock().unwrap().get_or_insert_default().entry((codec, width, height)).or_insert_with(|| {
        let configured = || -> Result<()> {
            let mut f = Format::new()?;
            f.set_string(c"mime", mime);
            f.set(c"width", width as i32);
            f.set(c"height", height as i32);
            let c = Codec::new(mime, None)?;
            // SAFETY: live objects; no surface and no DRM.
            check(unsafe { (c.api.configure)(c.raw, f.raw, std::ptr::null_mut(), std::ptr::null_mut(), 0) }, "configure")
        };
        let takes = configured().is_ok();
        log::info!("MediaCodec {}: {width}x{height} {}", mime.to_string_lossy(), if takes { "fits" } else { "is too big" });
        takes
    })
}

fn check(status: i32, what: &str) -> Result<()> {
    if status == sys::OK { Ok(()) } else { Err(Error::Decode(format!("MediaCodec: {what} failed ({status})"))) }
}

pub struct Format {
    api: &'static Api,
    raw: *mut sys::Format,
}

impl Format {
    pub fn new() -> Result<Format> {
        let api = api().ok_or(Error::Unsupported("MediaCodec"))?;
        // SAFETY: no preconditions.
        let raw = unsafe { (api.format_new)() };
        if raw.is_null() { Err(Error::Decode("MediaCodec: no memory for a format".into())) } else { Ok(Format { api, raw }) }
    }

    pub fn set_string(&mut self, key: &CStr, value: &CStr) {
        // SAFETY: a live format and terminated strings, which are copied.
        unsafe { (self.api.format_set_string)(self.raw, key.as_ptr(), value.as_ptr()) }
    }

    pub fn set(&mut self, key: &CStr, value: i32) {
        // SAFETY: as above.
        unsafe { (self.api.format_set_int32)(self.raw, key.as_ptr(), value) }
    }

    /// A rectangle's left, top, right and bottom, inclusive.
    pub fn rect(&self, key: &CStr) -> Option<[i32; 4]> {
        let mut r = [0; 4];
        let [left, top, right, bottom] = &mut r;
        // SAFETY: as above.
        unsafe { (self.api.format_get_rect?)(self.raw, key.as_ptr(), left, top, right, bottom) }.then_some(r)
    }

    pub fn bytes(&self, key: &CStr) -> Option<Vec<u8>> {
        let (mut data, mut len) = (std::ptr::null_mut(), 0);
        // SAFETY: as above; the bytes belong to the format and are copied while it is borrowed.
        unsafe {
            if !(self.api.format_get_buffer)(self.raw, key.as_ptr(), &mut data, &mut len) || data.is_null() {
                return None;
            }
            Some(std::slice::from_raw_parts(data.cast::<u8>(), len).to_vec())
        }
    }

    /// Everything in it, for the log.
    pub fn describe(&self) -> String {
        // SAFETY: a live format; the string is its own until the next call, and copied here.
        unsafe {
            let s = (self.api.format_to_string)(self.raw);
            if s.is_null() { String::new() } else { CStr::from_ptr(s).to_string_lossy().into_owned() }
        }
    }

    pub fn get(&self, key: &CStr) -> Option<i32> {
        let mut v = 0;
        // SAFETY: as above; `v` outlives the call.
        unsafe { (self.api.format_get_int32)(self.raw, key.as_ptr(), &mut v) }.then_some(v)
    }
}

impl Drop for Format {
    fn drop(&mut self) {
        // SAFETY: ours, and not used again.
        unsafe { (self.api.format_delete)(self.raw) };
    }
}

/// What dequeuing an output buffer gave.
pub enum Output {
    /// A buffer's bytes were handed to the callback, or it was empty.
    Buffer { end: bool },
    FormatChanged(Format),
    Nothing,
}

pub struct Codec {
    api: &'static Api,
    raw: *mut sys::Codec,
    started: bool,
}

// SAFETY: MediaCodec objects may be used from any thread, one at a time (`&mut self`).
unsafe impl Send for Codec {}

impl Codec {
    /// The device's preferred decoder for `mime`, or the one called `name`.
    pub fn new(mime: &CStr, name: Option<&CStr>) -> Result<Codec> {
        let api = api().ok_or(Error::Unsupported("MediaCodec"))?;
        // SAFETY: terminated strings.
        let raw = unsafe {
            match name {
                Some(n) => (api.create_by_name)(n.as_ptr()),
                None => (api.create_decoder_by_type)(mime.as_ptr()),
            }
        };
        if raw.is_null() { Err(Error::Unsupported("this codec by the device's decoders")) } else { Ok(Codec { api, raw, started: false }) }
    }

    pub fn name(&self) -> Option<String> {
        let (get, release) = (self.api.get_name?, self.api.release_name?);
        let mut name = std::ptr::null_mut();
        // SAFETY: a live codec; the name is copied before it is given back.
        unsafe {
            if get(self.raw, &mut name) != sys::OK || name.is_null() {
                return None;
            }
            let s: CString = CStr::from_ptr(name).into();
            release(self.raw, name);
            Some(s.to_string_lossy().into_owned())
        }
    }

    /// Starts decoding into buffers, or into `window` when it isn't null.
    ///
    /// # Safety
    /// `window` is null or an `ANativeWindow` that outlives this codec.
    pub unsafe fn start(&mut self, format: &Format, window: *mut std::ffi::c_void) -> Result<()> {
        // SAFETY: live objects, by this function's contract too; no DRM.
        unsafe {
            check((self.api.configure)(self.raw, format.raw, window, std::ptr::null_mut(), 0), "configure")?;
            check((self.api.start)(self.raw), "start")?;
        }
        self.started = true;
        Ok(())
    }

    pub fn flush(&mut self) -> Result<()> {
        // SAFETY: a live, started codec; no buffer of it is held.
        check(unsafe { (self.api.flush)(self.raw) }, "flush")
    }

    /// Queues `data`, waiting up to `timeout_us` for a free buffer. `false` if none came free.
    pub fn queue(&mut self, data: &[u8], pts_us: u64, flags: u32, timeout_us: i64) -> Result<bool> {
        // SAFETY: a live, started codec; the buffer is ours from dequeuing to queueing.
        unsafe {
            let index = (self.api.dequeue_input)(self.raw, timeout_us);
            if index == sys::TRY_AGAIN_LATER {
                return Ok(false);
            }
            let Ok(index) = usize::try_from(index) else { return Err(Error::Decode(format!("MediaCodec: input failed ({index})"))) };
            let mut capacity = 0;
            let buffer = (self.api.input_buffer)(self.raw, index, &mut capacity);
            let fits = !buffer.is_null() && data.len() <= capacity;
            if fits {
                std::ptr::copy_nonoverlapping(data.as_ptr(), buffer, data.len());
            }
            // Given back empty when the packet doesn't fit.
            let (len, flags) = if fits { (data.len(), flags) } else { (0, 0) };
            check((self.api.queue_input)(self.raw, index, 0, len, pts_us, flags), "queue input")?;
            if fits { Ok(true) } else { Err(Error::Decode(format!("MediaCodec: a packet of {} bytes doesn't fit its buffers ({capacity})", data.len()))) }
        }
    }

    /// Takes the next output, waiting up to `timeout_us`; a picture's bytes and timestamp go to
    /// `read` before the buffer is given back. With `render` it goes to the window first, and
    /// `read` gets no bytes.
    pub fn output(&mut self, timeout_us: i64, render: bool, read: impl FnOnce(&[u8], i64) -> Result<()>) -> Result<Output> {
        let mut info = BufferInfo::default();
        // SAFETY: a live, started codec; `info` outlives the call.
        let index = unsafe { (self.api.dequeue_output)(self.raw, &mut info, timeout_us) };
        match index {
            sys::TRY_AGAIN_LATER | sys::OUTPUT_BUFFERS_CHANGED => return Ok(Output::Nothing),
            sys::OUTPUT_FORMAT_CHANGED => return Ok(Output::FormatChanged(self.output_format()?)),
            _ => {}
        }
        let Ok(index) = usize::try_from(index) else { return Err(Error::Decode(format!("MediaCodec: decoding failed ({index})"))) };
        let end = info.flags & sys::FLAG_END_OF_STREAM != 0;
        let picture = info.size > 0 && info.flags & sys::FLAG_CODEC_CONFIG == 0;
        if render {
            // SAFETY: dequeued above, and not used again.
            check(unsafe { (self.api.release_output)(self.raw, index, picture) }, "render output")?;
            if picture {
                read(&[], info.presentation_time_us)?;
            }
            return Ok(Output::Buffer { end });
        }
        let mut result = Ok(());
        if picture {
            let mut len = 0;
            // SAFETY: the buffer is ours until it is released below; `len` is its size.
            let data = unsafe {
                let p = (self.api.output_buffer)(self.raw, index, &mut len);
                if p.is_null() { &[][..] } else { std::slice::from_raw_parts(p, len) }
            };
            let last = (info.offset.max(0) as usize + info.size as usize).min(len);
            result = read(&data[(info.offset.max(0) as usize).min(last)..last], info.presentation_time_us);
        }
        // SAFETY: dequeued above; its bytes are no longer referenced.
        check(unsafe { (self.api.release_output)(self.raw, index, false) }, "release output")?;
        result?;
        Ok(Output::Buffer { end })
    }

    fn output_format(&self) -> Result<Format> {
        // SAFETY: a live codec; the format returned is ours.
        let raw = unsafe { (self.api.output_format)(self.raw) };
        if raw.is_null() { Err(Error::Decode("MediaCodec: no output format".into())) } else { Ok(Format { api: self.api, raw }) }
    }
}

impl Drop for Codec {
    fn drop(&mut self) {
        // SAFETY: ours, and not used again.
        unsafe {
            if self.started {
                (self.api.stop)(self.raw);
            }
            (self.api.delete)(self.raw);
        }
    }
}
