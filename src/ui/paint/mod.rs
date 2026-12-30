//! Drawing on the processor: the brand's look loaded once, and a painter
//! that draws in design units (1920×1080) scaled as a whole to the screen.

pub mod colr;
pub mod fonts;
pub mod icons;
pub mod svgpath;
pub mod text;

use crate::brand::{Brand, Palette, Rgb};
use anyhow::{Context, Result};
use tiny_skia::{
    FillRule, FilterQuality, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, PixmapPaint,
    Rect, Stroke, StrokeDash, Transform,
};

use super::screens::Target;
use crate::log;
use icons::{Icon, Shape};
use text::{Block, Style, Text};

const WHO: &str = "reclogin-ui";

/// The design's size; everything is laid out in these units.
pub const DESIGN_W: f32 = 1920.0;
pub const DESIGN_H: f32 = 1080.0;

/// The brand, loaded: palette, mark, background art and fonts.
pub struct Look {
    pub brand: Brand,
    /// The one background picture of this run; `None`: the plain palette
    /// colour (no picture listed, or none could be read).
    art: Option<Pixmap>,
    mark: Vec<(Path, Option<f32>, FillRule)>,
    pub text: Text,
    /// The background cached at up to four recent screen sizes (avoids
    /// re-scaling on every frame when multiple monitors differ in size).
    backgrounds: Vec<Pixmap>,
    /// Cached parsed SVG paths for line icons (keyed by static path slice pointer).
    icon_paths: std::cell::RefCell<std::collections::HashMap<usize, Option<Path>>>,
}

impl Look {
    /// `first` is the index in `brand.backgrounds` tried first (see
    /// [`random_index`]); an unreadable picture passes on to the next one,
    /// and when none can be read the background is the palette colour. The
    /// picture is chosen here, once, so every screen and every redraw of
    /// this run shows the same one.
    pub fn load(brand: Brand, first: usize) -> Result<Look> {
        let art = load_art(&brand, first);
        let mut mark = Vec::new();
        for (i, path) in brand.mark.paths.iter().enumerate() {
            let parsed = svgpath::parse(&path.d)
                .with_context(|| format!("the mark's path {} is not SVG path data", i + 1))?;
            let rule = if path.even_odd {
                FillRule::EvenOdd
            } else {
                FillRule::Winding
            };
            if path.fill {
                mark.push((parsed.clone(), None, rule));
            }
            if let Some(width) = path.stroke_width {
                mark.push((parsed, Some(width), rule));
            }
        }
        let text = Text::load(&brand)?;
        Ok(Look {
            brand,
            art,
            mark,
            text,
            backgrounds: Vec::new(),
            icon_paths: std::cell::RefCell::new(std::collections::HashMap::new()),
        })
    }

    /// Start a frame of the size of `target`: the background art covering
    /// the whole screen, and a painter for the design area, scaled as a
    /// whole and centred.
    pub fn begin<'a>(&'a mut self, target: &'a mut Pixmap) -> Painter<'a> {
        let (w, h) = (target.width(), target.height());
        let pos = self
            .backgrounds
            .iter()
            .position(|b| b.width() == w && b.height() == h);
        let index = match pos {
            Some(i) => i,
            None => {
                if self.backgrounds.len() >= 4 {
                    self.backgrounds.remove(0);
                }
                self.backgrounds.push(cover(
                    self.art.as_ref(),
                    w,
                    h,
                    self.brand.palette.surface_sunken,
                ));
                self.backgrounds.len() - 1
            }
        };
        target
            .data_mut()
            .copy_from_slice(self.backgrounds[index].data());
        let scale = (w as f32 / DESIGN_W).min(h as f32 / DESIGN_H);
        let ox = (w as f32 - DESIGN_W * scale) / 2.0;
        let oy = (h as f32 - DESIGN_H * scale) / 2.0;
        Painter {
            pixmap: target,
            look: self,
            scale,
            ox,
            oy,
            hits: Vec::new(),
            palette_override: None,
            radius: 0.0,
        }
    }

