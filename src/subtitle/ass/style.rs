use std::collections::HashMap;
use std::sync::Arc;

/// Distances in script coordinates. A zero event margin inherits the style margin.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Margins {
    pub left: u32,
    pub right: u32,
    pub vertical: u32,
}

/// Text attributes in script coordinates. Colors are straight RGBA (255 is opaque).
/// Font names are untrusted labels. The application chooses available fonts.
#[derive(Clone, Debug, PartialEq)]
pub struct Style {
    pub font: Option<Arc<str>>,
    pub size: Option<f32>,
    pub color: [u8; 4],
    pub outline_color: [u8; 4],
    pub shadow_color: [u8; 4],
    pub outline: f32,
    pub shadow: f32,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikeout: bool,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            font: None, size: None, color: [255; 4],
            outline_color: [0, 0, 0, 255], shadow_color: [0, 0, 0, 255],
            outline: 0.0, shadow: 0.0,
            bold: false, italic: false, underline: false, strikeout: false,
        }
    }
}

#[derive(Default)]
pub(super) struct Definition {
    pub text: Style,
    pub alignment: Option<u8>,
    pub margins: Margins,
}

#[derive(Default)]
pub(super) struct Styles {
    pub resolution: Option<(u32, u32)>,
    named: HashMap<String, Definition>,
    fallback: Definition,
}

const ASS: &str = "Name,Fontname,Fontsize,PrimaryColour,SecondaryColour,OutlineColour,BackColour,Bold,Italic,\
    Underline,StrikeOut,ScaleX,ScaleY,Spacing,Angle,BorderStyle,Outline,Shadow,Alignment,MarginL,MarginR,MarginV,Encoding";
const SSA: &str = "Name,Fontname,Fontsize,PrimaryColour,SecondaryColour,TertiaryColour,BackColour,Bold,Italic,\
    BorderStyle,Outline,Shadow,Alignment,MarginL,MarginR,MarginV,AlphaLevel,Encoding";

impl Styles {
    pub fn parse(input: &str) -> Self {
        let mut styles = Self::default();
        let (mut width, mut height) = (None, None);
        let mut section = String::new();
        let mut format = ASS;
        for line in input.trim_start_matches('\u{feff}').split(['\r', '\n']).map(str::trim) {
            if line.starts_with('[') && line.ends_with(']') {
                section = line.to_ascii_lowercase();
                format = if section == "[v4 styles]" { SSA } else { ASS };
                continue;
            }
            let Some((key, value)) = line.split_once(':') else { continue };
            let value = value.trim();
            match section.as_str() {
                "[script info]" => {
                    if key.trim().eq_ignore_ascii_case("PlayResX") {
                        width = positive(value);
                    } else if key.trim().eq_ignore_ascii_case("PlayResY") {
                        height = positive(value);
                    }
                }
                "[v4+ styles]" | "[v4 styles]" => {
                    if key.trim().eq_ignore_ascii_case("Format") {
                        format = value;
                    } else if key.trim().eq_ignore_ascii_case("Style") {
                        styles.insert(format, value, section == "[v4 styles]");
                    }
                }
                _ => {}
            }
        }
        styles.resolution = width.zip(height);
        styles
    }

    pub fn get(&self, name: &str) -> &Definition {
        self.named.get(name).or_else(|| self.named.get("Default")).unwrap_or(&self.fallback)
    }

    fn insert(&mut self, format: &str, row: &str, ssa: bool) {
        let mut name = "";
        let mut def = Definition::default();
        let style = &mut def.text;
        for (field, value) in format.split(',').zip(row.split(',').map(str::trim)) {
            match field.trim().to_ascii_lowercase().as_str() {
                "name" => name = value,
                "fontname" if !value.is_empty() => style.font = Some(value.into()),
                "fontsize" => style.size = number(value).filter(|&v| v > 0.0),
                "primarycolour" => set_color(&mut style.color, value, true),
                "outlinecolour" => set_color(&mut style.outline_color, value, true),
                "backcolour" => set_color(&mut style.shadow_color, value, true),
                "outline" => style.outline = number(value).unwrap_or_default(),
                "shadow" => style.shadow = number(value).unwrap_or_default(),
                "bold" => style.bold = flag(value).unwrap_or(false),
                "italic" => style.italic = flag(value).unwrap_or(false),
                "underline" => style.underline = flag(value).unwrap_or(false),
                "strikeout" => style.strikeout = flag(value).unwrap_or(false),
                "alignment" => def.alignment = alignment(value, ssa),
                "marginl" => def.margins.left = positive(value).unwrap_or_default(),
                "marginr" => def.margins.right = positive(value).unwrap_or_default(),
                "marginv" => def.margins.vertical = positive(value).unwrap_or_default(),
                _ => {}
            }
        }
        if !name.is_empty() {
            self.named.insert(name.to_owned(), def);
        }
    }
}

