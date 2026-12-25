//! On-demand HLS WebVTT subtitle rendition fetching (`EXT-X-MEDIA:TYPE=SUBTITLES`).
//!
//! Fetching stays separate from video/audio playback so opening a stream never downloads unused
//! subtitle languages. Applications inspect [`Player::subtitle_renditions`](crate::Player::subtitle_renditions)
//! and call [`fetch_subtitle_track`] for the language the user selects, then query the resulting
//! [`SubtitleTrack`] at `player.position()`.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use url::Url;

use super::crypto::{decrypt_aes128, sequence_iv};
use super::http::Fetcher;
use super::playlist::{self, Key, KeyMethod, Playlist, Rendition};
use crate::subtitle::{HlsVttAssembler, SubtitleTrack, parse_vtt_segment_bytes};
use crate::{Error, Result};

/// A WebVTT subtitle track offered by an HLS master playlist (`EXT-X-MEDIA:TYPE=SUBTITLES`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubtitleRendition {
    pub name: String,
    pub language: Option<String>,
    pub default: bool,
    pub forced: bool,
    /// Media playlist URL for this subtitle rendition.
    pub uri: Url,
}

impl SubtitleRendition {
    pub(crate) fn from_rendition(r: &Rendition) -> Option<Self> {
        Some(Self {
            name: r.name.clone(),
            language: r.language.clone(),
            default: r.default,
            forced: r.forced,
            uri: r.uri.clone()?,
        })
    }
}

/// Downloads an HLS WebVTT subtitle media playlist and its segments (including byte ranges and
/// `METHOD=AES-128` encryption), aligning `X-TIMESTAMP-MAP` clocks across discontinuities and
/// deduplicating cues repeated across segment boundaries (RFC 8216 §3.5).
pub fn fetch_subtitle_track(playlist_url: &Url) -> Result<SubtitleTrack> {
    let fetch = Fetcher::new(Arc::new(AtomicBool::new(false)));
    let resp = fetch.get(playlist_url, None)?;
    let text = String::from_utf8_lossy(&resp.data);
    let Playlist::Media(media) = playlist::parse(&text, &resp.url)? else {
        return Err(Error::InvalidSource(format!(
            "{playlist_url}: expected an HLS subtitle media playlist, got a master playlist"
        )));
    };

    let mut keys: HashMap<Url, [u8; 16]> = HashMap::new();
    let mut assembler = HlsVttAssembler::new();
    let mut seg_start = Duration::ZERO;

    for seg in &media.segments {
        let raw = fetch.get(&seg.uri, seg.byte_range)?;
        let bytes = match &seg.key {
            Some(Key { method: KeyMethod::Aes128, uri, iv }) => {
                let key = if let Some(&k) = keys.get(uri) {
                    k
                } else {
                    let fetched = fetch.get(uri, None)?;
                    let k: [u8; 16] = fetched.data.try_into().map_err(|_| {
                        Error::Demux(format!("AES-128 key at {uri} is not 16 bytes"))
                    })?;
                    keys.insert(uri.clone(), k);
                    k
                };
                let iv = iv.unwrap_or_else(|| sequence_iv(seg.sequence));
                decrypt_aes128(&raw.data, &key, &iv)?
            }
            None => raw.data,
        };
        let parsed = parse_vtt_segment_bytes(&bytes);
        assembler.push_segment(seg.discontinuity_seq, seg_start, parsed);
        seg_start += seg.duration;
    }

    Ok(assembler.finish())
}