    /// Begin painting in design units on top of existing pixels (without
    /// clearing or drawing the brand background), using an Agent Page's
    /// resolved palette and corner radius.
    pub fn begin_overlay<'a>(
        &'a mut self,
        target: &'a mut Pixmap,
        palette: Palette,
        radius: f32,
    ) -> Painter<'a> {
        let (w, h) = (target.width(), target.height());
        let scale = (w as f32 / DESIGN_W).min(h as f32 / DESIGN_H);
        let ox = (w as f32 - DESIGN_W * scale) / 2.0;
        let oy = (h as f32 - DESIGN_H * scale) / 2.0;
        Painter {
            pixmap: target,
            look: self,
            scale,
            ox,
            oy,
            hits: Vec::new(),
            palette_override: Some(palette),
            radius: radius.clamp(0.0, 24.0),
        }
    }

    /// Begin painting in raw device-pixel coordinates (`scale = 1.0`, offset `(0, 0)`),
    /// without clearing or drawing the brand background (used by Agent Pages).
    pub fn begin_raw<'a>(&'a mut self, target: &'a mut Pixmap) -> Painter<'a> {
        Painter {
            pixmap: target,
            look: self,
            scale: 1.0,
            ox: 0.0,
            oy: 0.0,
            hits: Vec::new(),
            palette_override: None,
            radius: 0.0,
        }
    }
}

/// An index below `len` (0 when `len` is 0) from the kernel's random
/// source (`getrandom`, which the greeter's lock-down leaves open); the
/// clock and the process id stand in if the call fails, since the choice of
/// a picture needs no secrecy.
pub fn random_index(len: usize) -> usize {
    if len <= 1 {
        return 0;
    }
    let mut bytes = [0u8; 8];
    let got = unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), bytes.len(), 0) };
    let value = if got == bytes.len() as isize {
        u64::from_le_bytes(bytes)
    } else {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        nanos ^ (u64::from(std::process::id()) << 32)
    };
    (value % len as u64) as usize
}

/// The picture to show: the listed one at `first`, else the next ones in
/// order (wrapping round), else none.
fn load_art(brand: &Brand, first: usize) -> Option<Pixmap> {
    let count = brand.backgrounds.len();
    for step in 0..count {
        let name = &brand.backgrounds[(first + step) % count];
        let Some(path) = brand.background_path(name) else {
            log(
                WHO,
                format_args!("background {name:?} is not a plain file name, passed over"),
            );
            continue;
        };
        let result = std::fs::read(&path)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| Pixmap::decode_png(&bytes).map_err(anyhow::Error::from));
        match result {
            Ok(art) => {
                log(WHO, format_args!("background {name}"));
                return Some(art);
            }
            Err(e) => log(
                WHO,
                format_args!("background {} unusable, passed over: {e:#}", path.display()),
            ),
        }
    }
    None
}

/// The art scaled to cover `w`×`h` (cut, never stretched), over `fill`; just
/// `fill` without art.
fn cover(art: Option<&Pixmap>, w: u32, h: u32, fill: Rgb) -> Pixmap {
    let mut out = Pixmap::new(w.max(1), h.max(1)).expect("pixmap size");
    out.fill(tiny_skia::Color::from_rgba8(fill.0, fill.1, fill.2, 255));
    let Some(art) = art else {
        return out;
    };
    if art.width() == out.width() && art.height() == out.height() {
        out.data_mut().copy_from_slice(art.data());
        return out;
    }
    let scale = (w as f32 / art.width() as f32).max(h as f32 / art.height() as f32);
    let dx = (w as f32 - art.width() as f32 * scale) / 2.0;
    let dy = (h as f32 - art.height() as f32 * scale) / 2.0;
    let paint = PixmapPaint {
        quality: FilterQuality::Bilinear,
        ..Default::default()
    };
    out.draw_pixmap(
        0,
        0,
        art.as_ref(),
        &paint,
        Transform::from_scale(scale, scale).post_translate(dx, dy),
        None,
    );
    out
}

fn paint(color: Rgb) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color_rgba8(color.0, color.1, color.2, 255);
    p.anti_alias = true;
    p
}

fn rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    if r <= 0.5 {
        return Rect::from_xywh(x, y, w, h).map(PathBuilder::from_rect);
    }
    let r = r.min(w / 2.0).min(h / 2.0);
    let k = 0.552_284_8 * r;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

/// A rectangle in device pixels, for pointer hits.
#[derive(Debug, Clone, Copy)]
pub struct Area {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl Area {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x0 && x < self.x1 && y >= self.y0 && y < self.y1
    }
}

/// Text laid out, with its size in design units.
pub struct Laid {
    block: Block,
    pub width: f32,
    pub height: f32,
}

/// Device pixels for each `px` of an Agent Page: 1 up to 1920×1080, then
/// growing with the screen as the built-in screens do.
pub fn zoom(w: f32, h: f32) -> f32 {
    (w / DESIGN_W).min(h / DESIGN_H).max(1.0)
}

