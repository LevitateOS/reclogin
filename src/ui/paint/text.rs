//! Text: shaping with cosmic-text and drawing the glyphs into a pixmap. The
//! login screen's own text uses only the brand's fonts; text of an Agent Page
//! finds the characters they lack in the fonts of the system ([`fonts`]).

use std::collections::HashMap;
use std::path::Path;

use crate::brand::{Brand, Rgb};
use anyhow::{bail, Context, Result};
use cosmic_text::{
    Align, Attrs, Buffer, Color, Ellipsize, EllipsizeHeightLimit, Family, FeatureTag, FontFeatures,
    FontSystem, Metrics, Shaping, Style as FontStyle, SwashCache, SwashContent, Weight, Wrap,
};
use tiny_skia::Pixmap;

use super::colr;
use super::fonts::{self, SystemFonts};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Face {
    /// The brand's serif (name, user names, initials).
    Serif,
    /// The serif cut for large sizes (clock, greeting).
    SerifDisplay,
    Sans,
}

/// How a run of text looks. Sizes are in design units.
#[derive(Debug, Clone, Copy)]
pub struct Style {
    pub face: Face,
    pub size: f32,
    pub weight: u16,
    pub italic: bool,
    /// Letter spacing in em, as CSS `letter-spacing`.
    pub tracking: f32,
    pub color: Rgb,
    /// Line height as a multiple of the size; `None` is the font's own.
    pub line_height: Option<f32>,
    /// Figures of equal width.
    pub tabular: bool,
}

impl Style {
    pub fn new(face: Face, size: f32, color: Rgb) -> Style {
        Style {
            face,
            size,
            weight: 400,
            italic: false,
            tracking: 0.0,
            color,
            line_height: None,
            tabular: false,
        }
    }

    pub fn weight(mut self, weight: u16) -> Style {
        self.weight = weight;
        self
    }

    pub fn italic(mut self) -> Style {
        self.italic = true;
        self
    }

    pub fn tracking(mut self, em: f32) -> Style {
        self.tracking = em;
        self
    }

    pub fn line_height(mut self, multiple: f32) -> Style {
        self.line_height = Some(multiple);
        self
    }

    pub fn with_color(mut self, color: Rgb) -> Style {
        self.color = color;
        self
    }

    pub fn tabular(mut self) -> Style {
        self.tabular = true;
        self
    }
}

/// Shaped text, ready to draw. Sizes in device pixels.
pub struct Block {
    buffer: Buffer,
    pub width: f32,
    pub height: f32,
}

pub struct Text {
    system: FontSystem,
    cache: SwashCache,
    families: [String; 3],
    /// The font's own line height, as a multiple of the size.
    normal: [f32; 3],
    system_fonts: SystemFonts,
    /// Whether a brand family has a character.
    covers: HashMap<(usize, char), bool>,
    /// Drawn colour glyphs by font, glyph and size; `None`: not one.
    colored: HashMap<(fontdb::ID, u16, u32), Option<colr::Glyph>>,
}

/// A piece of an Agent Page's text.
#[derive(Debug, Clone)]
pub struct Span {
    pub text: String,
    pub style: Style,
    pub alpha: u8,
    pub underline: bool,
    /// The page's `lang`, for the shapes of shared characters.
    pub lang: Option<String>,
}

/// How a paragraph of an Agent Page runs.
#[derive(Debug, Clone, Copy)]
pub struct Flow {
    /// `None`: at the start.
    pub align: Option<Align>,
    pub wrap: bool,
    pub rtl: bool,
}

/// Marks that a paragraph runs one way, whatever its first letter is.
const LEFT_TO_RIGHT: char = '\u{200E}';
const RIGHT_TO_LEFT: char = '\u{200F}';

fn index(face: Face) -> usize {
    match face {
        Face::Serif => 0,
        Face::SerifDisplay => 1,
        Face::Sans => 2,
    }
}

