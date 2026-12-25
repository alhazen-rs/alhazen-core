# alhazen-core

[![crates.io](https://img.shields.io/crates/v/alhazen-core.svg)](https://crates.io/crates/alhazen-core)
[![docs.rs](https://img.shields.io/docsrs/alhazen-core)](https://docs.rs/alhazen-core)
[![CI](https://github.com/alhazen-rs/alhazen-core/actions/workflows/ci.yml/badge.svg)](https://github.com/alhazen-rs/alhazen-core/actions/workflows/ci.yml)

**A native media engine for Rust.** Give it a file or a URL; it hands you video frames on time
and plays the sound. Pure-Rust decoders everywhere, the operating system's GPU decoders where
available, and no GStreamer, bundled ffmpeg or browser engine.

alhazen-core has no UI dependency. Use it to build a video player in any toolkit: GPUI (see
[alhazen-gpui](https://github.com/alhazen-rs/alhazen-gpui)), egui, iced, Slint, a game engine,
or your own renderer.

> Named after **Ibn al-Haytham** (Alhazen, c. 965–1040), whose *Book of Optics* first
> explained how images form, the science behind every camera and screen.

```rust
use alhazen_core::{Player, PlayerConfig, Source};

let player = Player::open(Source::parse("https://example.com/movie.mkv")?, PlayerConfig::default())?;
player.play();
// In your render loop:
if let Some(frame) = player.current_frame() { /* draw it */ }
```

## Features

- **Plays out of the box, on every platform:** AV1, VP9 (multi-threaded), VP8, ProRes, Opus,
  Vorbis, FLAC, AAC (LC, HE-AAC v1/v2), MP3 and PCM in pure Rust, under permissive licences.
- **Music files too:** `.mp3`, `.aac`, `.flac`, `.wav`, `.ogg` and `.opus` play natively, with
  their tags and cover art (`Player::metadata()`).
- **The OS's own decoders on Windows:** H.264, HEVC, VP9 and AV1 on the GPU, plus AAC, MP3,
  AC-3, E-AC-3 and ALAC, through Media Foundation. Nothing to install; Windows covers the
  codec licences.
- **Apple's decoders on macOS:** H.264 and HEVC (8- and 10-bit) on the GPU through
  VideoToolbox, plus AV1, VP9 and ProRes on Macs with hardware for them; ALAC, AC-3, E-AC-3 and
  xHE-AAC through AudioToolbox. Nothing to install (Apple Silicon, macOS 12 or later).
- **Android phones' own decoders:** H.264, HEVC, VP8, VP9 and AV1 through MediaCodec, whichever
  the phone has (10-bit where it can). On Android 10 and newer frames go to the screen without
  being copied, each at its exact time: 1080p60 at 60 fps on a Snapdragon 680. VP8, VP9
  and AV1 the hardware doesn't take go to the pure-Rust decoders. 64-bit phones; checked frame by
  frame on that one so far.
- **AMD and Intel GPUs on Linux:** H.264 (8-bit 4:2:0, progressive and MBAFF), HEVC (Main and
  Main 10), AV1 (profile 0, 8- and 10-bit; not fully tested on AMD or Intel hardware yet), VP9 (8- and 10-bit
  4:2:0) and VP8 decode on the GPU through VA-API, libva loaded at runtime. VA-API leaves
  the stream's headers, picture order and references to the application; ours are checked
  picture by picture against a software decoder, and against what ffmpeg sends the driver.
  VP9 streams that change size between keyframes (resizing, SVC) stay on the GPU; a picture
  the GPU can't take hands the rest of the stream to the CPU from the last keyframe. On an
  AMD Vega GPU, every libvpx resize and SVC conformance stream decodes frame for frame.
- **NVIDIA GPUs on Linux:** H.264, HEVC, VP8, VP9 and AV1 (8- and 10-bit) decode on the GPU
  through NVDEC, scaled to your display size on the GPU. Loaded from the driver at runtime:
  nothing to install or build.
- **Everything else through the user's ffmpeg, if they have one:** found at runtime and run as
  a separate program, so nothing is linked and ffmpeg's licence never touches your app.
- **Files and the web:** local files, `file://`, and HTTP(S) streaming with `Range` seeking and
  automatic reconnects.
- **HLS streaming, VOD and live:** `.m3u8` playlists with MPEG-TS, fragmented MP4 or packed-audio
  segments, audio in a separate playlist (even on another host), adaptive bitrate with manual
  override, and AES-128. Demuxed natively: no ffmpeg needed.
- **A/V sync done right:** audio drives the clock; video follows, drops late frames and catches
  up after stalls. The encoder's start-up padding (MP4 edit lists, Matroska CodecDelay) is
  trimmed, so sound lines up with the picture, and MP3/Opus/Vorbis files play gapless (LAME
  delay and padding, Ogg granules).
- **Smooth on big files:** frames are scaled to the size you display them at before colour
  conversion, and a decoder that can't keep up hands over to a faster one automatically.

## Contents

- [Getting started](#getting-started)
- [Integrating with a UI toolkit](#integrating-with-a-ui-toolkit)
- [Subtitles](#subtitles)
  - [Text subtitles (SRT, WebVTT, and ASS)](#text-subtitles-srt-webvtt-and-ass)
  - [Blu-ray bitmap subtitles (PGS)](#blu-ray-bitmap-subtitles-pgs)
- [Supported formats](#supported-formats)
- [How decoding is chosen](#how-decoding-is-chosen)
- [Cargo features](#cargo-features)
- [Configuration](#configuration)
- [Events and state](#events-and-state)
- [Environment variables](#environment-variables)
- [Platform requirements](#platform-requirements)
- [Performance](#performance)
- [Development](#development)
- [License](#license)

## Getting started

```toml
[dependencies]
alhazen-core = "0.9"

# Decoding unoptimized is many times slower than real time: optimize the decoders even in
# debug builds.
[profile.dev.package.rav1d]
opt-level = 3
[profile.dev.package.vp9-mt]
opt-level = 3
```

```rust
use std::time::Duration;
use alhazen_core::{Player, PlayerConfig, PlayerEvent, Source, VideoFrame};

fn main() -> alhazen_core::Result<()> {
    let player = Player::open(Source::parse("movie.mkv")?, PlayerConfig::default())?;
    let events = player.events(); // crossbeam Receiver<PlayerEvent>
    player.play();

    loop {
        // The frame due now, by the audio clock. Call it every time you draw.
        if let Some(VideoFrame::Cpu { width, height, bgra, pts }) = player.current_frame() {
            // bgra: tightly packed BGRA, width * 4 bytes per row. Upload it and draw.
        }
        for event in events.try_iter() {
            match event {
                PlayerEvent::Warning(w) => eprintln!("warning: {w}"),
                PlayerEvent::Ended => return Ok(()),
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}
```

`Player` is `Send + Sync`; keep it in an `Arc` and call it from any thread.

| Control | Query |
|---|---|
| `play()`, `pause()` | `state()` |
| `seek(Duration)` | `position()`, `duration()`, `is_seekable()` |
| `set_volume(0.0..=1.0)`, `set_muted(bool)` | `volume()`, `is_muted()` |
| `set_max_output_size(Option<(w, h)>)` | `has_video()`, `has_audio()`, `video_size()` |
| | `current_frame()`, `events()`, `stats()`, `metadata()` |

## Integrating with a UI toolkit

A player in any toolkit comes down to three things:

1. **Draw `current_frame()` every frame while playing.** It returns the frame due at the
   current audio position. Cache the texture and re-upload only when `pts` changes.
2. **Tell the engine how big you draw:** `player.set_max_output_size(Some((w, h)))` with the
   view's size in physical pixels. 4K frames shown in a small view are then scaled down
   before colour conversion, which saves most of the CPU time.
3. **Listen to `events()`** to repaint when paused (`FrameReady`), and to show `Warning`s and
   errors.

**Frame formats.** `PlayerConfig::frame_formats` lists what your renderer can draw, most
preferred first; `Bgra` is always the fallback:

| Format | You get | When to use it |
|---|---|---|
| `Bgra` (default) | `VideoFrame::Bgra`, SDR, tone mapped when the source is HDR | Any renderer that draws images |
| `Yuv` | `VideoFrame::Yuv`, 8-bit planes + `ColorInfo` | Your own YUV shader |
| `Yuv10` | `VideoFrame::Yuv`, 10-bit planes + HDR metadata (primaries, PQ/HLG, mastering, MaxCLL) | HDR-capable renderers |
| `Native` (macOS) | `VideoFrame::Native`, VideoToolbox's IOSurface-backed pixel buffer | Zero-copy drawing (Metal, GPUI's `paint_surface`) |
| `Native` (Android 10+) | `VideoFrame::Native`, the decoder's own `AHardwareBuffer` | Zero-copy: `mediacodec::Presenter` shows it on a window, or import it into Vulkan or OpenGL ES |
| `DmaBuf` (Linux) | `VideoFrame::DmaBuf`, the GPU's picture as DMA-BUF file descriptors (NV12, or P010 for 10-bit) with DRM modifier, planes and colour description | Zero-copy drawing (EGL, Vulkan, Wayland). VA-API (AMD, Intel) exports; NVDEC exports only where CUDA reports DMA-BUF support (`CU_DEVICE_ATTRIBUTE_DMA_BUF_SUPPORTED`, which an RTX 4060 on driver 620.85 doesn't); everywhere else the next format listed is used |

A `DmaBuf` frame keeps its GPU picture from being decoded into again until it and its clones
are dropped, so hold only the few frames you draw (the decoder keeps eight spares).

On Android, hand frames to the presenter a little early and the system shows each on time:

```rust,ignore
// `window`: the ANativeWindow. Drop the presenter before the window goes away.
let mut presenter = unsafe { Presenter::new(window) }?;
// Every few milliseconds, until the same frame comes back:
if let Some((VideoFrame::Native(frame), due)) = player.upcoming_frame(Duration::from_millis(50)) {
    presenter.show(&frame, (x, y, width, height), Some(due));
}
```

`stats().conversion` says how frames are made ready (`gpu`, `cpu`, `cpu (fallback)`,
`zero-copy`) and `stats().hdr` the source's transfer function.

[alhazen-gpui](https://github.com/alhazen-rs/alhazen-gpui) is a complete example: about 450
lines for the player entity and the element.

## Subtitles

### Text subtitles (SRT, WebVTT, and ASS)

Parse a sidecar once, then query it at the player's media position on each redraw:

```rust
use alhazen_core::subtitle::SubtitleTrack;

// Format (SRT, WebVTT, or ASS/SSA) and encoding (UTF-8, UTF-16, or legacy ones such as
// Windows-1256 or GBK) are detected from the file's content.
let track = SubtitleTrack::parse_bytes(&std::fs::read("movie.ass")?);
// Broken cues are left out; the rest plays. `track.skipped()` lists them (line and reason).

// In the render loop, draw every active cue, including overlapping dialogue.
for cue in track.active_at(player.position()) {
    // `cue.text` keeps inline markup as untrusted text; `cue.plain_text()` strips WebVTT/SRT
    // tags and ASS `{\...}` override blocks, and decodes HTML entities (`&amp;`, `&lt;`, ...).
    let text = cue.plain_text();
}
```

`parse_bytes` detects both the character encoding (UTF-8 or UTF-16 with or without a BOM, or a
legacy encoding such as Windows-1256, Windows-1251 or GBK, guessed the way Firefox guesses
unlabeled pages) and the subtitle format from content. Explicit entry points (`from_srt`,
`from_srt_bytes`, `from_vtt`, `from_vtt_bytes`, `from_ass`, `from_ass_bytes`, and `parse` for
`&str`) are also available.

Replace the displayed subtitles with the query result, clearing them when it is empty.
Seeking and speed changes need no separate subtitle clock. The application chooses
the file and renders the text.

For Matroska and MP4, `Demuxer::subtitle_tracks()` lists embedded subtitles in
container order without advancing the reader. Each `SubtitleTrackInfo` gives the
subtitle codec, language, name and selection flags. The corresponding entry in
`streams()` keeps `StreamKind::Other`. Pass the track's `id` to `subtitle::extract_track`.
IDs can have gaps or appear out of numerical order. For a selection from the full
stream list, use `SubtitleTrackInfo::for_stream_index(&demuxer, index)?` first.
MP4 keeps `streams()` in track-ID order for playback, while `subtitle_tracks()`
follows the file's track order. The two lists can have different indices.

`subtitle::extract_tracks` reads Matroska `S_TEXT/UTF8`, `S_TEXT/WEBVTT`, `S_TEXT/ASS`
and MP4 `tx3g` and `wvtt` as text. Bitmap tracks return metadata and an empty text
track. Use `is_text()` or `is_pgs()` to choose a decoder. For single text samples,
`next_packet_for(id)` returns a `TimedPacket` that `subtitle::decode_packet` takes
along with the track's `SubtitleCodec`. Extracting a whole text track consumes the
reader through EOF. Use a separate reader for playback and extract off the UI thread.
For a bilingual pair, use
`subtitle::extract_tracks_matching(&mut demuxer, |t| matches!(t.id, 2 | 5))` to read
both tracks in one pass. MP4 uses its sample index. Local seekable Matroska files
still require walking block headers, but can skip unrelated payloads.

For long files, create a `subtitle::SubtitleScan` on a separate demuxer. Call
`advance(256)` on a worker to process up to 256 steps, including skipped blocks.
After each batch, `new_cues(id)` borrows the newly decoded cues with known durations.
When `advance` returns true, `finish()` builds the sorted tracks for `active_at`.
Calling `finish()` earlier reads the remainder. To cancel, drop the scan between
batches. This leaves the reader at its current position and does not interrupt
an I/O call in progress.

When a Matroska subtitle lacks both block and default duration, whole-track extraction
uses the next later timestamp on the same track in display order (RFC 9559 §5.1.3.5.3).
This includes empty clearing samples. An explicit zero duration stays empty. A final
cue without a known end is omitted. Single-packet decoding requires a positive duration.

#### Styled ASS and SSA

For positioned text, use `subtitle::ass::Track::parse_bytes(&bytes)` for a sidecar
or `subtitle::ass::Track::extract(&mut demuxer, id)?` for a Matroska track with
its script header. `track.text()` provides the ordinary text timeline and diagnostics.

Call `track.active_at(player.position())` to get lines in drawing order. Each
line borrows styled text runs. Scale its anchor and margins from the script
resolution (`track.resolution()` when available) to the video rectangle.
An explicit `\pos` or `\move` sets the position of the alignment point.
Multiply the straight RGBA alpha values by `line.opacity` for `\fad` and `\fade`.
The host selects fonts, shapes and wraps text, and handles collisions. Vector
drawings, karaoke timing and animated style transforms are unsupported.

#### HLS WebVTT

For HLS, refresh `player.subtitle_renditions()` when the variant changes. Call
`player.fetch_subtitle_track(&rendition)` on a worker thread to download one playlist snapshot.
This uses the main clock for discontinuities already observed by the player. Later ones fall
back to playlist timing until reloaded. The standalone `hls::fetch_subtitle_track(&url)`
has no player clock and assumes the first map is aligned to the playlist.

For live WebVTT, create `let mut subs = player.subtitle_playlist(&rendition)?;`
and call `subs.refresh()?` on a worker. It returns the suggested delay until the
next refresh, or `None` at the end of the playlist. Query the last successful
window with `subs.track().active_at(player.position())`. Overlapping segments
are reused. A sliding window drops expired segments, and a failed download leaves
the previous track intact. After the playlist ends, another refresh can realign
cached cues with a newly observed playback clock without making network requests.
Create a fresh playlist when switching renditions. The standalone constructor
`hls::SubtitlePlaylist::new(url)` uses playlist timing alone.

### Blu-ray bitmap subtitles (PGS)

For a `.sup` sidecar, iterate over `subtitle::pgs::SupReader::new(buffered_reader)`.
For [Matroska PGS](https://www.matroska.org/technical/subtitles.html#hdmv-presentation-graphics-subtitles),
select a track with `info.is_pgs()` and create one `subtitle::pgs::Decoder::default()`
for that track. Read packets with `next_packet_for(info.id)` on a separate demuxer.
Call `decoder.push(&packet)?` for each packet. A return value of `None` means more
segments are needed. At EOF, call `decoder.finish()` to check for incomplete data.

Both paths yield a `Display`. At `start`, replace the previous overlay with its
regions in order. An empty display clears the overlay. Clear it also at `end`
if supplied and no newer display has replaced it. Scale each region's coordinates
from the display dimensions to the video rectangle. Pixels are BGRA with straight
alpha. Each region carries its own forced-display flag. After seeking, discard
queued displays, reset the decoder and feed it from an epoch start or acquisition
point at or before the target. The decoder keeps only the current graphics state.

For random access to a finite track, use `subtitle::pgs::Track::from_sup(reader)?`
or `subtitle::pgs::Track::extract(&mut demuxer, info.id)?`. Build the index on a
worker. It retains the compressed track in memory. Query
`track.active_at(player.position())?` to borrow the current display, including
after a backward seek. Clear the overlay on `None`. Repeated queries reuse the
same bitmap until the display changes. A seek may decode earlier objects and
palette updates from the nearest independent composition.

## Supported formats

### Sources

| Source | Example | Notes |
|---|---|---|
| Local file | `movie.mkv`, `C:\Videos\a.mp4` | |
| File URL | `file:///home/me/a.webm` | |
| HTTP(S) | `https://host/a.webm` | Seeks with `Range` requests when the server allows it; reconnects with backoff. |
| HLS | `https://host/a.m3u8` | VOD and live (see [HLS](#hls)). |
| DASH | `https://host/a.mpd` | Recognised, not playable yet (roadmap). |

### Containers

| Container | Extensions |
|---|---|
| Matroska / WebM | `.mkv`, `.webm`, `.mka` |
| ISO BMFF / QuickTime | `.mp4`, `.m4v`, `.m4a`, `.mov` |
| MP3 | `.mp3` (gapless with a LAME/Xing header) |
| AAC (ADTS) | `.aac` |
| FLAC | `.flac` |
| WAV | `.wav` (PCM, float, WAVE_FORMAT_EXTENSIBLE) |
| Ogg (Vorbis, Opus, FLAC) | `.ogg`, `.opus`, `.oga` |
| MPEG transport stream | `.ts`, `.m2ts` (H.264, HEVC, AAC, MP3, AC-3, E-AC-3) |

Containers are recognised by their content, not their extension. Raw video streams (`.h264`,
`.hevc`) need a container for now.

### HLS

`Source::parse("https://host/master.m3u8")` plays HTTP Live Streaming through the same `Player`:

- **Playlists:** master playlists (variants, `EXT-X-MEDIA` audio renditions) and media playlists;
  VOD seeks like a file; live streams start three target durations behind the edge, follow the
  playlist, and end when it stops updating (live streams are not seekable).
- **Segments:** MPEG-TS, fragmented MP4 / CMAF (`EXT-X-MAP`), and packed audio (ADTS/MP3 with an
  ID3 timestamp), with byte ranges and discontinuities (a new resolution or codec mid-stream
  reopens the decoder).
- **Separate audio:** variants whose audio lives in its own playlist (`AUDIO="group"`), possibly
  on another host, play in sync with the video; `Player::audio_renditions()` and
  `set_audio_rendition(i)` switch between languages.
- **Quality:** adaptive bitrate by default (throughput weighted by download time, buffer-aware,
  one step up at a time, straight down when the link drops); `Player::variants()`,
  `current_variant()` and `set_variant(Variant::Index(i))` / `set_variant(Variant::Auto)`;
  `PlayerEvent::VariantChanged(i)` reports switches.
- **Encryption:** `METHOD=AES-128`. DRM (`SAMPLE-AES`, FairPlay, Widevine, PlayReady) is refused
  with `Error::Unsupported`.
- **Robustness:** segment downloads retry with backoff; a missing segment fails VOD with an
  error naming it and is skipped on live streams; dropping the player never waits on a stalled
  download.

- **Subtitles:** WebVTT renditions (`EXT-X-MEDIA:TYPE=SUBTITLES`, `SUBTITLES="group"`) are listed
  by `Player::subtitle_renditions()` and loaded on demand via `Player::fetch_subtitle_track`.
  Supports `X-TIMESTAMP-MAP`, 33-bit timestamp wrap, shared WebVTT headers (`EXT-X-MAP`),
  byte ranges, AES-128 media segments and cross-segment cue deduplication. For live updates,
  call `refresh()` on the playlist returned by `Player::subtitle_playlist`.

Not yet: low-latency HLS, DASH.

### Tags and cover art

`Player::metadata()` returns the title, artist, album, album artist, track, year, genre and the
embedded cover (still encoded, with its MIME type) from ID3v2/ID3v1, Vorbis comments, FLAC
pictures, MP4 `ilst`, Matroska tags and attachments, and RIFF INFO.

```rust,no_run
# use alhazen_core::{Player, PlayerConfig, Source};
let player = Player::open(Source::parse("song.mp3")?, PlayerConfig::default())?;
if let Some(m) = player.metadata() {
    println!("{} — {}", m.artist.as_deref().unwrap_or("?"), m.title.as_deref().unwrap_or("?"));
}
# Ok::<(), alhazen_core::Error>(())
```

### Video

| Codec | Pure Rust (all platforms) | Windows (Media Foundation) | macOS (VideoToolbox) | Linux, NVIDIA (NVDEC) | Linux, AMD/Intel (VA-API) | Android (MediaCodec) | User's ffmpeg |
|---|---|---|---|---|---|---|---|
| AV1 | ✅ rav1d | ✅ GPU¹ | ✅ GPU¹ ³ | ✅ GPU¹ | ✅ GPU¹ ⁶ | ✅ GPU¹ | ✅ |
| VP9 | ✅ vp9-mt, multi-threaded | ✅ GPU¹ | ✅ GPU¹ ³ | ✅ GPU¹ | ✅ GPU¹ | ✅ GPU¹ | ✅ |
| VP8 | ✅ oximedia-codec | | | ✅ GPU¹ | ✅ GPU¹ (Intel) | ✅ GPU¹ | ✅ |
| Apple ProRes (422, 4444, interlaced) | ✅ oxideav-prores | | ✅ GPU¹ ³ | | | | ✅ |
| H.264 / AVC | | ✅ GPU or software | ✅ GPU | ✅ GPU | ✅ GPU⁴ | ✅ GPU or software | ✅ |
| H.265 / HEVC | | ✅ GPU² | ✅ GPU | ✅ GPU | ✅ GPU⁵ | ✅ GPU or software⁷ | ✅ |
| MJPEG, MPEG-4 Part 2, others | | | | | | | ✅ |

¹ Used when the GPU decodes it and `prefer_hardware` is on (the default); otherwise the pure-Rust
decoder is used.
² Needs the HEVC Video Extensions from the Microsoft Store (preinstalled on many PCs).
³ On Macs that decode it in hardware (AV1: M3 and newer; ProRes: M1 Pro/Max/Ultra and newer);
elsewhere the pure-Rust decoder is used.
⁴ 8-bit 4:2:0, progressive or MBAFF; field pictures and FMO go to the next backend.
⁵ Main and Main 10 (4:2:0, 8- and 10-bit); range extensions, screen content and level 8.5 streams go to the next backend.
⁶ Profile 0 (4:2:0, 8- and 10-bit) on GPUs that decode AV1 (AMD RDNA 2 and newer, Intel Xe and newer). Not fully tested on those GPUs yet.
⁷ 10-bit HEVC only on phones whose hardware decodes it.

8- and 10-bit video is supported. Frames are delivered as 8-bit BGRA, converted with the
stream's BT.601/BT.709 matrix and range.

### Audio

| Codec | Pure Rust (all platforms) | Windows (Media Foundation) | macOS (AudioToolbox) | User's ffmpeg |
|---|---|---|---|---|
| Opus (incl. 5.1/7.1) | ✅ | | | ✅ |
| Vorbis | ✅ lewton | | | ✅ |
| FLAC | ✅ claxon | | | ✅ |
| PCM (8–32-bit int, 32/64-bit float) | ✅ | | | ✅ |
| AAC (LC, HE-AAC v1/v2) | ✅ rusty_aac | ✅ | | ✅ |
| xHE-AAC (USAC) | | | ✅ | ✅ |
| MP3 | ✅ rusty_mp3 | ✅ | | ✅ |
| AC-3, E-AC-3 | | ✅ | ✅ | ✅ |
| ALAC | | ✅ | ✅ | ✅ |

Audio is resampled to the output device's rate and mixed to its channel layout.

If a file's audio can't be decoded, the video still plays and a `Warning` explains why. If its
video can't be decoded, `Player::open` fails with `Error::UnsupportedCodec`, listing the backends
it tried.

## How decoding is chosen

Each stream is offered to the backends in priority order; the first that claims it decodes it.

| Backend | Platforms | Claims |
|---|---|---|
| `media-foundation` | Windows | H.264/HEVC/audio whenever Windows has a decoder. VP9/AV1 only with a GPU decoder (Windows' software ones are no faster than ours). |
| `videotoolbox` | macOS | H.264/HEVC always; AV1/VP9/ProRes only with a hardware decoder. Audio only where the pure-Rust decoders have none (ALAC, AC-3, E-AC-3, xHE-AAC). |
| `nvdec` | Linux, NVIDIA | Video the GPU decodes at the stream's size. VP8/VP9/AV1 only with `prefer_hardware` (otherwise after `native`). |
| `vaapi` | Linux, AMD/Intel | H.264 (8-bit 4:2:0, frames), HEVC (Main, Main 10), AV1 (profile 0), VP9 (8- and 10-bit 4:2:0) and VP8 the GPU decodes, at sizes its driver takes. NVIDIA's VA-API driver is left to `nvdec`. |
| `mediacodec` | Android | H.264/HEVC whenever the phone has a decoder. AV1 too (Android's software decoder is faster than ours on ARM). VP8/VP9 only with a hardware decoder. 4:2:0, at sizes it takes. |
| `native` | all | The pure-Rust decoders. |
| `ffmpeg-cli` | all | Whatever the user's `ffmpeg -decoders` lists. GPU decoding with `-hwaccel auto`. |

- `PlayerConfig::prefer_hardware = false` puts `native` before the GPU decoders
  (`media-foundation`, `videotoolbox`, `nvdec`, `mediacodec`) for VP8/VP9/AV1/ProRes.
- **A decoder that can't decode a stream** hands it to the next backend automatically, e.g. a
  GPU without 10-bit H.264 or 4:4:4 support. GPU decoders don't even take such streams when the
  file's setup data shows the variant up front.
- **Automatic fallback:** if a decoder falls behind (more than 100 ms late for 1.5 s), the
  stream switches once to the next backend that can decode it, at the same position.
  `auto_fallback = false` turns this off.
- `backend_order = Some(vec!["ffmpeg-cli", "native"])` tries backends in your order. For full
  control, build a `backend::Registry` and pass it as `PlayerConfig::registry`.
- `player.stats().video_backend` tells you which one is decoding.

ffmpeg is looked for in `PlayerConfig::ffmpeg.path`, then `$ALHAZEN_FFMPEG`, then `PATH`, and on
macOS also Homebrew's and MacPorts' locations (Finder-launched apps don't get the shell's
`PATH`). On Windows it runs inside a Job Object, so closing the player also kills the real
ffmpeg behind a Chocolatey/Scoop shim.

## Cargo features

| Feature | Default | Adds |
|---|---|---|
| `native` | ✅ | Pure-Rust decoders (AV1, VP9, VP8, ProRes, Opus, Vorbis, FLAC, PCM), the MP4/MOV demuxer and the audio-file readers (MP3, AAC/ADTS, FLAC, WAV, Ogg). |
| `http` | ✅ | HTTP(S) sources (`ureq`, rustls). |
| `hls` | ✅ | HTTP Live Streaming (needs `http` and `native`; adds the small RustCrypto `aes`/`cbc` crates). |
| `audio-output` | ✅ | Sound through the default output device (`cpal`). Without it, audio is ignored and video runs on the system clock. |
| `ffmpeg-cli` | ✅ | The runtime ffmpeg backend. Costs nothing when ffmpeg isn't installed. |
| `media-foundation` | ✅ | Windows' decoders. Compiles to nothing on other platforms. |
| `videotoolbox` | ✅ | Apple's decoders on macOS (VideoToolbox, AudioToolbox). Compiles to nothing on other platforms. |
| `nvdec` | ✅ | NVIDIA GPU decoding on Linux (NVDEC), loaded from the driver at runtime. Compiles to nothing on other platforms. |
| `vaapi` | ✅ | AMD and Intel GPU decoding on Linux (VA-API), libva loaded at runtime. Compiles to nothing on other platforms. |
| `native-aac` | ✅ | AAC (LC, Main, LTP, HE-AAC v1/v2) through rusty_aac (pure Rust, Apache-2.0). |
| `native-mp3` | ✅ | MP3 (MPEG-1/2/2.5 Layer III) through rusty_mp3 (pure Rust, Apache-2.0). |

## Configuration

`PlayerConfig` (all fields public; start from `PlayerConfig::default()`):

| Field | Default | Meaning |
|---|---|---|
| `autoplay` | `false` | Start as soon as the first frame is ready. |
| `audio_output` | `Default` | `Default` (system device), `Disabled` (ignore audio), or `Null(..)` (you pull the samples: tests, offline rendering). |
| `prefer_hardware` | `true` | Prefer GPU decoders (Windows) over the pure-Rust VP9/AV1 decoders. |
| `auto_fallback` | `true` | Switch backend when decoding can't keep up. |
| `backend_order` | `None` | Backend names to try first. |
| `ffmpeg` | default | `enabled`, `path`, `hwaccel` (default `true`). |
| `max_output_size` | `None` | Largest frame size to produce; larger frames are scaled down. |
| `decoder_threads` | cores, max 8 | Threads inside a video decoder. |
| `thread_pool` | shared | Rayon pool for colour conversion and scaling. |
| `frame_queue_len` / `packet_queue_len` | `4` / `64` | Buffering ahead. |
| `registry` | `None` | A custom backend `Registry`. |
| `clock` | `None` | Clock when there is no audio (tests inject a mock). |

## Events and state

`PlayerState`: `Loading` → `Buffering` → `Playing` ⇄ `Paused` → `Ended`, or `Error(e)` at any
point. Seeking passes through `Buffering`.

| `PlayerEvent` | When |
|---|---|
| `StateChanged(state)` | Every state change. |
| `FrameReady` | The first frame after opening or seeking is ready; repaint even when paused. |
| `Warning(String)` | Something non-fatal: an audio track without a decoder, no audio device, a backend fallback. |
| `Error(e)` | Playback stopped with an error. |
| `Ended` | The end was reached. |
| `VariantChanged(i)` | HLS: playback moved to variant `i` (adaptive bitrate or `set_variant`). |

## Environment variables

| Variable | Effect |
|---|---|
| `ALHAZEN_FFMPEG=/path/to/ffmpeg` | The ffmpeg program to use (when `PlayerConfig::ffmpeg.path` isn't set). |
| `RUST_LOG=alhazen_core=debug` | Library logging through the `log` crate, with any logger. |
| `ALHAZEN_VAAPI_ANY_DRIVER=1` | Use any VA-API driver, NVIDIA's too (to test the `vaapi` backend on an NVIDIA machine). |

## Platform requirements

- **Rust** 1.92+.
- **x86-64 with the `native` feature:** [`nasm`](https://www.nasm.us/) on `PATH`; rav1d assembles
  its fast AV1 code with it (`apt install nasm`, `brew install nasm`, `winget install NASM.NASM`).
- **Linux with `audio-output`:** ALSA headers (`libasound2-dev` / `alsa-lib`).
- **Windows:** Windows 10 or 11. Media Foundation is missing from "N" editions until the
  Media Feature Pack is installed; the engine then falls back to the other backends.
- **Linux GPU decoding:** an NVIDIA GPU and its proprietary driver (NVDEC), or an AMD or Intel GPU
  with its VA-API driver (libva, loaded at runtime); nothing else at build time. Without them,
  playback uses the other backends. The
  GPU is only woken up once a video needs it, so audio-only playback leaves a laptop's discrete
  GPU asleep.
- **ffmpeg** (optional, at runtime): 4.0+. CI tests 6–9 on Linux, Windows and macOS.

## Performance

- **VP9:** [vp9-mt](https://github.com/alhazen-rs/vp9-mt) decodes tile columns in parallel,
  bit-identical to libvpx: 45 fps vs 17.5 fps single-threaded on a 4K 10-bit stream.
- **GPU conversion:** with hardware decoding, colour conversion, scaling to the display size and
  HDR tone mapping run on the GPU too: a CUDA kernel with NVDEC (Linux), the D3D11 video
  processor with Media Foundation (Windows), and on macOS zero-copy `Native` frames or
  VideoToolbox's pixel transfer for HDR. Frames come back as finished BGRA into reused buffers.
  Measured on a Ryzen 5 5500 + RTX 4060 (NVDEC, CPU time per second of video, 60 fps, no drops):

  | Video | Shown at | Before (CPU conversion) | GPU conversion |
  |---|---|---|---|
  | AV1 4K60 | 3840×2160 | 215% of a core | 65% |
  | AV1 4K60 | 1920×1080 | 41% | 15% |
  | HEVC 4K60 | 3840×2160 | 213% | 65% |
  | HEVC 4K60 | 1920×1080 | 41% | 16% |
  | HEVC 4K120 | 1920×1080 | 83% | 31% |
  | HEVC 8K30 | 1920×1080 | 24% | 11% |

  `cargo run --release --example bench_playback -- <file> [seconds] [--display WxH]` measures it.
- **Scale first:** a 4K frame shown at 1280×720 is scaled down in YUV before conversion.
- **Catch-up:** after a stall, frames more than 50 ms late are skipped (one is still shown per
  100 ms), so video rejoins the audio quickly.

## Development

```bash
cargo test                                        # everything (ffmpeg tests skip without ffmpeg)
cargo clippy --all-targets -- -D warnings
python3 scripts/fetch_vp9_vectors.py target/vp9-vectors
VP9_VECTORS_DIR=target/vp9-vectors cargo test --release --test vp9_conformance
```

- Test fixtures and the ffmpeg commands that made them:
  [`tests/fixtures/README.md`](tests/fixtures/README.md).
- On Windows, `cargo run --release --example mf-check -- tests/fixtures` reports, per codec,
  which Media Foundation decoder ran (GPU or software) and whether it decoded correctly.
  `mf-check --native-type <file>` prints the media types Windows' own demuxer reports.
- CI runs on Linux, Windows and macOS, and checks that the default build stays permissively
  licensed.

## License

Apache License, Version 2.0 ([LICENSE](LICENSE)). If you distribute software that contains
alhazen-core, include the [NOTICE](NOTICE) text (Apache-2.0 §4(d)), for example in an "About" or
"Licenses" screen.

The default build depends only on permissively licensed crates (MIT, Apache-2.0, BSD).
AAC patents: AAC-LC's have largely expired; HE-AAC and Parametric Stereo patents may still apply in
some countries, and rusty_aac's licence grants no patent rights. Apps with that concern can turn
off `native-aac`. `ffmpeg-cli` links nothing: ffmpeg's licence applies to
the ffmpeg program the user installed, not to your app; don't bundle an ffmpeg build without
checking its licence and patent terms.

Part of [Alhazen](https://github.com/alhazen-rs).
