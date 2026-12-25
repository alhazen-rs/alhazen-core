use std::io::BufRead;
use std::time::Duration;

use super::{Decoder, Display, PCS, invalid};
use crate::Result;

/// Streaming reader for Blu-ray `.sup` files. Wrap a file in [`std::io::BufReader`]
/// or pass a byte slice. Stops after the first error.
///
/// ```
/// use alhazen_core::subtitle::pgs::SupReader;
/// # fn read(bytes: &[u8]) -> alhazen_core::Result<()> {
/// for display in SupReader::new(bytes) {
///     let display = display?;
///     // Schedule replacement (or clear) at display.start.
/// }
/// # Ok(()) }
/// ```
pub struct SupReader<R> {
    reader: R,
    decoder: Decoder,
    data: Vec<u8>,
    ticks: u64,
    done: bool,
}

impl<R: BufRead> SupReader<R> {
    pub fn new(reader: R) -> Self {
        Self { reader, decoder: Decoder::default(), data: Vec::new(), ticks: 0, done: false }
    }

    fn read_display(&mut self) -> Result<Option<Display>> {
        while !self.reader.fill_buf()?.is_empty() {
            // PG, 32-bit PTS and DTS (90 kHz), segment type and length.
            let mut header = [0; 13];
            self.reader.read_exact(&mut header)?;
            if &header[..2] != b"PG" {
                return Err(invalid("invalid SUP signature"));
            }
            let kind = header[10];
            let len = u16::from_be_bytes([header[11], header[12]]);
            self.data.resize(usize::from(len), 0);
            self.reader.read_exact(&mut self.data)?;
            // Only unwrap composition timestamps. Object decoding may
            // precede the presentation time in the preceding PCS.
            let mut start = Duration::ZERO;
            if kind == PCS {
                let raw = u32::from_be_bytes([header[2], header[3], header[4], header[5]]);
                let previous = self.ticks as u32;
                let mut base = self.ticks - u64::from(previous);
                if previous.saturating_sub(raw) > 1 << 31 {
                    base += 1 << 32;
                }
                self.ticks = base + u64::from(raw);
                start = Duration::new(self.ticks / 90_000, ((self.ticks % 90_000) * 1_000_000_000 / 90_000) as u32);
            }
            if let Some(display) = self.decoder.segment(kind, &self.data, start, None)? {
                return Ok(Some(display));
            }
        }
        std::mem::take(&mut self.decoder).finish()?;
        Ok(None)
    }
}

impl<R: BufRead> Iterator for SupReader<R> {
    type Item = Result<Display>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.read_display() {
            Ok(Some(display)) => Some(Ok(display)),
            result => {
                self.done = true;
                result.transpose()
            }
        }
    }
}