fn attrs_of<'a>(
    style: &Style,
    families: &'a [String; 3],
    normal: [f32; 3],
    scale: f32,
) -> Attrs<'a> {
    let mut features = FontFeatures::new();
    if style.tabular {
        features.enable(FeatureTag::new(b"tnum"));
    }
    let Rgb(r, g, b) = style.color;
    let line = style.line_height.unwrap_or(normal[index(style.face)]) * style.size;
    Attrs::new()
        .family(Family::Name(&families[index(style.face)]))
        .weight(Weight(style.weight))
        .style(if style.italic {
            FontStyle::Italic
        } else {
            FontStyle::Normal
        })
        .letter_spacing(style.tracking)
        .color(Color::rgb(r, g, b))
        .font_features(features)
        .metrics(Metrics::new(style.size * scale, line * scale))
}

fn measured(buffer: Buffer) -> Block {
    let mut width: f32 = 0.0;
    let mut height: f32 = 0.0;
    for run in buffer.layout_runs() {
        width = width.max(run.line_w);
        height = height.max(run.line_top + run.line_height);
    }
    Block {
        buffer,
        width,
        height,
    }
}

/// Whether a character can change the direction of a line.
fn may_turn(c: char) -> bool {
    matches!(u32::from(c), 0x0590..=0x08FF | 0x200E..=0x200F | 0x202A..=0x202E | 0x2066..=0x2069 | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF | 0x10800..=0x10FFF | 0x1E800..=0x1EFFF)
}

impl Text {
    /// Load the brand's fonts, and only those.
    pub fn load(brand: &Brand) -> Result<Text> {
        let mut db = fontdb::Database::new();
        for name in &brand.fonts.files {
            let path = brand.font_path(name)?;
            let data =
                std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            db.load_font_data(data);
        }
        let families = [
            brand.fonts.serif.clone(),
            brand.fonts.serif_display.clone(),
            brand.fonts.sans.clone(),
        ];
        let mut normal = [1.2f32; 3];
        for (i, family) in families.iter().enumerate() {
            let face = db
                .faces()
                .find(|f| {
                    f.families.iter().any(|(name, _)| name == family)
                        && f.style == fontdb::Style::Normal
                })
                .or_else(|| {
                    db.faces()
                        .find(|f| f.families.iter().any(|(name, _)| name == family))
                });
            let Some(face) = face else {
                bail!("no font file of the brand has the family {family:?}");
            };
            let ratio = db.with_face_data(face.id, |data, index| {
                let face = ttf_parser::Face::parse(data, index).ok()?;
                let units = f32::from(face.units_per_em());
                let height = f32::from(face.ascender()) - f32::from(face.descender())
                    + f32::from(face.line_gap());
                Some(height / units)
            });
            if let Some(Some(ratio)) = ratio {
                normal[i] = ratio;
            }
        }
        let system = FontSystem::new_with_locale_and_db("en-US".into(), db);
        Ok(Text {
            system,
            cache: SwashCache::new(),
            families,
            normal,
            system_fonts: SystemFonts::new(Path::new(fonts::SYSTEM_FONTS)),
            covers: HashMap::new(),
            colored: HashMap::new(),
        })
    }

    /// Look for the system's fonts in another folder: to picture a page as
    /// another computer shows it.
    pub fn set_system_fonts(&mut self, dir: &Path) {
        self.system_fonts = SystemFonts::new(dir);
    }

    fn covered(&mut self, face: usize, c: char) -> bool {
        if c.is_ascii() {
            return true;
        }
        if let Some(known) = self.covers.get(&(face, c)) {
            return *known;
        }
        let family = &self.families[face];
        let db = self.system.db();
        let found = db
            .faces()
            .filter(|f| f.families.iter().any(|(name, _)| name == family))
            .any(|f| {
                db.with_face_data(f.id, |data, index| {
                    ttf_parser::Face::parse(data, index)
                        .ok()
                        .and_then(|f| f.glyph_index(c))
                        .is_some()
                })
                .unwrap_or(false)
            });
        if self.covers.len() > 4096 {
            self.covers.clear();
        }
        self.covers.insert((face, c), found);
        found
    }

