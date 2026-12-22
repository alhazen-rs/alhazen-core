//! `libmediandk.so`: the MediaCodec functions used, looked up at runtime.

use std::ffi::{c_char, c_void};
use std::sync::OnceLock;

use libloading::Library;

pub type Codec = c_void;
pub type Format = c_void;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct BufferInfo {
    pub offset: i32,
    pub size: i32,
    pub presentation_time_us: i64,
    pub flags: u32,
}

pub const OK: i32 = 0;
pub const FLAG_CODEC_CONFIG: u32 = 2;
pub const FLAG_END_OF_STREAM: u32 = 4;
pub const TRY_AGAIN_LATER: isize = -1;
pub const OUTPUT_FORMAT_CHANGED: isize = -2;
pub const OUTPUT_BUFFERS_CHANGED: isize = -3;

macro_rules! api {
    ($($field:ident = $symbol:literal: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        pub struct Api {
            $(pub $field: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
            /// Android 9 and newer.
            pub get_name: Option<unsafe extern "C" fn(*mut Codec, *mut *mut c_char) -> i32>,
            pub release_name: Option<unsafe extern "C" fn(*mut Codec, *mut c_char)>,
            /// The picture's visible part. Android 9 and newer; before, four separate keys.
            pub format_get_rect: Option<unsafe extern "C" fn(*mut Format, *const c_char, *mut i32, *mut i32, *mut i32, *mut i32) -> bool>,
            _library: Library,
        }

        impl Api {
            fn load() -> Result<Api, libloading::Error> {
                // SAFETY: a system library; the signatures are those of NdkMediaCodec.h and
                // NdkMediaFormat.h, and the library stays loaded as long as they are used.
                unsafe {
                    let lib = Library::new("libmediandk.so")?;
                    Ok(Api {
                        $($field: *lib.get(concat!($symbol, "\0").as_bytes())?,)*
                        get_name: lib.get(b"AMediaCodec_getName\0").ok().map(|s| *s),
                        release_name: lib.get(b"AMediaCodec_releaseName\0").ok().map(|s| *s),
                        format_get_rect: lib.get(b"AMediaFormat_getRect\0").ok().map(|s| *s),
                        _library: lib,
                    })
                }
            }
        }
    };
}

api! {
    create_decoder_by_type = "AMediaCodec_createDecoderByType": fn(*const c_char) -> *mut Codec;
    create_by_name = "AMediaCodec_createCodecByName": fn(*const c_char) -> *mut Codec;
    delete = "AMediaCodec_delete": fn(*mut Codec) -> i32;
    configure = "AMediaCodec_configure": fn(*mut Codec, *const Format, *mut c_void, *mut c_void, u32) -> i32;
    start = "AMediaCodec_start": fn(*mut Codec) -> i32;
    stop = "AMediaCodec_stop": fn(*mut Codec) -> i32;
    flush = "AMediaCodec_flush": fn(*mut Codec) -> i32;
    dequeue_input = "AMediaCodec_dequeueInputBuffer": fn(*mut Codec, i64) -> isize;
    input_buffer = "AMediaCodec_getInputBuffer": fn(*mut Codec, usize, *mut usize) -> *mut u8;
    queue_input = "AMediaCodec_queueInputBuffer": fn(*mut Codec, usize, libc::off_t, usize, u64, u32) -> i32;
    dequeue_output = "AMediaCodec_dequeueOutputBuffer": fn(*mut Codec, *mut BufferInfo, i64) -> isize;
    output_buffer = "AMediaCodec_getOutputBuffer": fn(*mut Codec, usize, *mut usize) -> *mut u8;
    release_output = "AMediaCodec_releaseOutputBuffer": fn(*mut Codec, usize, bool) -> i32;
    output_format = "AMediaCodec_getOutputFormat": fn(*mut Codec) -> *mut Format;
    format_get_buffer = "AMediaFormat_getBuffer": fn(*mut Format, *const c_char, *mut *mut c_void, *mut usize) -> bool;
    format_to_string = "AMediaFormat_toString": fn(*mut Format) -> *const c_char;
    format_new = "AMediaFormat_new": fn() -> *mut Format;
    format_delete = "AMediaFormat_delete": fn(*mut Format) -> i32;
    format_set_string = "AMediaFormat_setString": fn(*mut Format, *const c_char, *const c_char);
    format_set_int32 = "AMediaFormat_setInt32": fn(*mut Format, *const c_char, i32);
    format_get_int32 = "AMediaFormat_getInt32": fn(*mut Format, *const c_char, *mut i32) -> bool;
}

/// `None` where the library or one of its functions is missing (before Android 5).
pub fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| Api::load().map_err(|e| log::warn!("MediaCodec: {e}")).ok()).as_ref()
}
