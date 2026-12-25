use std::time::Duration;

use super::style::{Margins, Style, Styles, alignment, positive};
use super::{Fields, decode_block, drawing_scale, parse_events, tags};
use crate::demux::{Codec, Demuxer};
use crate::subtitle::extract::{resolve_durations, subtitle_stream};
use crate::subtitle::{SubtitleCue, SubtitleError, SubtitleFormat, SubtitleTrack, decode_text};
use crate::Result;

/// A contiguous piece of visible text with a single set of attributes.
#[derive(Debug, PartialEq)]
pub struct Run {
    pub text: String,
    pub style: Style,
}

/// One active event. All coordinates are relative to the script's presentation plane.
#[derive(Debug)]
pub struct Line<'a> {
    pub cue: &'a SubtitleCue,
    pub runs: &'a [Run],
    pub layer: u32,
    /// Script order or Matroska ReadOrder, used to break ties within a layer.
    pub read_order: u64,
    /// ASS numeric keypad alignment, from 1 (bottom left) to 9 (top right).
    pub alignment: u8,
    pub margins: Margins,
    /// Explicit `\pos` or interpolated `\move` anchor. For `None`, lay out
    /// the line using its alignment, margins and the measured text bounds.
    pub position: Option<(f64, f64)>,
    /// Multiply each run's text, outline and shadow alpha by this fade factor (0 to 1).
    pub opacity: f32,
}

/// Styled text for an ASS/SSA script or embedded Matroska track. This resolves
/// common overrides. The renderer handles font selection, shaping, wrapping and collisions.
/// Drawings, karaoke timing and animated style transforms are omitted.
///
/// ```
/// use alhazen_core::subtitle::ass::Track;
/// use std::time::Duration;
///
/// let track = Track::parse("[Events]\nDialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\an8\\b1}Hi");
/// let lines = track.active_at(Duration::from_secs(1));
/// assert_eq!(lines[0].alignment, 8);
/// assert!(lines[0].runs[0].style.bold);
/// ```
pub struct Track {
    text: SubtitleTrack,
    layouts: Vec<Layout>,
    resolution: Option<(u32, u32)>,
}

impl Track {
    /// Parse a sidecar with the same dialogue filtering and diagnostics as
    /// [`SubtitleTrack::from_ass`].
    pub fn parse(input: &str) -> Self {
        let styles = Styles::parse(input);
        let mut events = Vec::new();
        let skipped = parse_events(input, |cue, fields| {
            let layout = Layout::new(&styles, fields, &cue.text, events.len() as u64);
            events.push((cue, layout));
        });
        Self::build(styles, events, skipped)
    }

    pub fn parse_bytes(bytes: &[u8]) -> Self {
        Self::parse(&decode_text(bytes))
    }

    /// Read through EOF on a separate demuxer. Uses CodecPrivate for the
    /// script header. Missing or non-ASS IDs return `None` without reading packets.
    pub fn extract(reader: &mut dyn Demuxer, id: u32) -> Result<Option<Self>> {
        let Some(stream) = subtitle_stream(reader, id)? else { return Ok(None) };
        if stream.codec != Codec::Ass {
            return Ok(None);
        }
        let styles = Styles::parse(&decode_text(stream.extradata.as_deref().unwrap_or_default()));
        let mut starts = Vec::new();
        let mut events = Vec::new();
        while let Some(packet) = reader.next_packet_for(id)? {
            let start = packet.pts;
            starts.push(start);
            let end = start.saturating_add(packet.duration.unwrap_or_default());
            if packet.duration.is_some() && end == start {
                continue;
            }
            if let Some(event) = decode_block(&packet.data, |text, fields, order| {
                let order = order.parse().unwrap_or(events.len() as u64);
                let layout = Layout::new(&styles, fields, &text, order);
                (SubtitleCue { start, end, text }, layout)
            }) {
                events.push(event);
            }
        }
        resolve_durations(&mut events, starts, |event| &mut event.0);
        Ok(Some(Self::build(styles, events, Vec::new())))
    }

