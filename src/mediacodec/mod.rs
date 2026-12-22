//! The Android backend: the phone's own video decoders through MediaCodec (`libmediandk.so`,
//! loaded at runtime), behind our demuxers. H.264, HEVC, VP8, VP9 and AV1, whichever the device
//! has; 10-bit where it can hand out P010 (Android 13 and newer).

pub mod picture;
#[cfg(all(target_os = "android", feature = "mediacodec"))]
mod backend;
#[cfg(all(target_os = "android", feature = "mediacodec"))]
mod codec;
#[cfg(all(target_os = "android", feature = "mediacodec"))]
mod decoder;
#[cfg(all(target_os = "android", feature = "mediacodec"))]
mod surface;
#[cfg(all(target_os = "android", feature = "mediacodec"))]
mod sys;

#[cfg(all(target_os = "android", feature = "mediacodec"))]
pub use backend::MediaCodecBackend;
#[cfg(all(target_os = "android", feature = "mediacodec"))]
pub use decoder::MediaCodecVideoDecoder;
#[cfg(all(target_os = "android", feature = "mediacodec"))]
pub use surface::{NativeFrame, Presenter};

/// Whether a decoder is Android's own software one, by its name (MediaCodec says no more to
/// native code): `OMX.google.*` and `c2.android.*`, or a vendor's that calls itself software.
pub fn is_software(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with("omx.google.") || name.starts_with("c2.android.") || name.starts_with("c2.google.") || name.contains(".sw.") || name.contains("ffmpeg")
}

#[cfg(test)]
mod tests {
    use super::is_software;

    #[test]
    fn software_decoders_by_name() {
        for name in ["OMX.google.h264.decoder", "c2.android.av1-dav1d.decoder", "OMX.SEC.hevc.sw.dec", "OMX.ffmpeg.video.decoder"] {
            assert!(is_software(name), "{name}");
        }
        for name in ["OMX.qcom.video.decoder.avc", "c2.qti.hevc.decoder", "c2.exynos.vp9.decoder", "c2.mtk.av1.decoder", "OMX.SEC.avc.dec"] {
            assert!(!is_software(name), "{name}");
        }
    }
}
