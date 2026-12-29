//! Emoji drawn from a font's `COLR` version 1 table (filled outlines with
//! gradients), which the text library's rasteriser does not read.

use tiny_skia::{
    BlendMode, Color, FillRule, FilterQuality, GradientStop, LinearGradient, Mask, Paint, Path,
    PathBuilder, Pixmap, PixmapPaint, Point, RadialGradient, Rect, Shader, SpreadMode, Transform,
};
use ttf_parser::{colr, GlyphId, OutlineBuilder, RgbaColor};

/// A glyph as pixels, and where its corner is from the pen's place.
pub struct Glyph {
    pub pixmap: Pixmap,
    pub left: i32,
    pub top: i32,
}

/// `None`: the font has no colour drawing of this glyph.
pub fn draw(data: &[u8], index: u32, glyph: u16, size: f32) -> Option<Glyph> {
    let face = ttf_parser::Face::parse(data, index).ok()?;
    let id = GlyphId(glyph);
    if !face.is_color_glyph(id) || !(1.0..=1000.0).contains(&size) {
        return None;
    }
    let (left, top) = ((size * 0.25).ceil(), (size * 1.2).ceil());
    let side = (size * 1.75).ceil() as u32;
    let scale = size / f32::from(face.units_per_em());
    let mut canvas = Canvas {
        face: &face,
        layers: vec![(Pixmap::new(side, side)?, BlendMode::SourceOver)],
        transforms: vec![Transform::from_row(scale, 0.0, 0.0, -scale, left, top)],
        clips: Vec::new(),
        outline: None,
        steps: 0,
    };
    face.paint_color_glyph(id, 0, RgbaColor::new(0, 0, 0, 255), &mut canvas)?;
    while canvas.layers.len() > 1 {
        canvas.merge();
    }
    Some(Glyph {
        pixmap: canvas.layers.pop()?.0,
        left: -(left as i32),
        top: -(top as i32),
    })
}

struct Canvas<'a, 'f> {
    face: &'a ttf_parser::Face<'f>,
    layers: Vec<(Pixmap, BlendMode)>,
    transforms: Vec<Transform>,
    clips: Vec<Mask>,
    outline: Option<Path>,
    /// What a font can make us do is bounded.
    steps: usize,
}

const MAX_STEPS: usize = 2000;

struct Outline(PathBuilder);

impl OutlineBuilder for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.move_to(x, y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.0.line_to(x, y);
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.0.quad_to(x1, y1, x, y);
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.0.cubic_to(x1, y1, x2, y2, x, y);
    }
    fn close(&mut self) {
        self.0.close();
    }
}

fn color(c: RgbaColor) -> Color {
    Color::from_rgba8(c.red, c.green, c.blue, c.alpha)
}

fn spread(extend: colr::GradientExtend) -> SpreadMode {
    match extend {
        colr::GradientExtend::Pad => SpreadMode::Pad,
        colr::GradientExtend::Repeat => SpreadMode::Repeat,
        colr::GradientExtend::Reflect => SpreadMode::Reflect,
    }
}

impl Canvas<'_, '_> {
    fn now(&self) -> Transform {
        self.transforms.last().copied().unwrap_or_default()
    }

    fn side(&self) -> u32 {
        self.layers[0].0.width()
    }

    fn clip(&mut self, path: Option<Path>) {
        let side = self.side();
        let Some(mut mask) = self.clips.last().cloned().or_else(|| {
            let mut all = Mask::new(side, side)?;
            all.data_mut().fill(255);
            Some(all)
        }) else {
            return;
        };
        match path {
            Some(path) => {
                mask.intersect_path(&path, FillRule::Winding, true, Transform::identity());
            }
            None => mask.clear(),
        }
        self.clips.push(mask);
    }

    fn merge(&mut self) {
        let Some((top, blend_mode)) = self.layers.pop() else {
            return;
        };
        if let Some((below, _)) = self.layers.last_mut() {
            let paint = PixmapPaint {
                opacity: 1.0,
                blend_mode,
                quality: FilterQuality::Nearest,
            };
            below.draw_pixmap(0, 0, top.as_ref(), &paint, Transform::identity(), None);
        }
    }

    fn busy(&mut self) -> bool {
        self.steps += 1;
        self.steps > MAX_STEPS
    }
}

impl<'f> colr::Painter<'f> for Canvas<'_, 'f> {
    fn outline_glyph(&mut self, glyph_id: GlyphId) {
        if self.busy() {
            return;
        }
        let mut outline = Outline(PathBuilder::new());
        self.outline = self
            .face
            .outline_glyph(glyph_id, &mut outline)
            .and_then(|_| outline.0.finish())
            .and_then(|p| p.transform(self.now()));
    }

