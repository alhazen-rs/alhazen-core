//! Subtitle descriptors are separate from the audio/video codec registry.

/// Container encoding of an embedded subtitle track.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SubtitleCodec {
    /// Matroska plain UTF-8 text.
    SubRip,
    /// Matroska WebVTT.
    WebVtt,
    /// MP4 WebVTT samples with ISO-BMFF boxes.
    Mp4WebVtt,
    /// ASS or SSA dialogue.
    Ass,
    /// 3GPP or QuickTime timed text.
    Tx3g,
    /// Blu-ray Presentation Graphics.
    Pgs,
    /// Unsupported format, retaining the container identifier.
    Other(String),
}

impl std::fmt::Display for SubtitleCodec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::SubRip => "SubRip",
            Self::WebVtt => "WebVTT",
            Self::Mp4WebVtt => "WebVTT (wvtt)",
            Self::Ass => "ASS/SSA",
            Self::Tx3g => "Timed Text (tx3g)",
            Self::Pgs => "PGS",
            Self::Other(id) => id,
        })
    }
}

/// An embedded track reported by [`super::Demuxer::subtitle_tracks`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubtitleTrackInfo {
    /// The container stream ID, not the index in the list.
    pub id: u32,
    pub codec: SubtitleCodec,
    pub language: Option<String>,
    pub name: Option<String>,
    pub default: bool,
    pub forced: bool,
}

impl SubtitleTrackInfo {
    /// A track with no language, title or selection flags.
    pub fn new(id: u32, codec: SubtitleCodec) -> Self {
        Self { id, codec, language: None, name: None, default: false, forced: false }
    }
}