    fn build(styles: Styles, mut events: Vec<(SubtitleCue, Layout)>, skipped: Vec<SubtitleError>) -> Self {
        // Keep layout indices aligned with the immutable, start-sorted text timeline.
        events.sort_by_key(|(cue, _)| cue.start);
        let (cues, layouts) = events.into_iter().unzip();
        let text = SubtitleTrack::from_sorted(Some(SubtitleFormat::Ass), cues, skipped);
        Self { text, layouts, resolution: styles.resolution }
    }

    /// Script width and height if both PlayResX and PlayResY are present.
    pub fn resolution(&self) -> Option<(u32, u32)> {
        self.resolution
    }

    /// The underlying timeline, including skipped-line diagnostics.
    pub fn text(&self) -> &SubtitleTrack {
        &self.text
    }

    /// Back-to-front order by layer, then script order or Matroska ReadOrder.
    /// Queries borrow the precomputed text runs and never depend on a prior query.
    pub fn active_at(&self, position: Duration) -> Vec<Line<'_>> {
        let cues = self.text.cues();
        let mut lines: Vec<_> = self.text.index.active_indices(cues, position).map(|i| {
            let layout = &self.layouts[i];
            let cue = &cues[i];
            let elapsed = position - cue.start;
            let duration = cue.end - cue.start;
            Line {
                cue, runs: &layout.runs, layer: layout.layer, read_order: layout.order,
                alignment: layout.alignment, margins: layout.margins,
                position: layout.motion.map(|m| m.at(elapsed, duration)),
                opacity: layout.fade.map_or(1.0, |fade| fade.at(elapsed, duration)),
            }
        }).collect();
        lines.sort_by_key(|line| (line.layer, line.read_order));
        lines
    }
}

struct Layout {
    runs: Vec<Run>,
    order: u64,
    layer: u32,
    margins: Margins,
    alignment: u8,
    motion: Option<Motion>,
    fade: Option<Fade>,
}

impl Layout {
    fn new(styles: &Styles, fields: Fields<'_>, text: &str, order: u64) -> Self {
        let original = styles.get(fields.style);
        let margins = Margins {
            left: positive(fields.left).unwrap_or(original.margins.left),
            right: positive(fields.right).unwrap_or(original.margins.right),
            vertical: positive(fields.vertical).unwrap_or(original.margins.vertical),
        };
        let mut runs = Vec::new();
        let mut base = &original.text;
        let mut style = base.clone();
        let mut motion = None;
        let mut fade = None;
        let mut align = None;
        let mut drawing = false;
        let mut rest = text;
        // The shared normalizer has removed comments and expanded text escapes.
        while !rest.is_empty() {
            let block = rest.find(r"{\").and_then(|start| {
                rest[start..].find('}').map(|len| (start, start + len))
            });
            let visible = &rest[..block.map_or(rest.len(), |(start, _)| start)];
            if !drawing && !visible.is_empty() {
                runs.push(Run { text: visible.to_owned(), style: style.clone() });
            }
            let Some((start, end)) = block else { break };
            let body = &rest[start + 1..end];
            rest = &rest[end + 1..];
            for tag in tags(body) {
                if let Some(name) = tag.strip_prefix('r') {
                    base = if name.is_empty() { &original.text } else { &styles.get(name).text };
                    style = base.clone();
                    drawing = false;
                } else if let Some(n) = tag.strip_prefix("an") {
                    align = align.or_else(|| alignment(n, false));
                } else if let Some(n) = tag.strip_prefix('a').and_then(|n| alignment(n, true)) {
                    align = align.or(Some(n));
                } else if tag.starts_with("pos(") || tag.starts_with("move(") {
                    motion = motion.or_else(|| Motion::parse(tag));
                } else if tag.starts_with("fad(") || tag.starts_with("fade(") {
                    fade = fade.or_else(|| Fade::parse(tag));
                } else if let Some(scale) = drawing_scale(tag) {
                    drawing = scale != 0;
                } else {
                    style.apply(tag, base);
                }
            }
        }
        Self {
            runs, order, layer: fields.layer.parse().unwrap_or_default(), margins, motion, fade,
            alignment: align.or(original.alignment).unwrap_or(2),
        }
    }
}