pub(super) fn positive(s: &str) -> Option<u32> {
    s.parse().ok().filter(|&n| n != 0)
}

pub(super) fn alignment(s: &str, ssa: bool) -> Option<u8> {
    let n = s.parse::<u8>().ok()?;
    match (ssa, n) {
        (false, 1..=9) | (true, 1..=3) => Some(n),
        (true, 5..=7) => Some(n + 2),
        (true, 9..=11) => Some(n - 5),
        _ => None,
    }
}

fn number(value: &str) -> Option<f32> {
    value.parse::<f32>().ok().filter(|v| v.is_finite() && *v >= 0.0)
}

fn flag(value: &str) -> Option<bool> {
    value.parse::<i32>().ok().map(|n| n != 0)
}

fn color_number(value: &str) -> Option<u32> {
    match value.strip_prefix("&H").or_else(|| value.strip_prefix("&h")) {
        Some(hex) => u32::from_str_radix(hex.trim_end_matches('&'), 16).ok(),
        None => value.parse::<u32>().or_else(|_| value.parse::<i32>().map(|n| n as u32)).ok(),
    }
}

fn set_color(color: &mut [u8; 4], value: &str, with_alpha: bool) {
    if let Some(n) = color_number(value) {
        let [r, g, b, a] = n.to_le_bytes();
        *color = [r, g, b, if with_alpha { 255 - a } else { color[3] }];
    }
}

impl Style {
    pub(super) fn apply(&mut self, tag: &str, base: &Style) {
        for (key, color, original) in [
            ("1c", &mut self.color, base.color),
            ("3c", &mut self.outline_color, base.outline_color),
            ("4c", &mut self.shadow_color, base.shadow_color),
        ] {
            let value = tag.strip_prefix(key).or_else(|| if key == "1c" { tag.strip_prefix('c') } else { None });
            if let Some(value) = value {
                if value.is_empty() {
                    color[..3].copy_from_slice(&original[..3]);
                } else {
                    set_color(color, value, false);
                }
                return;
            }
        }
        for (key, color, original) in [
            ("1a", &mut self.color, base.color),
            ("3a", &mut self.outline_color, base.outline_color),
            ("4a", &mut self.shadow_color, base.shadow_color),
        ] {
            if let Some(value) = tag.strip_prefix(key).or_else(|| tag.strip_prefix("alpha")) {
                if value.is_empty() {
                    color[3] = original[3];
                } else if let Some(a) = color_number(value).and_then(|n| u8::try_from(n).ok()) {
                    color[3] = 255 - a;
                }
            }
        }
        if let Some(name) = tag.strip_prefix("fn") {
            self.font = if name.is_empty() { base.font.clone() } else { Some(name.into()) };
        } else if let Some(size) = tag.strip_prefix("fs") {
            if size.is_empty() {
                self.size = base.size;
            } else if let Some(n) = number(size).filter(|&v| v > 0.0) {
                self.size = Some(n);
            }
        } else if let Some(value) = tag.strip_prefix("bord") {
            self.outline = number(value).unwrap_or(self.outline);
        } else if let Some(value) = tag.strip_prefix("shad") {
            self.shadow = number(value).unwrap_or(self.shadow);
        } else {
            for (key, field, original) in [
                ('b', &mut self.bold, base.bold), ('i', &mut self.italic, base.italic),
                ('u', &mut self.underline, base.underline), ('s', &mut self.strikeout, base.strikeout),
            ] {
                if let Some(value) = tag.strip_prefix(key) {
                    *field = if value.is_empty() { original } else { flag(value).unwrap_or(*field) };
                }
            }
        }
    }
}
