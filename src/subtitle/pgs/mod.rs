//! Blu-ray Presentation Graphics (PGS). Feed one Matroska track to a [`Decoder`]
//! or open a `.sup` sidecar with [`SupReader`]. Both yield complete display
//! replacements, including explicit clears. For random access use [`Track`].
//! No playback clock, text conversion or rendering is involved.
//!
//! ```
//! use alhazen_core::{Result, demux::Demuxer, subtitle::pgs::{Decoder, Display}};
//!
//! fn read_track(reader: &mut dyn Demuxer, id: u32, mut show: impl FnMut(Display)) -> Result<()> {
//!     let mut decoder = Decoder::default();
//!     while let Some(packet) = reader.next_packet_for(id)? {
//!         if let Some(display) = decoder.push(&packet)? {
//!             show(display);
//!         }
//!     }
//!     decoder.finish()
//! }
//! ```

mod object;
mod sup;
mod track;

use std::collections::HashMap;
use std::time::Duration;

use crate::demux::TimedPacket;
use crate::{Error, Result};
use object::Objects;
pub use sup::SupReader;
pub use track::Track;

// Bound both the decoded index cache and the total area expanded per display.
// Repeated references to one image must not bypass the output limit.
const MAX_PIXELS: usize = 16 * 1024 * 1024;
const PCS: u8 = 0x16;
const END: u8 = 0x80;
type Palette = [[u8; 4]; 256];

/// At `start` replace all previous regions in order. An empty list clears the screen.
#[derive(Debug, PartialEq, Eq)]
pub struct Display {
    pub start: Duration,
    /// Exclusive limit from BlockDuration. The next display always supersedes this one.
    pub end: Option<Duration>,
    /// Dimensions of the presentation plane, in pixels.
    pub width: u16,
    pub height: u16,
    pub regions: Vec<Region>,
}

/// One rectangle in presentation coordinates, with its origin at the top left.
#[derive(Debug, PartialEq, Eq)]
pub struct Region {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    /// The object's forced-display flag, independent of the container track flag.
    pub forced: bool,
    /// Tightly packed BGRA, top row first, straight (unpremultiplied) alpha.
    pub bgra: Vec<u8>,
}

/// Stateful PGS decoder. A display set starts with a presentation composition
/// segment (PCS) and ends with END. Object and palette definitions can persist
/// across display sets in an epoch.
#[derive(Default)]
pub struct Decoder {
    source: Option<(u32, u64)>,
    pending: Option<Composition>,
    placements: Vec<Placement>,
    windows: HashMap<u8, Rect>,
    palettes: HashMap<u8, Palette>,
    objects: Objects,
}

struct Composition {
    start: Duration,
    end: Option<Duration>,
    width: u16,
    height: u16,
    palette: u8,
}

struct Placement {
    id: u16,
    window: u8,
    forced: bool,
    x: u16,
    y: u16,
    crop: Option<Rect>,
}

#[derive(Clone, Copy)]
struct Rect {
    x: u16,
    y: u16,
    width: u16,
    height: u16,
}

impl Decoder {
    /// Consume a Matroska block containing one or more complete segments of
    /// one display set. Only the PCS supplies presentation time and duration.
    /// A stream or generation change, or a decode error, drops all cached data.
    pub fn push(&mut self, sample: &TimedPacket) -> Result<Option<Display>> {
        let packet = &sample.packet;
        let source = (packet.stream, packet.generation);
        if self.source != Some(source) {
            self.reset();
            self.source = Some(source);
        }
        let result = self.decode(&packet.data, packet.pts, sample.duration);
        if result.is_err() {
            self.reset();
        }
        result
    }

    /// Call after seeking a standalone demuxer (its packets have no generation
    /// changes). Resume at an epoch start or acquisition point.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Check for a truncated final display set at EOF.
    pub fn finish(self) -> Result<()> {
        if self.pending.is_some() {
            return Err(invalid("missing END segment"));
        }
        Ok(())
    }

