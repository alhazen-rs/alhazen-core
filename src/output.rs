//! What the decoders should produce, from the formats the app can draw.

use crate::demux::StreamInfo;
use crate::frame::FrameFormat;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct OutputPrefs {
    /// The decoder may emit `DecodedFrame::Bgra`: converted (SDR, tone mapped) and scaled on the GPU.
    pub gpu_bgra: bool,
    /// macOS and Android: the decoder may emit `DecodedFrame::Native` (macOS: for SDR sources).
    pub native: bool,
    /// Keep 10-bit samples (`YuvPlanes::U16`) instead of shifting them to 8 bits.
    pub ten_bit: bool,
    /// Linux: the decoder may emit `DecodedFrame::DmaBuf`, its pictures exported without a copy.
    pub dmabuf: bool,
}

impl OutputPrefs {
    pub fn for_stream(formats: &[FrameFormat], stream: &StreamInfo) -> OutputPrefs {
        OutputPrefs {
            gpu_bgra: !planes_first(formats),
            native: cfg!(any(target_os = "macos", target_os = "android")) && formats.contains(&FrameFormat::Native),
            ten_bit: formats.contains(&FrameFormat::Yuv10) || hdr_source(stream),
            dmabuf: cfg!(target_os = "linux") && formats.contains(&FrameFormat::DmaBuf),
        }
    }
}

/// Whether the app wants YUV planes rather than BGRA (the first non-native format it lists).
pub(crate) fn planes_first(formats: &[FrameFormat]) -> bool {
    formats
        .iter()
        .find(|f| !matches!(f, FrameFormat::Native | FrameFormat::DmaBuf))
        .is_some_and(|f| matches!(f, FrameFormat::Yuv | FrameFormat::Yuv10))
}

/// Whether the stream is PQ/HLG, by its container tags or its SPS VUI.
fn hdr_source(stream: &StreamInfo) -> bool {
    let vui = stream.extradata.as_deref().and_then(|c| crate::nal::vui_color(&stream.codec, c));
    crate::color::ColorInfo::resolve(stream, vui, stream.height).transfer.is_hdr()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demux::{Codec, StreamKind};

    fn video() -> StreamInfo {
        let mut s = StreamInfo::new(0, StreamKind::Video, Codec::Hevc);
        s.width = 3840;
        s.height = 2160;
        s
    }

    #[test]
    fn default_bgra_wants_gpu_bgra_8bit() {
        let p = OutputPrefs::for_stream(&[FrameFormat::Bgra], &video());
        assert_eq!(p, OutputPrefs { gpu_bgra: true, native: false, ten_bit: false, dmabuf: false });
    }

    #[test]
    fn yuv10_first_keeps_ten_bit_and_planes() {
        let p = OutputPrefs::for_stream(&[FrameFormat::Yuv10, FrameFormat::Bgra], &video());
        assert!(p.ten_bit && !p.gpu_bgra);
    }

    #[test]
    fn native_is_macos_only() {
        let p = OutputPrefs::for_stream(&[FrameFormat::Native, FrameFormat::Bgra], &video());
        assert_eq!(p.native, cfg!(any(target_os = "macos", target_os = "android")));
        assert!(p.gpu_bgra);
    }

    #[test]
    fn dmabuf_is_linux_only_and_keeps_bgra_as_the_fallback() {
        let p = OutputPrefs::for_stream(&[FrameFormat::DmaBuf, FrameFormat::Bgra], &video());
        assert_eq!(p.dmabuf, cfg!(target_os = "linux"));
        assert!(p.gpu_bgra, "decoders that can't export still convert to BGRA on the GPU");
        assert!(!planes_first(&[FrameFormat::DmaBuf, FrameFormat::Bgra]));
        assert!(planes_first(&[FrameFormat::DmaBuf, FrameFormat::Yuv]));
    }

    #[test]
    fn hdr_source_forces_ten_bit() {
        let mut s = video();
        s.transfer = Some(16);
        assert!(OutputPrefs::for_stream(&[FrameFormat::Bgra], &s).ten_bit);
    }
}