/// Draws in design units. Collects the areas a pointer may hit.
pub struct Painter<'a> {
    pixmap: &'a mut Pixmap,
    look: &'a mut Look,
    scale: f32,
    ox: f32,
    oy: f32,
    hits: Vec<(Area, Target)>,
    palette_override: Option<Palette>,
    radius: f32,
}

impl Painter<'_> {
    pub fn palette(&self) -> Palette {
        self.palette_override.unwrap_or(self.look.brand.palette)
    }

    pub fn radius(&self) -> f32 {
        self.radius
    }

    pub fn brand(&self) -> &Brand {
        &self.look.brand
    }

    fn dx(&self, x: f32) -> f32 {
        self.ox + x * self.scale
    }

    fn dy(&self, y: f32) -> f32 {
        self.oy + y * self.scale
    }

    /// A line's thickness in device pixels: never thinner than one pixel.
    fn hairline(&self, width: f32) -> f32 {
        (width * self.scale).round().max(1.0)
    }

    /// Mark an area (design units) as what a pointer there hits.
    pub fn hit(&mut self, x: f32, y: f32, w: f32, h: f32, target: Target) {
        let area = Area {
            x0: self.dx(x),
            y0: self.dy(y),
            x1: self.dx(x + w),
            y1: self.dy(y + h),
        };
        self.hits.push((area, target));
    }

    pub fn into_hits(self) -> Vec<(Area, Target)> {
        self.hits
    }

    /// Access the underlying `Pixmap` mutably (used by the Agent Page renderer).
    pub fn pixmap_mut(&mut self) -> &mut Pixmap {
        self.pixmap
    }

    /// Access the underlying `Look` (fonts, brand, caches) mutably.
    pub fn look_mut(&mut self) -> &mut Look {
        self.look
    }

    /// From here on, draw in units of `scale` device pixels.
    pub fn set_scale(&mut self, scale: f32) {
        self.scale = scale;
    }

    /// The uniform scale (device pixels per design unit).
    pub fn scale(&self) -> f32 {
        self.scale
    }

    /// The horizontal offset of design coordinate 0 in device pixels.
    pub fn offset(&self) -> (f32, f32) {
        (self.ox, self.oy)
    }

    /// Transform a design-unit rectangle to device pixels.
    pub fn to_device_rect(&self, x: f32, y: f32, w: f32, h: f32) -> (f32, f32, f32, f32) {
        (self.dx(x), self.dy(y), w * self.scale, h * self.scale)
    }

    /// Push a hit area already in device pixel coordinates.
    pub fn hit_raw(&mut self, x: f32, y: f32, w: f32, h: f32, target: Target) {
        self.hits.push((
            Area {
                x0: x,
                y0: y,
                x1: x + w,
                y1: y + h,
            },
            target,
        ));
    }

    /// Draw a solid filled rectangle with RGBA alpha (0..=255) in design units.
    pub fn fill_rect_rgba(&mut self, x: f32, y: f32, w: f32, h: f32, color: Rgb, alpha: u8) {
        let (x0, y0) = (self.dx(x).round(), self.dy(y).round());
        let (x1, y1) = (self.dx(x + w).round(), self.dy(y + h).round());
        if let Some(rect) = Rect::from_ltrb(x0, y0, x1.max(x0 + 1.0), y1.max(y0 + 1.0)) {
            let mut p = Paint::default();
            p.set_color_rgba8(color.0, color.1, color.2, alpha);
            p.anti_alias = true;
            self.pixmap.fill_rect(rect, &p, Transform::identity(), None);
        }
    }

    /// Access `art` background pixmap if loaded.
    pub fn background_art(&self) -> Option<&Pixmap> {
        self.look.art.as_ref()
    }

    pub fn fill_rect(&mut self, x: f32, y: f32, w: f32, h: f32, color: Rgb) {
        let (x0, y0) = (self.dx(x).round(), self.dy(y).round());
        let (x1, y1) = (self.dx(x + w).round(), self.dy(y + h).round());
        if let Some(rect) = Rect::from_ltrb(x0, y0, x1.max(x0 + 1.0), y1.max(y0 + 1.0)) {
            self.pixmap
                .fill_rect(rect, &paint(color), Transform::identity(), None);
        }
    }

    /// Filled box in design units honoring [`Painter::radius`] (used by fields,
    /// buttons, and OSK key caps so `--reclogin-radius` carries across overlays).
    pub fn fill_box(&mut self, x: f32, y: f32, w: f32, h: f32, color: Rgb) {
        let r = self.radius * self.scale;
        if r <= 0.5 {
            self.fill_rect(x, y, w, h, color);
            return;
        }
        let (dx, dy, dw, dh) = (self.dx(x), self.dy(y), w * self.scale, h * self.scale);
        if let Some(path) = rounded_rect(dx, dy, dw, dh, r) {
            self.pixmap.fill_path(
                &path,
                &paint(color),
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }

    /// Stroked box in design units honoring [`Painter::radius`].
    pub fn border_box(&mut self, x: f32, y: f32, w: f32, h: f32, width: f32, color: Rgb) {
        let r = self.radius * self.scale;
        if r <= 0.5 {
            self.border(x, y, w, h, width, color);
            return;
        }
        let t = self.hairline(width);
        let half = t / 2.0;
        let (dx, dy, dw, dh) = (self.dx(x), self.dy(y), w * self.scale, h * self.scale);
        if let Some(path) = rounded_rect(
            dx + half,
            dy + half,
            (dw - t).max(0.0),
            (dh - t).max(0.0),
            (r - half).max(0.0),
        ) {
            let stroke = Stroke {
                width: t,
                ..Default::default()
            };
            self.pixmap
                .stroke_path(&path, &paint(color), &stroke, Transform::identity(), None);
        }
    }

    /// A horizontal rule of `width` design units' thickness, its top at `y`.
    pub fn rule_h(&mut self, x: f32, y: f32, w: f32, width: f32, color: Rgb) {
        let t = self.hairline(width);
        let (x0, x1, y0) = (
            self.dx(x).round(),
            self.dx(x + w).round(),
            self.dy(y).round(),
        );
        if let Some(rect) = Rect::from_ltrb(x0, y0, x1, y0 + t) {
            self.pixmap
                .fill_rect(rect, &paint(color), Transform::identity(), None);
        }
    }

    /// A vertical rule, its left at `x`.
    pub fn rule_v(&mut self, x: f32, y: f32, h: f32, width: f32, color: Rgb) {
        let t = self.hairline(width);
        let (x0, y0, y1) = (
            self.dx(x).round(),
            self.dy(y).round(),
            self.dy(y + h).round(),
        );
        if let Some(rect) = Rect::from_ltrb(x0, y0, x0 + t, y1) {
            self.pixmap
                .fill_rect(rect, &paint(color), Transform::identity(), None);
        }
    }

    /// A border inside the box, as CSS `box-sizing: border-box`.
    pub fn border(&mut self, x: f32, y: f32, w: f32, h: f32, width: f32, color: Rgb) {
        let t = self.hairline(width);
        let (x0, y0) = (self.dx(x).round(), self.dy(y).round());
        let (x1, y1) = (self.dx(x + w).round(), self.dy(y + h).round());
        let p = paint(color);
        for rect in [
            Rect::from_ltrb(x0, y0, x1, y0 + t),
            Rect::from_ltrb(x0, y1 - t, x1, y1),
            Rect::from_ltrb(x0, y0 + t, x0 + t, y1 - t),
            Rect::from_ltrb(x1 - t, y0 + t, x1, y1 - t),
        ]
        .into_iter()
        .flatten()
        {
            self.pixmap.fill_rect(rect, &p, Transform::identity(), None);
        }
    }

    /// A dashed one-unit border inside the box (CSS `1px dashed`: dashes
    /// three times the width).
    pub fn dashed_border(&mut self, x: f32, y: f32, w: f32, h: f32, color: Rgb) {
        let t = self.hairline(1.0);
        let half = t / 2.0;
        let (x0, y0) = (self.dx(x).round() + half, self.dy(y).round() + half);
        let (x1, y1) = (self.dx(x + w).round() - half, self.dy(y + h).round() - half);
        let Some(rect) = Rect::from_ltrb(x0, y0, x1, y1) else {
            return;
        };
        let path = PathBuilder::from_rect(rect);
        let mut stroke = Stroke {
            width: t,
            ..Default::default()
        };
        stroke.dash = StrokeDash::new(vec![3.0 * t, 3.0 * t], 0.0);
        let mut p = paint(color);
        p.anti_alias = false;
        self.pixmap
            .stroke_path(&path, &p, &stroke, Transform::identity(), None);
    }

    /// A line icon of `size` design units with its top left at `(x, y)`.
    pub fn icon(&mut self, icon: &Icon, x: f32, y: f32, size: f32, color: Rgb) {
        let k = size * self.scale / 24.0;
        let transform = Transform::from_scale(k, k).post_translate(self.dx(x), self.dy(y));
        let stroke = Stroke {
            width: icon.stroke,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Default::default()
        };
        let p = paint(color);
        for shape in icon.shapes {
            match shape {
                Shape::Path(d) => {
                    let key = d.as_ptr() as usize;
                    let mut cache = self.look.icon_paths.borrow_mut();
                    let entry = cache.entry(key).or_insert_with(|| svgpath::parse(d));
                    if let Some(path) = entry {
                        self.pixmap.stroke_path(path, &p, &stroke, transform, None);
                    }
                }
                Shape::Circle(cx, cy, r) => {
                    if let Some(path) = PathBuilder::from_circle(*cx, *cy, *r) {
                        self.pixmap.stroke_path(&path, &p, &stroke, transform, None);
                    }
                }
                Shape::Rect(rx, ry, rw, rh) => {
                    if let Some(path) =
                        Rect::from_xywh(*rx, *ry, *rw, *rh).map(PathBuilder::from_rect)
                    {
                        self.pixmap.stroke_path(&path, &p, &stroke, transform, None);
                    }
                }
            }
        }
    }

    /// The brand's mark, `size` design units square, top left at `(x, y)`.
    pub fn mark(&mut self, x: f32, y: f32, size: f32, color: Rgb) {
        let [vx, vy, vw, vh] = self.look.brand.mark.view_box;
        let k = size * self.scale / vw.max(vh);
        let transform = Transform::from_translate(-vx, -vy)
            .post_scale(k, k)
            .post_translate(self.dx(x), self.dy(y));
        let p = paint(color);
        for (path, stroke_width, rule) in &self.look.mark {
            match stroke_width {
                None => self.pixmap.fill_path(path, &p, *rule, transform, None),
                Some(width) => {
                    let stroke = Stroke {
                        width: *width,
                        line_cap: LineCap::Round,
                        line_join: LineJoin::Round,
                        ..Default::default()
                    };
                    self.pixmap.stroke_path(path, &p, &stroke, transform, None);
                }
            }
        }
    }

    pub fn line_height(&self, style: &Style) -> f32 {
        self.look.text.line_height(style)
    }

    /// Lay text out; `max_width` in design units wraps it at words, or with
    /// `ellipsize` cuts it on one line.
    pub fn lay(
        &mut self,
        spans: &[(&str, Style)],
        max_width: Option<f32>,
        ellipsize: bool,
    ) -> Laid {
        let block = self.look.text.shape(
            spans,
            self.scale,
            max_width.map(|w| w * self.scale),
            ellipsize,
        );
        let (width, height) = (block.width / self.scale, block.height / self.scale);
        Laid {
            block,
            width,
            height,
        }
    }

    /// Draw laid text with its line box's top left at `(x, y)`.
    pub fn put(&mut self, laid: &Laid, x: f32, y: f32) {
        let (dx, dy) = (self.dx(x).round(), self.dy(y));
        self.look.text.draw(self.pixmap, &laid.block, dx, dy, None);
    }

    /// Draw laid text, keeping inside the box `(x, y, w, h)` (design units).
    pub fn put_clipped(&mut self, laid: &Laid, x: f32, y: f32, clip: (f32, f32, f32, f32)) {
        let (dx, dy) = (self.dx(x).round(), self.dy(y));
        let (cx, cy, cw, ch) = clip;
        let rect = (
            self.dx(cx).round() as i32,
            self.dy(cy).round() as i32,
            self.dx(cx + cw).round() as i32,
            self.dy(cy + ch).round() as i32,
        );
        self.look
            .text
            .draw(self.pixmap, &laid.block, dx, dy, Some(rect));
    }

    /// Draw shaped text at device pixels (Agent Pages).
    pub fn draw_block(
        &mut self,
        block: &Block,
        x: f32,
        y: f32,
        clip: Option<(i32, i32, i32, i32)>,
    ) {
        self.look.text.draw(self.pixmap, block, x, y, clip);
    }

    /// Lay out and draw one run of text at `(x, y)`; returns its size.
    pub fn text(&mut self, text: &str, style: Style, x: f32, y: f32) -> (f32, f32) {
        let laid = self.lay(&[(text, style)], None, false);
        self.put(&laid, x, y);
        (laid.width, laid.height)
    }
}
