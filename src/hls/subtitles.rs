//! On-demand HLS WebVTT subtitle rendition fetching (`EXT-X-MEDIA:TYPE=SUBTITLES`).
//!
//! Fetching stays separate from video/audio playback so opening a stream never downloads unused
//! subtitle languages. Applications inspect [`Player::subtitle_renditions`](crate::Player::subtitle_renditions)
//! and call [`Player::fetch_subtitle_track`](crate::Player::fetch_subtitle_track) for the selected language, then query the
//! [`SubtitleTrack`] at `player.position()`.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use url::Url;

use super::crypto::{decrypt_aes128, sequence_iv};
use super::http::Fetcher;
use super::playlist::{self, InitSection, Key, KeyMethod, Playlist, Rendition};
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

/// Downloads one playlist snapshot without a player. The first timestamp map in each
/// discontinuity is anchored to playlist time. Prefer [`crate::Player::fetch_subtitle_track`]
/// when the subtitle and main media timestamp origins may differ.
pub fn fetch_subtitle_track(playlist_url: &Url) -> Result<SubtitleTrack> {
    fetch_with_offsets(playlist_url, HashMap::new())
}

pub(super) fn fetch_with_offsets(playlist_url: &Url, offsets: HashMap<u64, i128>) -> Result<SubtitleTrack> {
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
    for (disc, offset) in offsets {
        assembler.set_mpegts_offset(disc, offset);
    }
    let mut init: Option<(&InitSection, Vec<u8>)> = None;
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
        // RFC 8216 §3.5 allows a WebVTT header in a shared initialization section.
        // Cache only the current header; adjacent segments normally share it.
        let parsed = if let Some(map) = &seg.map {
            let header = match &init {
                Some((prev, header)) if *prev == map => header,
                _ => {
                    let mut data = fetch.get(&map.uri, map.byte_range)?.data;
                    let parsed = parse_vtt_segment_bytes(&data);
                    if !parsed.skipped.is_empty() || !parsed.cues.is_empty() {
                        return Err(Error::Demux("invalid WebVTT initialization section".into()));
                    }
                    data.extend_from_slice(b"\n\n");
                    &init.insert((map, data)).1
                }
            };
            parse_vtt_segment_bytes(&[header.as_slice(), &bytes].concat())
        } else {
            parse_vtt_segment_bytes(&bytes)
        };
        assembler.push_segment(seg.discontinuity_seq, seg_start, parsed);
        seg_start += seg.duration;
    }

    Ok(assembler.finish())
}