    fn paint(&mut self, paint: colr::Paint<'f>) {
        if self.busy() {
            return;
        }
        let now = self.now();
        let stops = |list: Vec<colr::ColorStop>, from: f32| -> Vec<GradientStop> {
            let mut list = list;
            list.sort_by(|a, b| a.stop_offset.total_cmp(&b.stop_offset));
            list.iter()
                .map(|s| GradientStop::new(from + s.stop_offset * (1.0 - from), color(s.color)))
                .collect()
        };
        let shader = match paint {
            colr::Paint::Solid(c) => Some(Shader::SolidColor(color(c))),
            colr::Paint::LinearGradient(g) => {
                // The colours run at a right angle to the line p0–p2.
                let (dx, dy) = (g.x1 - g.x0, g.y1 - g.y0);
                let (px, py) = (g.y2 - g.y0, -(g.x2 - g.x0));
                let long = px * px + py * py;
                let along = if long > 0.0 {
                    (dx * px + dy * py) / long
                } else {
                    0.0
                };
                let (ex, ey) = if along == 0.0 {
                    (dx, dy)
                } else {
                    (px * along, py * along)
                };
                LinearGradient::new(
                    Point::from_xy(g.x0, g.y0),
                    Point::from_xy(g.x0 + ex, g.y0 + ey),
                    stops(g.stops(0, &[]).collect(), 0.0),
                    spread(g.extend),
                    now,
                )
            }
            colr::Paint::RadialGradient(g) => {
                let from = if g.r1 > 0.0 {
                    (g.r0 / g.r1).clamp(0.0, 0.999)
                } else {
                    0.0
                };
                RadialGradient::new(
                    Point::from_xy(g.x0, g.y0),
                    Point::from_xy(g.x1, g.y1),
                    g.r1,
                    stops(g.stops(0, &[]).collect(), from),
                    spread(g.extend),
                    now,
                )
            }
            colr::Paint::SweepGradient(g) => g
                .stops(0, &[])
                .next()
                .map(|s| Shader::SolidColor(color(s.color))),
        };
        let Some(shader) = shader else { return };
        let side = self.side() as f32;
        let Some(rect) = Rect::from_xywh(0.0, 0.0, side, side) else {
            return;
        };
        let paint = Paint {
            shader,
            anti_alias: false,
            ..Default::default()
        };
        let mask = self.clips.last();
        if let Some((layer, _)) = self.layers.last_mut() {
            layer.fill_rect(rect, &paint, Transform::identity(), mask);
        }
    }

    fn push_clip(&mut self) {
        let path = self.outline.clone();
        self.clip(path);
    }

    fn push_clip_box(&mut self, b: colr::ClipBox) {
        let path = Rect::from_ltrb(b.x_min, b.y_min, b.x_max, b.y_max)
            .map(PathBuilder::from_rect)
            .and_then(|p| p.transform(self.now()));
        self.clip(path);
    }

    fn pop_clip(&mut self) {
        self.clips.pop();
    }

    fn push_layer(&mut self, mode: colr::CompositeMode) {
        use colr::CompositeMode as M;
        let blend = match mode {
            M::Clear => BlendMode::Clear,
            M::Source => BlendMode::Source,
            M::Destination => BlendMode::Destination,
            M::SourceOver => BlendMode::SourceOver,
            M::DestinationOver => BlendMode::DestinationOver,
            M::SourceIn => BlendMode::SourceIn,
            M::DestinationIn => BlendMode::DestinationIn,
            M::SourceOut => BlendMode::SourceOut,
            M::DestinationOut => BlendMode::DestinationOut,
            M::SourceAtop => BlendMode::SourceAtop,
            M::DestinationAtop => BlendMode::DestinationAtop,
            M::Xor => BlendMode::Xor,
            M::Plus => BlendMode::Plus,
            M::Screen => BlendMode::Screen,
            M::Overlay => BlendMode::Overlay,
            M::Darken => BlendMode::Darken,
            M::Lighten => BlendMode::Lighten,
            M::ColorDodge => BlendMode::ColorDodge,
            M::ColorBurn => BlendMode::ColorBurn,
            M::HardLight => BlendMode::HardLight,
            M::SoftLight => BlendMode::SoftLight,
            M::Difference => BlendMode::Difference,
            M::Exclusion => BlendMode::Exclusion,
            M::Multiply => BlendMode::Multiply,
            M::Hue => BlendMode::Hue,
            M::Saturation => BlendMode::Saturation,
            M::Color => BlendMode::Color,
            M::Luminosity => BlendMode::Luminosity,
        };
        let side = self.side();
        // Past the limit the layers stay in step, but nothing is drawn.
        let side = if self.layers.len() < 32 { side } else { 1 };
        if let Some(pixmap) = Pixmap::new(side, side) {
            self.layers.push((pixmap, blend));
        }
    }

    fn pop_layer(&mut self) {
        if self.layers.len() > 1 {
            self.merge();
        }
    }

    fn push_transform(&mut self, t: ttf_parser::Transform) {
        let next = self
            .now()
            .pre_concat(Transform::from_row(t.a, t.b, t.c, t.d, t.e, t.f));
        self.transforms.push(next);
    }

    fn pop_transform(&mut self) {
        if self.transforms.len() > 1 {
            self.transforms.pop();
        }
    }
}
