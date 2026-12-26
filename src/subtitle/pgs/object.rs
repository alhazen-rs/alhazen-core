//! Object definition segments carry a palette-indexed image, sometimes in fragments.

use std::collections::HashMap;

use super::{MAX_PIXELS, byte, invalid, word};
use crate::Result;

#[derive(Default)]
pub(super) struct Objects {
    images: HashMap<u16, Image>,
    partial: Option<Partial>,
    pixels: usize,
}

pub(super) struct Image {
    pub width: u16,
    pub height: u16,
    pub indices: Vec<u8>,
}

struct Partial {
    id: u16,
    version: u8,
    width: u16,
    height: u16,
    expected: usize,
    data: Vec<u8>,
}

impl Objects {
    pub fn get(&self, id: u16) -> Result<&Image> {
        self.images.get(&id).ok_or_else(|| invalid("missing object"))
    }

    pub fn incomplete(&self) -> bool {
        self.partial.is_some()
    }

    pub fn push(&mut self, mut data: &[u8]) -> Result<()> {
        let id = word(&mut data)?;
        let version = byte(&mut data)?;
        let flags = byte(&mut data)?;
        if flags & 0x80 != 0 {
            if self.incomplete() {
                return Err(invalid("unfinished object"));
            }
            let length = (usize::from(byte(&mut data)?) << 16) | usize::from(word(&mut data)?);
            let expected = length.checked_sub(4).ok_or_else(|| invalid("short object header"))?;
            let width = word(&mut data)?;
            let height = word(&mut data)?;
            if let Some(old) = self.images.remove(&id) {
                self.pixels -= old.indices.len();
            }
            let size = usize::from(width) * usize::from(height);
            if size == 0 || size > MAX_PIXELS - self.pixels || self.images.len() >= 64 {
                return Err(invalid("object buffer limit"));
            }
            self.partial = Some(Partial { id, version, width, height, expected, data: Vec::new() });
        }
        let mut part = self.partial.take().ok_or_else(|| invalid("orphan object fragment"))?;
        if (id, version) != (part.id, part.version) || data.len() > part.expected - part.data.len() {
            return Err(invalid("invalid object fragment"));
        }
        part.data.extend_from_slice(data);
        if flags & 0x40 == 0 {
            self.partial = Some(part);
        } else {
            if part.data.len() != part.expected {
                return Err(invalid("incomplete object"));
            }
            let indices = decode(&part.data, part.width, part.height)?;
            self.pixels += indices.len();
            self.images.insert(id, Image { width: part.width, height: part.height, indices });
        }
        Ok(())
    }
}

fn decode(mut data: &[u8], width: u16, height: u16) -> Result<Vec<u8>> {
    let width = usize::from(width);
    let mut pixels = Vec::with_capacity(width * usize::from(height));
    for row in 1..=usize::from(height) {
        let end = row * width;
        while pixels.len() < end {
            let index = byte(&mut data)?;
            if index != 0 {
                pixels.push(index);
                continue;
            }
            // Zero introduces a run. The high bits select an explicit
            // palette index and a 14-bit length respectively.
            let control = byte(&mut data)?;
            let mut count = usize::from(control & 0x3f);
            if control & 0x40 != 0 {
                count = (count << 8) | usize::from(byte(&mut data)?);
            }
            if count == 0 || count > end - pixels.len() {
                return Err(invalid("invalid run length"));
            }
            let index = if control & 0x80 != 0 { byte(&mut data)? } else { 0 };
            pixels.resize(pixels.len() + count, index);
        }
        if row != usize::from(height) || !data.is_empty() {
            data = data.strip_prefix(&[0, 0]).ok_or_else(|| invalid("missing end of line"))?;
        }
    }
    if !data.is_empty() {
        return Err(invalid("trailing object data"));
    }
    Ok(pixels)
}