    /// Cut a span where the font has to change; `None`: the brand's own.
    fn by_font(&mut self, span: &Span) -> Vec<(String, Option<String>)> {
        if span.text.is_ascii() {
            return vec![(span.text.clone(), None)];
        }
        let face = index(span.style.face);
        let shapes = fonts::han_shapes(span.lang.as_deref(), &span.text);
        let mut out: Vec<(String, Option<String>)> = Vec::new();
        let mut chars = span.text.chars().peekable();
        while let Some(c) = chars.next() {
            // Joiners, variation selectors, skin tones and marks stay with
            // the character before them.
            let joined = matches!(u32::from(c), 0x200B..=0x200F | 0x0300..=0x036F | 0x064B..=0x065F | 0xFE00..=0xFE0F | 0x1F3FB..=0x1F3FF | 0xE0020..=0xE007F);
            let after_joiner = out.last().is_some_and(|(t, _)| t.ends_with('\u{200D}'));
            if (joined || after_joiner) && !out.is_empty() {
                if let Some((text, _)) = out.last_mut() {
                    text.push(c);
                }
                continue;
            }
            let picture = fonts::is_emoji(c) || chars.peek() == Some(&'\u{FE0F}');
            let family = if joined || c.is_whitespace() || (!picture && self.covered(face, c)) {
                None
            } else {
                self.system_fonts.family(self.system.db_mut(), c, shapes)
            };
            match out.last_mut() {
                Some((text, last)) if *last == family => text.push(c),
                _ => out.push((c.to_string(), family)),
            }
        }
        out
    }

