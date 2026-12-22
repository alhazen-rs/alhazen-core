//! Pictures that never leave the GPU's memory: an `AImageReader` the decoder draws into, the
//! frames taken from it, and `Presenter`, which puts them on the screen through the system
//! compositor. Android 10 and newer.

use std::ffi::{c_char, c_int, c_void};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use libloading::Library;

use super::picture::Crop;
use crate::color::{ColorInfo, ColorMatrix, Transfer};
use crate::{Error, Result};

#[repr(C)]
#[derive(Clone, Copy)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

type OnComplete = unsafe extern "C" fn(*mut c_void, *mut c_void);

macro_rules! api {
    ($($lib:ident { $($field:ident = $symbol:literal: fn($($arg:ty),*) $(-> $ret:ty)?;)* })*) => {
        struct Api {
            $($($field: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*)*
            _libraries: Vec<Library>,
        }

        impl Api {
            fn load() -> std::result::Result<Api, libloading::Error> {
                // SAFETY: system libraries, kept loaded; the signatures are those of
                // NdkImage.h, NdkImageReader.h and surface_control.h.
                unsafe {
                    $(let $lib = Library::new(concat!("lib", stringify!($lib), ".so"))?;)*
                    Ok(Api {
                        $($($field: *$lib.get(concat!($symbol, "\0").as_bytes())?,)*)*
                        _libraries: vec![$($lib),*],
                    })
                }
            }
        }
    };
}

api! {
    mediandk {
        reader_new = "AImageReader_newWithUsage": fn(i32, i32, i32, u64, i32, *mut *mut c_void) -> i32;
        reader_delete = "AImageReader_delete": fn(*mut c_void);
        reader_window = "AImageReader_getWindow": fn(*mut c_void, *mut *mut c_void) -> i32;
        reader_next = "AImageReader_acquireNextImageAsync": fn(*mut c_void, *mut *mut c_void, *mut c_int) -> i32;
        image_delete = "AImage_deleteAsync": fn(*mut c_void, c_int);
        image_buffer = "AImage_getHardwareBuffer": fn(*const c_void, *mut *mut c_void) -> i32;
    }
    android {
        control_new = "ASurfaceControl_createFromWindow": fn(*mut c_void, *const c_char) -> *mut c_void;
        control_release = "ASurfaceControl_release": fn(*mut c_void);
        transaction_new = "ASurfaceTransaction_create": fn() -> *mut c_void;
        transaction_delete = "ASurfaceTransaction_delete": fn(*mut c_void);
        transaction_apply = "ASurfaceTransaction_apply": fn(*mut c_void);
        set_buffer = "ASurfaceTransaction_setBuffer": fn(*mut c_void, *mut c_void, *mut c_void, c_int);
        set_geometry = "ASurfaceTransaction_setGeometry": fn(*mut c_void, *mut c_void, *const Rect, *const Rect, i32);
        set_visibility = "ASurfaceTransaction_setVisibility": fn(*mut c_void, *mut c_void, i8);
        set_time = "ASurfaceTransaction_setDesiredPresentTime": fn(*mut c_void, i64);
        set_data_space = "ASurfaceTransaction_setBufferDataSpace": fn(*mut c_void, *mut c_void, i32);
        set_opaque = "ASurfaceTransaction_setBufferTransparency": fn(*mut c_void, *mut c_void, i8);
        set_on_complete = "ASurfaceTransaction_setOnComplete": fn(*mut c_void, *mut c_void, OnComplete);
        reparent = "ASurfaceTransaction_reparent": fn(*mut c_void, *mut c_void, *mut c_void);
        release_fence = "ASurfaceTransactionStats_getPreviousReleaseFenceFd": fn(*mut c_void, *mut c_void) -> c_int;
    }
}

fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| Api::load().map_err(|e| log::info!("no zero-copy video before Android 10: {e}")).ok()).as_ref()
}