    fn decode(&mut self, data: &[u8], pts: Duration, duration: Option<Duration>) -> Result<Option<Display>> {
        self.block(data, pts, duration)?.map(|pcs| self.compose(&pcs)).transpose()
    }

    // Seeking can rebuild the graphics state without expanding intermediate displays to BGRA.
    fn block(&mut self, mut data: &[u8], pts: Duration, duration: Option<Duration>) -> Result<Option<Composition>> {
        loop {
            let (kind, body) = take_segment(&mut data)?;
            let complete = self.segment(kind, body, pts, duration)?;
            if data.is_empty() {
                return Ok(complete);
            }
            if complete.is_some() {
                return Err(invalid("trailing data after END"));
            }
        }
    }

    fn segment(&mut self, kind: u8, mut data: &[u8], pts: Duration, duration: Option<Duration>) -> Result<Option<Composition>> {
        if kind == PCS {
            self.begin(data, pts, duration)?;
            return Ok(None);
        }
        let pcs = self.pending.as_ref().ok_or_else(|| invalid("missing PCS"))?;
        match kind {
            0x14 => {
                let id = byte(&mut data)?;
                let _version = byte(&mut data)?;
                let palette = self.palettes.entry(id).or_insert([[0; 4]; 256]);
                while !data.is_empty() {
                    let index = byte(&mut data)?;
                    let y = byte(&mut data)?;
                    let cr = byte(&mut data)?;
                    let cb = byte(&mut data)?;
                    let alpha = byte(&mut data)?;
                    palette[index as usize] = bgra(y, cr, cb, alpha, pcs.height > 576);
                }
            }
            0x15 => self.objects.push(data)?,
            0x17 => {
                self.windows.clear();
                for _ in 0..byte(&mut data)? {
                    self.windows.insert(byte(&mut data)?, Rect::read(&mut data)?);
                }
                if !data.is_empty() {
                    return Err(invalid("trailing window data"));
                }
            }
            END => {
                if !data.is_empty() || self.objects.incomplete() {
                    return Err(invalid("invalid END or unfinished object"));
                }
                return Ok(self.pending.take());
            }
            _ => return Err(invalid("unknown segment")),
        }
        Ok(None)
    }

    fn begin(&mut self, mut data: &[u8], start: Duration, duration: Option<Duration>) -> Result<()> {
        let header = Header::read(&mut data)?;
        if header.independent {
            // Epoch starts and acquisition points can be decoded independently.
            self.windows.clear();
            self.palettes.clear();
            self.objects = Objects::default();
            self.placements.clear();
        } else if self.pending.is_some() {
            return Err(invalid("missing END segment"));
        }
        if !header.palette_update || header.count != 0 {
            self.placements.clear();
        }
        for _ in 0..header.count {
            let id = word(&mut data)?;
            let window = byte(&mut data)?;
            let flags = byte(&mut data)?;
            let x = word(&mut data)?;
            let y = word(&mut data)?;
            let crop = if flags & 0x80 != 0 { Some(Rect::read(&mut data)?) } else { None };
            self.placements.push(Placement { id, window, forced: flags & 0x40 != 0, x, y, crop });
        }
        if !data.is_empty() {
            return Err(invalid("trailing composition data"));
        }
        let end = duration.map(|d| start.saturating_add(d));
        self.pending = Some(Composition { start, end, width: header.width, height: header.height, palette: header.palette });
        Ok(())
    }