    /// Shape the text of an Agent Page in device pixels. Every glyph carries
    /// the number of its span.
    pub fn shape_spans(&mut self, spans: &[Span], width: Option<f32>, flow: Flow) -> Block {
        let first =
            spans
                .first()
                .map(|s| s.style)
                .unwrap_or(Style::new(Face::Sans, 16.0, Rgb(0, 0, 0)));
        // Say the direction only where the letters could say another one.
        let mark = if flow.rtl {
            Some(RIGHT_TO_LEFT)
        } else if spans.iter().all(|s| s.text.is_ascii()) {
            None
        } else {
            Some(LEFT_TO_RIGHT)
        };
        let mut pieces: Vec<(String, Option<String>, usize)> = Vec::new();
        for (i, span) in spans.iter().enumerate() {
            for (text, family) in self.by_font(span) {
                pieces.push((text, family, i));
            }
        }
        if let Some(mark) = mark
            .filter(|m| *m == RIGHT_TO_LEFT || spans.iter().any(|s| s.text.chars().any(may_turn)))
        {
            for (text, ..) in &mut pieces {
                *text = text.replace('\n', &format!("\n{mark}"));
            }
            pieces.insert(0, (mark.to_string(), None, 0));
        }
        let metrics = Metrics::new(first.size, self.line_height(&first));
        let mut buffer = Buffer::new(&mut self.system, metrics);
        let (families, normal) = (&self.families, self.normal);
        let attrs = |i: usize, family: Option<&'_ str>| {
            let span = &spans[i];
            let mut attrs = attrs_of(&span.style, families, normal, 1.0).metadata(i);
            let Rgb(r, g, b) = span.style.color;
            attrs = attrs.color(Color::rgba(r, g, b, span.alpha));
            match family {
                // Not every font has every weight and slant.
                Some(name) => (
                    name.to_string(),
                    attrs.weight(Weight(400)).style(FontStyle::Normal),
                ),
                None => (families[index(span.style.face)].clone(), attrs),
            }
        };
        let list: Vec<_> = pieces
            .iter()
            .map(|(text, family, i)| (text.as_str(), attrs(*i, family.as_deref())))
            .collect();
        let default = attrs_of(&first, families, normal, 1.0);
        {
            let mut b = buffer.borrow_with(&mut self.system);
            b.set_wrap(if width.is_some() && flow.wrap {
                Wrap::Word
            } else {
                Wrap::None
            });
            b.set_size(width, None);
            b.set_rich_text(
                list.iter().map(|(text, (family, attrs))| {
                    (*text, attrs.clone().family(Family::Name(family)))
                }),
                &default,
                Shaping::Advanced,
                flow.align,
            );
            b.shape_until_scroll(false);
        }
        measured(buffer)
    }

    /// Where the glyphs of the spans `wanted` picks are: x, y, width, height
    /// for each line.
    pub fn places(block: &Block, wanted: impl Fn(usize) -> bool) -> Vec<(f32, f32, f32, f32)> {
        let mut out = Vec::new();
        for run in block.buffer.layout_runs() {
            let (mut x0, mut x1) = (f32::INFINITY, f32::NEG_INFINITY);
            for glyph in run.glyphs.iter().filter(|g| wanted(g.metadata)) {
                x0 = x0.min(glyph.x);
                x1 = x1.max(glyph.x + glyph.w);
            }
            if x1 > x0 {
                out.push((x0, run.line_top, x1 - x0, run.line_height));
            }
        }
        out
    }

    /// The baseline of the first line, from the top.
    pub fn baseline(block: &Block) -> Option<f32> {
        block.buffer.layout_runs().next().map(|r| r.line_y)
    }

    /// Draw the lines under underlined spans.
    pub fn draw_underlines(
        pixmap: &mut Pixmap,
        block: &Block,
        spans: &[Span],
        x: f32,
        y: f32,
        clip: Option<(f32, f32, f32, f32)>,
    ) {
        for run in block.buffer.layout_runs() {
            for (i, span) in spans.iter().enumerate().filter(|(_, s)| s.underline) {
                let (mut x0, mut x1) = (f32::INFINITY, f32::NEG_INFINITY);
                for glyph in run.glyphs.iter().filter(|g| g.metadata == i) {
                    x0 = x0.min(glyph.x);
                    x1 = x1.max(glyph.x + glyph.w);
                }
                if x1 <= x0 {
                    continue;
                }
                let thick = (span.style.size / 16.0).round().max(1.0);
                let top = (y + run.line_y + span.style.size * 0.12).round();
                let (mut l, mut t, mut r, mut b) = (x + x0, top, x + x1, top + thick);
                if let Some((cx, cy, cw, ch)) = clip {
                    (l, t, r, b) = (l.max(cx), t.max(cy), r.min(cx + cw), b.min(cy + ch));
                }
                if let Some(rect) = (l < r && t < b)
                    .then(|| tiny_skia::Rect::from_ltrb(l, t, r, b))
                    .flatten()
                {
                    let Rgb(cr, cg, cb) = span.style.color;
                    let mut paint = tiny_skia::Paint::default();
                    paint.set_color_rgba8(cr, cg, cb, span.alpha);
                    pixmap.fill_rect(rect, &paint, tiny_skia::Transform::identity(), None);
                }
            }
        }
    }

    /// The line height of `style`, in design units.
    pub fn line_height(&self, style: &Style) -> f32 {
        style.line_height.unwrap_or(self.normal[index(style.face)]) * style.size
    }

    /// Shape `spans` at `scale` device pixels per design unit. With a
    /// `max_width` (device pixels) the text wraps at words, or, with
    /// `ellipsize`, is cut with an ellipsis on one line.
    pub fn shape(
        &mut self,
        spans: &[(&str, Style)],
        scale: f32,
        max_width: Option<f32>,
        ellipsize: bool,
    ) -> Block {
        let first =
            spans
                .first()
                .map(|(_, s)| *s)
                .unwrap_or(Style::new(Face::Sans, 16.0, Rgb(0, 0, 0)));
        let metrics = Metrics::new(first.size * scale, self.line_height(&first) * scale);
        let mut buffer = Buffer::new(&mut self.system, metrics);
        let (families, normal) = (&self.families, self.normal);
        let attrs = |style: &Style| attrs_of(style, families, normal, scale);
        {
            let mut b = buffer.borrow_with(&mut self.system);
            if ellipsize {
                b.set_wrap(Wrap::None);
                b.set_ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)));
            } else {
                b.set_wrap(if max_width.is_some() {
                    Wrap::Word
                } else {
                    Wrap::None
                });
            }
            b.set_size(max_width, None);
            let default = attrs(&first);
            b.set_rich_text(
                spans.iter().map(|(text, style)| (*text, attrs(style))),
                &default,
                Shaping::Advanced,
                None,
            );
            b.shape_until_scroll(false);
        }
        measured(buffer)
    }

    /// Draw `block` with its top left corner at `(x, y)` (device pixels),
    /// keeping inside `clip` (x0, y0, x1, y1) when given.
    pub fn draw(
        &mut self,
        pixmap: &mut Pixmap,
        block: &Block,
        x: f32,
        y: f32,
        clip: Option<(i32, i32, i32, i32)>,
    ) {
        let (pw, ph) = (pixmap.width() as i32, pixmap.height() as i32);
        let (cx0, cy0, cx1, cy1) = match clip {
            Some((x0, y0, x1, y1)) => (x0.max(0), y0.max(0), x1.min(pw), y1.min(ph)),
            None => (0, 0, pw, ph),
        };
        let data = pixmap.data_mut();
        for run in block.buffer.layout_runs() {
            for glyph in run.glyphs {
                let physical = glyph.physical((x, y + run.line_y), 1.0);
                let color = glyph.color_opt.unwrap_or(Color::rgb(255, 255, 255));
                if self.draw_colored(
                    data,
                    (pw, ph),
                    (cx0, cy0, cx1, cy1),
                    glyph,
                    (physical.x, physical.y),
                    color.a(),
                ) {
                    continue;
                }
                let Some(image) = self.cache.get_image(&mut self.system, physical.cache_key) else {
                    continue;
                };
                let left = physical.x + image.placement.left;
                let top = physical.y - image.placement.top;
                let (w, h) = (image.placement.width as i32, image.placement.height as i32);
                for row in 0..h {
                    let py = top + row;
                    if py < cy0 || py >= cy1 {
                        continue;
                    }
                    for col in 0..w {
                        let px = left + col;
                        if px < cx0 || px >= cx1 {
                            continue;
                        }
                        let i = (row * w + col) as usize;
                        let (src, cover) = match image.content {
                            SwashContent::Mask => {
                                ([color.r(), color.g(), color.b()], image.data[i])
                            }
                            SwashContent::Color => {
                                let j = i * 4;
                                (
                                    [image.data[j], image.data[j + 1], image.data[j + 2]],
                                    image.data[j + 3],
                                )
                            }
                            SwashContent::SubpixelMask => continue,
                        };
                        // The page's `opacity`; all of it on the host's own text.
                        let cover = match color.a() {
                            255 => cover,
                            alpha => (u32::from(cover) * u32::from(alpha) / 255) as u8,
                        };
                        if cover == 0 {
                            continue;
                        }
                        let a = u32::from(cover);
                        let inv = 255 - a;
                        let o = ((py * pw + px) * 4) as usize;
                        for c in 0..3 {
                            let x = u32::from(src[c]) * a + u32::from(data[o + c]) * inv;
                            data[o + c] = ((x + 1 + (x >> 8)) >> 8) as u8;
                        }
                        let xa = 255 * a + u32::from(data[o + 3]) * inv;
                        data[o + 3] = ((xa + 1 + (xa >> 8)) >> 8) as u8;
                    }
                }
            }
        }
    }

    /// Draw a glyph of a colour font; `false`: it is not one.
    fn draw_colored(
        &mut self,
        data: &mut [u8],
        (pw, _): (i32, i32),
        (cx0, cy0, cx1, cy1): (i32, i32, i32, i32),
        glyph: &cosmic_text::LayoutGlyph,
        (x, y): (i32, i32),
        alpha: u8,
    ) -> bool {
        // The brand's fonts have no colours.
        if !self.system_fonts.is_loaded(glyph.font_id) {
            return false;
        }
        let key = (glyph.font_id, glyph.glyph_id, glyph.font_size.to_bits());
        if self.colored.len() > 256 {
            self.colored.clear();
        }
        let db = self.system.db();
        let drawn = self.colored.entry(key).or_insert_with(|| {
            db.with_face_data(glyph.font_id, |bytes, index| {
                colr::draw(bytes, index, glyph.glyph_id, glyph.font_size)
            })
            .flatten()
        });
        let Some(drawn) = drawn else {
            return false;
        };
        let (w, h) = (drawn.pixmap.width() as i32, drawn.pixmap.height() as i32);
        let source = drawn.pixmap.data();
        let alpha = u32::from(alpha);
        for row in 0..h {
            let py = y + drawn.top + row;
            if py < cy0 || py >= cy1 {
                continue;
            }
            for col in 0..w {
                let px = x + drawn.left + col;
                if px < cx0 || px >= cx1 {
                    continue;
                }
                let i = ((row * w + col) * 4) as usize;
                let inv = 255 - u32::from(source[i + 3]) * alpha / 255;
                if inv == 255 {
                    continue;
                }
                let o = ((py * pw + px) * 4) as usize;
                for c in 0..4 {
                    let over = u32::from(source[i + c]) * alpha / 255;
                    data[o + c] = (over + u32::from(data[o + c]) * inv / 255).min(255) as u8;
                }
            }
        }
        true
    }
}