/// Whether pictures can stay on the GPU here (Android 10 and newer).
pub fn available() -> bool {
    api().is_some()
}

/// `AIMAGE_FORMAT_PRIVATE`: whatever layout the decoder likes best.
const PRIVATE: i32 = 0x22;
/// For the compositor and for sampling in a shader.
const USAGE: u64 = 1 << 8 | 1 << 11;
const NO_BUFFER_AVAILABLE: i32 = -30001;
/// Pictures out at a time: the player's queue, those being shown, and one coming in.
const MAX_IMAGES: i32 = 12;
/// How long a picture may take from the decoder to the reader, and for the app to let go of one
/// when it holds them all.
const ARRIVAL: Duration = Duration::from_secs(1);

/// What the decoder draws into. Lives until its last picture is gone.
pub(super) struct Reader {
    api: &'static Api,
    raw: *mut c_void,
    window: *mut c_void,
}

// SAFETY: image readers are thread-safe (the NDK documents their functions as callable from any
// thread), and the window belongs to the reader.
unsafe impl Send for Reader {}
// SAFETY: as above.
unsafe impl Sync for Reader {}

impl Reader {
    pub fn new(width: u32, height: u32) -> Result<Arc<Reader>> {
        let api = api().ok_or(Error::Unsupported("zero-copy video (needs Android 10)"))?;
        let (mut raw, window) = (std::ptr::null_mut(), std::ptr::null_mut());
        // SAFETY: out pointers that outlive the calls; the window is the reader's own.
        unsafe {
            let status = (api.reader_new)(width.max(1) as i32, height.max(1) as i32, PRIVATE, USAGE, MAX_IMAGES, &mut raw);
            if status != 0 || raw.is_null() {
                return Err(Error::Decode(format!("image reader: {status}")));
            }
            let mut reader = Reader { api, raw, window };
            let status = (api.reader_window)(raw, &mut reader.window);
            if status != 0 || reader.window.is_null() {
                return Err(Error::Decode(format!("image reader window: {status}")));
            }
            Ok(Arc::new(reader))
        }
    }

    /// The `ANativeWindow` to give the decoder.
    pub fn window(&self) -> *mut c_void {
        self.window
    }

    /// The next picture the decoder rendered, waiting for it to arrive.
    pub fn next(self: &Arc<Self>, crop: Crop, color: ColorInfo, pts: Duration) -> Result<NativeFrame> {
        let start = Instant::now();
        loop {
            let (mut image, mut fence) = (std::ptr::null_mut(), -1);
            // SAFETY: a live reader; out pointers that outlive the call.
            let status = unsafe { (self.api.reader_next)(self.raw, &mut image, &mut fence) };
            if status == 0 && !image.is_null() {
                let mut buffer = std::ptr::null_mut();
                // SAFETY: the image is ours now, and so is the fence.
                let (status, ready) = unsafe { ((self.api.image_buffer)(image, &mut buffer), (fence >= 0).then(|| OwnedFd::from_raw_fd(fence))) };
                let inner = Arc::new(Picture { reader: self.clone(), image, buffer, ready, released: Mutex::new(None) });
                if status != 0 || buffer.is_null() {
                    return Err(Error::Decode(format!("a picture without a hardware buffer ({status})")));
                }
                return Ok(NativeFrame { inner, crop, width: crop.width as u32, height: crop.height as u32, color, pts });
            }
            // None yet, or the app holds them all.
            if start.elapsed() > ARRIVAL {
                let what = if status == NO_BUFFER_AVAILABLE { "a decoded picture never arrived".into() } else { format!("no picture could be taken ({status})") };
                return Err(Error::Decode(format!("image reader: {what}")));
            }
            std::thread::sleep(Duration::from_micros(500));
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        // SAFETY: ours; every picture holds the reader, so none is left.
        unsafe { (self.api.reader_delete)(self.raw) };
    }
}

struct Picture {
    reader: Arc<Reader>,
    image: *mut c_void,
    buffer: *mut c_void,
    /// Signals when the decoder has finished writing.
    ready: Option<OwnedFd>,
    /// Signals when the screen has finished reading.
    released: Mutex<Option<OwnedFd>>,
}

// SAFETY: the pointers are only passed to thread-safe NDK functions; the image is deleted once,
// by the last owner.
unsafe impl Send for Picture {}
// SAFETY: as above.
unsafe impl Sync for Picture {}

impl Drop for Picture {
    fn drop(&mut self) {
        let fence = self.released.get_mut().unwrap().take().map_or(-1, IntoRawFd::into_raw_fd);
        // SAFETY: ours, and not used again; the call takes the fence.
        unsafe { (self.reader.api.image_delete)(self.image, fence) };
    }
}

/// A decoded picture in the decoder's own GPU memory (an `AHardwareBuffer`), which goes back to
/// the decoder when the last clone is dropped. Show it with a `Presenter`, or import
/// `hardware_buffer` into Vulkan or OpenGL ES.
#[derive(Clone)]
pub struct NativeFrame {
    inner: Arc<Picture>,
    crop: Crop,
    pub width: u32,
    pub height: u32,
    pub color: ColorInfo,
    pub pts: Duration,
}

impl std::fmt::Debug for NativeFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeFrame").field("size", &(self.width, self.height)).field("color", &self.color).field("pts", &self.pts).finish_non_exhaustive()
    }
}