    fn compose(&self, pcs: &Composition) -> Result<Display> {
        let plane = Rect { x: 0, y: 0, width: pcs.width, height: pcs.height };
        let mut regions = Vec::new();
        let mut remaining = MAX_PIXELS;
        for placement in &self.placements {
            let image = self.objects.get(placement.id)?;
            let palette = self.palettes.get(&pcs.palette).ok_or_else(|| invalid("missing palette"))?;
            let crop = placement.crop.unwrap_or(Rect { x: 0, y: 0, width: image.width, height: image.height });
            if crop.right() > u32::from(image.width) || crop.bottom() > u32::from(image.height) {
                return Err(invalid("crop outside object"));
            }
            let dest = Rect { x: placement.x, y: placement.y, ..crop };
            let Some(mut visible) = plane.intersection(dest) else { continue };
            if !self.windows.is_empty() {
                let window = self.windows.get(&placement.window).ok_or_else(|| invalid("missing window"))?;
                let Some(clipped) = window.intersection(visible) else { continue };
                visible = clipped;
            }
            let Rect { x, y, width, height } = visible;
            let size = usize::from(width) * usize::from(height);
            remaining = remaining.checked_sub(size).ok_or_else(|| invalid("display buffer limit"))?;
            let mut bgra = Vec::with_capacity(size * 4);
            let left = usize::from(crop.x + (x - dest.x));
            let top = usize::from(crop.y + (y - dest.y));
            for row in top..top + usize::from(height) {
                let offset = row * usize::from(image.width) + left;
                for &index in &image.indices[offset..offset + usize::from(width)] {
                    bgra.extend_from_slice(&palette[index as usize]);
                }
            }
            regions.push(Region { x, y, width, height, forced: placement.forced, bgra });
        }
        Ok(Display { start: pcs.start, end: pcs.end, width: pcs.width, height: pcs.height, regions })
    }
}

impl Rect {
    fn read(data: &mut &[u8]) -> Result<Self> {
        Ok(Self { x: word(data)?, y: word(data)?, width: word(data)?, height: word(data)? })
    }

    fn right(self) -> u32 {
        u32::from(self.x) + u32::from(self.width)
    }

    fn bottom(self) -> u32 {
        u32::from(self.y) + u32::from(self.height)
    }

    fn intersection(self, other: Self) -> Option<Self> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let width = self.right().min(other.right()).saturating_sub(x.into()) as u16;
        let height = self.bottom().min(other.bottom()).saturating_sub(y.into()) as u16;
        (width > 0 && height > 0).then_some(Self { x, y, width, height })
    }
}

// Limited-range Y,Cr,Cb. Use BT.709 for HD and BT.601 for SD.
fn bgra(y: u8, cr: u8, cb: u8, alpha: u8, hd: bool) -> [u8; 4] {
    let y = 298 * (i32::from(y) - 16);
    let cr = i32::from(cr) - 128;
    let cb = i32::from(cb) - 128;
    let (r, gu, gv, b) = if hd { (459, 55, 136, 541) } else { (409, 100, 208, 516) };
    let channel = |c: i32| ((y + c + 128) >> 8).clamp(0, 255) as u8;
    [channel(b * cb), channel(-gu * cb - gv * cr), channel(r * cr), alpha]
}

struct Header {
    width: u16,
    height: u16,
    independent: bool,
    palette_update: bool,
    palette: u8,
    count: u8,
}

impl Header {
    fn read(data: &mut &[u8]) -> Result<Self> {
        let width = word(data)?;
        let height = word(data)?;
        if width == 0 || height == 0 {
            return Err(invalid("empty presentation plane"));
        }
        let _frame_rate = byte(data)?;
        let _number = word(data)?;
        let independent = byte(data)? & 0xc0 != 0;
        let palette_update = byte(data)? & 0x80 != 0;
        let palette = byte(data)?;
        let count = byte(data)?;
        Ok(Self { width, height, independent, palette_update, palette, count })
    }
}

fn take_segment<'a>(data: &mut &'a [u8]) -> Result<(u8, &'a [u8])> {
    let kind = byte(data)?;
    let len = usize::from(word(data)?);
    let body = data.split_off(..len).ok_or_else(|| invalid("short segment"))?;
    Ok((kind, body))
}

fn byte(data: &mut &[u8]) -> Result<u8> {
    data.split_off_first().copied().ok_or_else(|| invalid("truncated segment"))
}

fn word(data: &mut &[u8]) -> Result<u16> {
    Ok(u16::from_be_bytes([byte(data)?, byte(data)?]))
}

fn invalid(reason: &str) -> Error {
    Error::Decode(format!("PGS: {reason}"))
}