#[derive(Clone, Copy)]
enum Fade {
    Simple(Duration, Duration),
    Complex([u8; 3], [Duration; 4]),
}

impl Fade {
    fn parse(tag: &str) -> Option<Self> {
        let (kind, args) = tag.strip_suffix(')')?.split_once('(')?;
        let mut args = args.split(',').map(str::trim);
        let millis = |s: &str| s.parse::<u64>().ok().map(Duration::from_millis);
        let fade = if kind == "fad" {
            Self::Simple(millis(args.next()?)?, millis(args.next()?)?)
        } else {
            let alpha = [args.next()?.parse().ok()?, args.next()?.parse().ok()?, args.next()?.parse().ok()?];
            let times = [millis(args.next()?)?, millis(args.next()?)?, millis(args.next()?)?, millis(args.next()?)?];
            if !times.is_sorted() {
                return None;
            }
            Self::Complex(alpha, times)
        };
        args.next().is_none().then_some(fade)
    }

    fn at(self, elapsed: Duration, duration: Duration) -> f32 {
        let ([a, b, c], [t1, t2, t3, t4]) = match self {
            Self::Simple(start, end) => ([255, 0, 255], [Duration::ZERO, start, duration.saturating_sub(end), duration]),
            Self::Complex(alpha, times) => (alpha, times),
        };
        let ramp = |x: u8, y: u8, start: Duration, end: Duration| {
            let t = (elapsed - start).as_secs_f32() / (end - start).as_secs_f32();
            f32::from(x) * (1.0 - t) + f32::from(y) * t
        };
        let alpha = if elapsed < t1 {
            f32::from(a)
        } else if elapsed < t2 {
            ramp(a, b, t1, t2)
        } else if elapsed < t3 {
            f32::from(b)
        } else if elapsed < t4 {
            ramp(b, c, t3, t4)
        } else {
            f32::from(c)
        };
        1.0 - alpha / 255.0
    }
}

#[derive(Clone, Copy)]
struct Motion {
    from: (i32, i32),
    to: (i32, i32),
    interval: Option<(Duration, Duration)>,
}

impl Motion {
    fn parse(tag: &str) -> Option<Self> {
        let (kind, args) = tag.strip_suffix(')')?.split_once('(')?;
        let mut args = args.split(',').map(str::trim);
        let from = (args.next()?.parse().ok()?, args.next()?.parse().ok()?);
        let mut to = from;
        let mut interval = None;
        if kind == "move" {
            to = (args.next()?.parse().ok()?, args.next()?.parse().ok()?);
            if let Some(first) = args.next() {
                let start = Duration::from_millis(first.parse().ok()?);
                let end = Duration::from_millis(args.next()?.parse().ok()?);
                if !start.is_zero() || !end.is_zero() {
                    if end <= start {
                        return None;
                    }
                    interval = Some((start, end));
                }
            }
        }
        if args.next().is_some() { return None }
        Some(Self { from, to, interval })
    }

    fn at(self, elapsed: Duration, duration: Duration) -> (f64, f64) {
        let (start, end) = self.interval.unwrap_or((Duration::ZERO, duration));
        let t = (elapsed.clamp(start, end) - start).as_secs_f64() / (end - start).as_secs_f64();
        let lerp = |a: i32, b: i32| f64::from(a) * (1.0 - t) + f64::from(b) * t;
        (lerp(self.from.0, self.to.0), lerp(self.from.1, self.to.1))
    }
}