impl NativeFrame {
    /// The `AHardwareBuffer`, valid while this frame lives.
    pub fn hardware_buffer(&self) -> *mut c_void {
        self.inner.buffer
    }

    /// The visible part of the buffer: left, top, width, height.
    pub fn crop(&self) -> (u32, u32, u32, u32) {
        (self.crop.left as u32, self.crop.top as u32, self.width, self.height)
    }

    /// A sync fence to wait for before reading the buffer, if the decoder may still be writing.
    pub fn ready_fence(&self) -> Option<RawFd> {
        self.inner.ready.as_ref().map(AsRawFd::as_raw_fd)
    }

    /// `ADataSpace`: how the compositor should understand the colours.
    fn data_space(&self) -> i32 {
        let standard = match self.color.matrix {
            ColorMatrix::Bt709 => 1 << 16,
            ColorMatrix::Bt601 => 2 << 16,
            ColorMatrix::Bt2020 => 6 << 16,
        };
        let transfer = match self.color.transfer {
            Transfer::Sdr => 3 << 22,
            Transfer::Pq => 7 << 22,
            Transfer::Hlg => 8 << 22,
        };
        standard | transfer | if self.color.full_range { 1 << 27 } else { 2 << 27 }
    }
}

struct Control {
    api: &'static Api,
    raw: *mut c_void,
}

// SAFETY: surface controls are reference-counted handles the NDK allows on any thread.
unsafe impl Send for Control {}
// SAFETY: as above.
unsafe impl Sync for Control {}

impl Drop for Control {
    fn drop(&mut self) {
        // SAFETY: ours, and not used again.
        unsafe { (self.api.control_release)(self.raw) };
    }
}

/// Travels with a transaction until the screen shows it: the picture it replaces.
struct Replaced {
    control: Arc<Control>,
    frame: Option<NativeFrame>,
}

unsafe extern "C" fn replaced(context: *mut c_void, stats: *mut c_void) {
    // SAFETY: the box made in `Presenter::apply`, given back exactly once.
    let done = unsafe { Box::from_raw(context.cast::<Replaced>()) };
    if let Some(frame) = &done.frame {
        // SAFETY: `stats` is valid during this call; the control is alive, and took part.
        let fence = unsafe { (done.control.api.release_fence)(stats, done.control.raw) };
        if fence >= 0 {
            // SAFETY: the fence returned is ours.
            *frame.inner.released.lock().unwrap() = Some(unsafe { OwnedFd::from_raw_fd(fence) });
        }
    }
}

