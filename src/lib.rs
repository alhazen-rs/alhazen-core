//! Video decoding pipeline with pluggable backends. No UI dependency.

pub mod audio;
pub mod apple;
pub mod backend;
pub mod clock;
pub mod color;
pub mod convert;
pub mod decode;
pub mod demux;
#[cfg(target_os = "linux")]
pub mod dmabuf;
mod error;
pub mod ffmpeg;
pub mod frame;
pub mod hw;
#[cfg(feature = "hls")]
pub mod hls;
mod player;
pub mod mediacodec;
pub mod mf;
pub mod nal;
pub mod nvdec;
pub mod vaapi;
pub mod output;
pub mod scale;
pub mod source;
pub mod subtitle;

pub use demux::{Metadata, Picture};
pub use error::{Error, Result};
pub use ffmpeg::FfmpegConfig;
pub use color::{ColorInfo, HdrMetadata, Primaries, Transfer};
pub use frame::{FrameFormat, VideoFrame};
#[cfg(target_os = "linux")]
pub use dmabuf::DmaBufFrame;
pub use output::OutputPrefs;
pub use player::{Player, PlayerConfig, PlayerEvent, PlayerState, PlayerStats, shared_thread_pool};
pub use source::Source;