/// Shows `NativeFrame`s on a window without copying them: the system compositor scans the
/// decoder's own memory, in a layer above whatever the app draws in the window. Dropping it
/// removes the picture.
pub struct Presenter {
    control: Arc<Control>,
    shown: Option<NativeFrame>,
}

impl Presenter {
    /// # Safety
    /// `window` is a live `ANativeWindow`, and stays so during this call.
    pub unsafe fn new(window: *mut c_void) -> Result<Presenter> {
        let api = api().ok_or(Error::Unsupported("zero-copy video (needs Android 10)"))?;
        // SAFETY: a live window, by this function's contract, and a terminated name.
        let raw = unsafe { (api.control_new)(window, c"alhazen video".as_ptr()) };
        if raw.is_null() {
            return Err(Error::Decode("the window takes no video layer".into()));
        }
        Ok(Presenter { control: Arc::new(Control { api, raw }), shown: None })
    }

    /// Shows `frame` scaled into `x, y, width, height` of the window, from `at` on (see
    /// `Player::upcoming_frame`); at once with `None`.
    pub fn show(&mut self, frame: &NativeFrame, (x, y, width, height): (i32, i32, u32, u32), at: Option<Instant>) {
        let (left, top, w, h) = frame.crop();
        let source = Rect { left: left as i32, top: top as i32, right: (left + w) as i32, bottom: (top + h) as i32 };
        let place = Rect { left: x, top: y, right: x + width as i32, bottom: y + height as i32 };
        let ready = frame.inner.ready.as_ref().and_then(|f| f.try_clone().ok()).map_or(-1, IntoRawFd::into_raw_fd);
        let (api, control) = (self.control.api, self.control.raw);
        // A frame again (moved or resized) replaces nothing.
        let old = self.shown.replace(frame.clone()).filter(|o| !Arc::ptr_eq(&o.inner, &frame.inner));
        self.apply(old, |t| {
            // SAFETY: live objects; the transaction takes the fence, and its own reference to the
            // buffer; the rectangles are read during the call.
            unsafe {
                (api.set_buffer)(t, control, frame.inner.buffer, ready);
                (api.set_geometry)(t, control, &source, &place, 0);
                (api.set_data_space)(t, control, frame.data_space());
                (api.set_opaque)(t, control, 2);
                (api.set_visibility)(t, control, 1);
                if let Some(at) = at {
                    (api.set_time)(t, monotonic(at));
                }
            }
        });
    }

    fn apply(&self, old: Option<NativeFrame>, fill: impl FnOnce(*mut c_void)) {
        let api = self.control.api;
        let context = Box::into_raw(Box::new(Replaced { control: self.control.clone(), frame: old }));
        // SAFETY: the transaction is ours; the context is given back by `replaced`, which the
        // system calls once for an applied transaction.
        unsafe {
            let t = (api.transaction_new)();
            fill(t);
            (api.set_on_complete)(t, context.cast(), replaced);
            (api.transaction_apply)(t);
            (api.transaction_delete)(t);
        }
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        let (api, control) = (self.control.api, self.control.raw);
        let old = self.shown.take();
        // SAFETY: a live control, taken off the screen.
        self.apply(old, |t| unsafe { (api.reparent)(t, control, std::ptr::null_mut()) });
    }
}

/// `at` in nanoseconds of `CLOCK_MONOTONIC`, which the compositor counts in.
fn monotonic(at: Instant) -> i64 {
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: writes to `now`, which outlives the call.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    #[allow(clippy::useless_conversion)] // 32-bit phones have 32-bit fields
    let (s, ns) = (i64::from(now.tv_sec), i64::from(now.tv_nsec));
    s * 1_000_000_000 + ns + at.saturating_duration_since(Instant::now()).as_nanos() as i64
}
