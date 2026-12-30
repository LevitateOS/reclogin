//! Painting the boxes of an Agent Page: shadows, backgrounds, borders,
//! pictures and text.

use tiny_skia::{
    FillRule, FilterQuality, GradientStop, LineCap, LineJoin, LinearGradient, Mask, Paint,
    Path as SkiaPath, PathBuilder, Pattern, Pixmap, PixmapPaint, RadialGradient, Rect as SkiaRect,
    Shader, SpreadMode, Stroke, StrokeDash, Transform,
};

use super::css::{num, parse_color, parse_length_px, ComputedStyle, Rgba};
use super::layout::{
    border_width, intersect, physical_align, BoxKind, BoxRecord, Item, Rect, SIDES,
};
use super::render::LoadedPage;
use super::syntax::{call, commas, words};
use super::values;
use crate::brand::Rgb;
use crate::ui::paint::text::{Block, Face, Flow, Span, Style as TextStyle, Text};
use crate::ui::paint::{zoom, Painter};

/// The screen a box is drawn on.
#[derive(Clone, Copy)]
pub struct Screen {
    pub vw: f32,
    pub vh: f32,
}

/// Corner radii: across and down, from the top left, clockwise.
type Radii = [(f32, f32); 4];

/// Paint the box of an element or slot: shadow, background and border.
pub fn paint_box(page: &LoadedPage, pixmap: &mut Pixmap, rec: &BoxRecord, item: &Item, on: Screen) {
    let place = (item.x, item.y, item.w, item.h);
    let radii = radii(&rec.style, place, on);
    let clip = item.clip.and_then(|c| rect_mask(pixmap, c));
    if item.clip.is_some() && clip.is_none() {
        return;
    }
    let clip = clip.as_ref();
    draw_box_shadow(pixmap, &rec.style, place, radii, on, item.opacity, clip);
    draw_background(
        page,
        pixmap,
        &rec.style,
        place,
        radii,
        on,
        item.opacity,
        item.clip,
    );
    draw_border(pixmap, &rec.style, place, radii, on, item.opacity, clip);
}

pub fn paint_picture(
    page: &LoadedPage,
    pixmap: &mut Pixmap,
    rec: &BoxRecord,
    item: &Item,
    on: Screen,
) {
    let place @ (x, y, w, h) = (item.x, item.y, item.w, item.h);
    let radii = radii(&rec.style, place, on);
    let mask = if radii.iter().any(|r| r.0 > 0.5) {
        rounded_mask(pixmap, place, radii, item.clip)
    } else {
        item.clip.and_then(|c| rect_mask(pixmap, c))
    };
    if item.clip.is_some() && mask.is_none() {
        return;
    }
    if rec.kind == BoxKind::Svg {
        if let Some(svg) = rec.svg_key.and_then(|k| page.inline_svgs.get(&k)) {
            draw_svg_tree(pixmap, svg, place, (0.5, 0.5), item.opacity, mask.as_ref());
        }
        return;
    }
    let Some(source) = rec.img_src.as_deref() else {
        return;
    };
    let Some((sw, sh)) = page.picture_size(source, zoom(on.vw, on.vh)) else {
        return;
    };
    let (tw, th) = match rec.style.get("object-fit") {
        Some("cover") => {
            let s = (w / sw).max(h / sh);
            (sw * s, sh * s)
        }
        Some("contain") => {
            let s = (w / sw).min(h / sh);
            (sw * s, sh * s)
        }
        _ => (w, h),
    };
    // What `cover` puts outside the box is cut off.
    let mask = if rec.style.is("object-fit", "cover") && mask.is_none() {
        rounded_mask(pixmap, place, radii, None)
    } else {
        mask
    };
    let tile = (x + (w - tw) / 2.0, y + (h - th) / 2.0, tw, th);
    draw_tile(page, pixmap, source, tile, item.opacity, mask.as_ref());
}

/// One picture at a place, stretched to it.
fn draw_tile(
    page: &LoadedPage,
    dst: &mut Pixmap,
    source: &str,
    (x, y, w, h): Rect,
    opacity: f32,
    clip: Option<&Mask>,
) {
    if let Some(img) = page.images.get(source) {
        let paint = PixmapPaint {
            opacity: opacity.clamp(0.0, 1.0),
            quality: FilterQuality::Bilinear,
            ..Default::default()
        };
        let scale = Transform::from_scale(w / img.width() as f32, h / img.height() as f32);
        dst.draw_pixmap(0, 0, img.as_ref(), &paint, scale.post_translate(x, y), clip);
    } else if let Some(svg) = page.svg_assets.get(source) {
        draw_svg_tree(dst, svg, (x, y, w, h), (0.5, 0.5), opacity, clip);
    }
}

pub fn text_style(cs: &ComputedStyle, fallback_color: Rgb) -> TextStyle {
    let face = match cs.get("font-family").and_then(values::font) {
        Some("serif-display") => Face::SerifDisplay,
        Some("serif") => Face::Serif,
        _ => Face::Sans,
    };
    let size = cs
        .font_size
        .unwrap_or(16.0)
        // The page may be zoomed for a large screen.
        .clamp(0.01, 8.0 * values::MAX_FONT_PX);
    let color = cs.color.map(Rgba::to_rgb).unwrap_or(fallback_color);
    let mut style = TextStyle::new(face, size, color);
    if let Some(w) = cs.get("font-weight") {
        style = style.weight(match w {
            "bold" => 700,
            "normal" => 400,
            other => other.parse::<u16>().unwrap_or(400),
        });
    }
    if cs.is("font-style", "italic") {
        style = style.italic();
    }
    if let Some(ls) = cs.get("letter-spacing").filter(|v| *v != "normal") {
        if let Some(em) = ls.strip_suffix("em").and_then(num) {
            style = style.tracking(em);
        } else if let Some(px) = parse_length_px(ls, size, 0.0, 0.0) {
            style = style.tracking(px / size);
        }
    }
    if let Some(lh) = cs.get("line-height").filter(|v| *v != "normal") {
        let times = num(lh)
            .or_else(|| lh.strip_suffix('%').and_then(num).map(|p| p / 100.0))
            .or_else(|| parse_length_px(lh, size, 0.0, 0.0).map(|px| px / size));
        if let Some(times) = times {
            style = style.line_height(times.clamp(0.1, 100.0));
        }
    }
    style
}

pub fn spans(rec: &BoxRecord, fallback: Rgb, opacity: f32) -> Vec<Span> {
    rec.runs
        .iter()
        .map(|run| {
            let alpha = if run.style.visibility.as_deref() == Some("hidden") {
                0.0
            } else {
                run.style.color.map_or(255.0, |c| f32::from(c.a)) * opacity
            };
            Span {
                text: run.text.clone(),
                style: text_style(&run.style, fallback),
                alpha: alpha.round().clamp(0.0, 255.0) as u8,
                underline: run.style.is("text-decoration", "underline"),
                lang: run.style.lang.clone(),
            }
        })
        .collect()
}

pub fn lay(text: &mut Text, rec: &BoxRecord, spans: &[Span], width: Option<f32>) -> Block {
    let flow = Flow {
        align: physical_align(&rec.style),
        wrap: rec.wraps(),
        rtl: rec.style.rtl,
    };
    text.shape_spans(spans, width, flow)
}

/// How wide a paragraph is when it is drawn, also past its box.
pub fn text_width(text: &mut Text, rec: &BoxRecord, item: &Item) -> f32 {
    let spans = spans(rec, Rgb(0, 0, 0), item.opacity);
    lay(text, rec, &spans, Some(item.w + 1.0)).width
}

/// Draw a paragraph; gives back its text for finding links in it, and where
/// it starts.
pub fn paint_text(p: &mut Painter, rec: &BoxRecord, item: &Item) -> (Block, f32) {
    use cosmic_text::Align;
    let spans = spans(rec, p.palette().text, item.opacity);
    // One pixel more, so that rounding never breaks a line again.
    let block = lay(&mut p.look_mut().text, rec, &spans, Some(item.w + 1.0));
    let x = match (physical_align(&rec.style), rec.style.rtl) {
        (Some(Align::Center), _) => item.x - 0.5,
        (Some(Align::Right), _) | (None, true) => item.x - 1.0,
        _ => item.x,
    }
    .round();
    let clip = item.clip.map(|(cx, cy, cw, ch)| {
        (
            cx.round() as i32,
            cy.round() as i32,
            (cx + cw).round() as i32,
            (cy + ch).round() as i32,
        )
    });
    p.draw_block(&block, x, item.y, clip);
    if spans.iter().any(|s| s.underline) {
        Text::draw_underlines(p.pixmap_mut(), &block, &spans, x, item.y, item.clip);
    }
    (block, x)
}

/// The arrow of a summary: to the side when closed, down when open.
pub fn paint_marker(p: &mut Painter, rec: &BoxRecord, item: &Item, open: bool) {
    let fallback = p.palette().text;
    let color = rec
        .style
        .color
        .unwrap_or(Rgba::rgb(fallback.0, fallback.1, fallback.2));
    let (cx, cy, r) = (item.x + item.w / 2.0, item.y + item.h / 2.0, item.w * 0.45);
    let side = if rec.style.rtl { -1.0 } else { 1.0 };
    let points = if open {
        [
            (cx - r, cy - r * 0.6),
            (cx + r, cy - r * 0.6),
            (cx, cy + r * 0.8),
        ]
    } else {
        [
            (cx - side * r * 0.6, cy - r),
            (cx - side * r * 0.6, cy + r),
            (cx + side * r * 0.8, cy),
        ]
    };
    let mut pb = PathBuilder::new();
    pb.move_to(points[0].0, points[0].1);
    pb.line_to(points[1].0, points[1].1);
    pb.line_to(points[2].0, points[2].1);
    pb.close();
    let Some(path) = pb.finish() else { return };
    let clip = item.clip.and_then(|c| rect_mask(p.pixmap_mut(), c));
    if item.clip.is_some() && clip.is_none() {
        return;
    }
    fill(p.pixmap_mut(), &path, color, item.opacity, clip.as_ref());
}

fn fill(pixmap: &mut Pixmap, path: &SkiaPath, c: Rgba, opacity: f32, clip: Option<&Mask>) {
    let a = (f32::from(c.a) * opacity).round() as u8;
    if a > 0 {
        let mut paint = Paint::default();
        paint.set_color_rgba8(c.r, c.g, c.b, a);
        paint.anti_alias = true;
        pixmap.fill_path(path, &paint, FillRule::Winding, Transform::identity(), clip);
    }
}

fn radii(cs: &ComputedStyle, (_, _, w, h): Rect, on: Screen) -> Radii {
    let fs = cs.font_size.unwrap_or(16.0);
    let one = |name: &str| -> (f32, f32) {
        let Some(v) = cs.get(name) else {
            return (0.0, 0.0);
        };
        if let Some(p) = v.strip_suffix('%').and_then(num) {
            return (p / 100.0 * w, p / 100.0 * h);
        }
        let px = parse_length_px(v, fs, on.vw, on.vh).unwrap_or(0.0).max(0.0);
        (px, px)
    };
    let mut r = [
        one("border-top-left-radius"),
        one("border-top-right-radius"),
        one("border-bottom-right-radius"),
        one("border-bottom-left-radius"),
    ];
    // Corners that would meet are made smaller together.
    let mut fit = 1.0f32;
    for (sum, side) in [
        (r[0].0 + r[1].0, w),
        (r[3].0 + r[2].0, w),
        (r[0].1 + r[3].1, h),
        (r[1].1 + r[2].1, h),
    ] {
        if sum > side && sum > 0.0 {
            fit = fit.min(side / sum);
        }
    }
    if fit < 1.0 {
        for c in &mut r {
            *c = (c.0 * fit, c.1 * fit);
        }
    }
    r
}

fn grow(r: Radii, by: f32) -> Radii {
    r.map(|(a, b)| {
        if a <= 0.0 && by < 0.0 {
            (0.0, 0.0)
        } else {
            ((a + by).max(0.0), (b + by).max(0.0))
        }
    })
}

pub fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<SkiaPath> {
    let r = r.min(w / 2.0).min(h / 2.0);
    corners_path((x, y, w, h), [(r, r); 4])
}

fn corners_path((x, y, w, h): Rect, r: Radii) -> Option<SkiaPath> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    if r.iter().all(|c| c.0 <= 0.5) {
        return SkiaRect::from_xywh(x, y, w, h).map(PathBuilder::from_rect);
    }
    let [tl, tr, br, bl] = r;
    let k = |c: (f32, f32)| (0.552_284_8 * c.0, 0.552_284_8 * c.1);
    let mut pb = PathBuilder::new();
    pb.move_to(x + tl.0, y);
    pb.line_to(x + w - tr.0, y);
    pb.cubic_to(
        x + w - tr.0 + k(tr).0,
        y,
        x + w,
        y + tr.1 - k(tr).1,
        x + w,
        y + tr.1,
    );
    pb.line_to(x + w, y + h - br.1);
    pb.cubic_to(
        x + w,
        y + h - br.1 + k(br).1,
        x + w - br.0 + k(br).0,
        y + h,
        x + w - br.0,
        y + h,
    );
    pb.line_to(x + bl.0, y + h);
    pb.cubic_to(
        x + bl.0 - k(bl).0,
        y + h,
        x,
        y + h - bl.1 + k(bl).1,
        x,
        y + h - bl.1,
    );
    pb.line_to(x, y + tl.1);
    pb.cubic_to(x, y + tl.1 - k(tl).1, x + tl.0 - k(tl).0, y, x + tl.0, y);
    pb.close();
    pb.finish()
}

fn rect_mask(pixmap: &Pixmap, (x, y, w, h): Rect) -> Option<Mask> {
    let mut mask = Mask::new(pixmap.width(), pixmap.height())?;
    let path = corners_path((x, y, w, h), [(0.0, 0.0); 4])?;
    mask.fill_path(&path, FillRule::Winding, false, Transform::identity());
    Some(mask)
}

fn rounded_mask(pixmap: &Pixmap, place: Rect, r: Radii, clip: Option<Rect>) -> Option<Mask> {
    let mut mask = Mask::new(pixmap.width(), pixmap.height())?;
    let path = corners_path(place, r)?;
    mask.fill_path(&path, FillRule::Winding, true, Transform::identity());
    if let Some(clip) = clip {
        let path = corners_path(clip, [(0.0, 0.0); 4])?;
        mask.intersect_path(&path, FillRule::Winding, false, Transform::identity());
    }
    Some(mask)
}

fn draw_box_shadow(
    pixmap: &mut Pixmap,
    cs: &ComputedStyle,
    (x, y, w, h): Rect,
    radii: Radii,
    on: Screen,
    opacity: f32,
    clip: Option<&Mask>,
) {
    let Some(raw) = cs.get("box-shadow").filter(|v| *v != "none") else {
        return;
    };
    let fs = cs.font_size.unwrap_or(16.0);
    // The first shadow is on top.
    for shadow in commas(raw).iter().rev() {
        let mut nums = Vec::new();
        let mut color = cs.color.unwrap_or(Rgba::rgb(0, 0, 0));
        for word in words(shadow) {
            if let Some(c) = parse_color(&word) {
                color = c;
            } else if let Some(px) = parse_length_px(&word, fs, on.vw, on.vh) {
                nums.push(px);
            }
        }
        let [ox, oy, ref rest @ ..] = nums[..] else {
            continue;
        };
        let blur = rest.first().copied().unwrap_or(0.0).max(0.0);
        let spread = rest.get(1).copied().unwrap_or(0.0);
        let layers = if blur > 1.0 { 4usize } else { 1usize };
        for i in (0..layers).rev() {
            let t = (i + 1) as f32 / layers as f32;
            // A blur reaches half its length out of the box; the spread all
            // around it.
            let expand = 2.0 * spread + blur * t;
            let alpha = if layers == 1 {
                f32::from(color.a) * opacity
            } else {
                ((f32::from(color.a) * opacity) / (layers as f32 * 0.85)).min(255.0)
            } as u8;
            let place = (
                x + ox - expand * 0.5,
                y + oy - expand * 0.5,
                w + expand,
                h + expand,
            );
            if let Some(path) = corners_path(place, grow(radii, expand * 0.35)) {
                let mut paint = Paint::default();
                paint.set_color_rgba8(color.r, color.g, color.b, alpha);
                paint.anti_alias = true;
                pixmap.fill_path(
                    &path,
                    &paint,
                    FillRule::Winding,
                    Transform::identity(),
                    clip,
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_background(
    page: &LoadedPage,
    pixmap: &mut Pixmap,
    cs: &ComputedStyle,
    place @ (x, y, w, h): Rect,
    radii: Radii,
    on: Screen,
    opacity: f32,
    clip_rect: Option<Rect>,
) {
    let color = cs.background_color.filter(|c| c.a > 0);
    let pictures = commas(cs.get("background-image").unwrap_or("none"));
    let any = pictures.iter().any(|p| p != "none");
    if color.is_none() && !any {
        return;
    }
    let Some(path) = corners_path(place, radii) else {
        return;
    };
    let clip = clip_rect.and_then(|c| rect_mask(pixmap, c));
    if let Some(col) = color {
        fill(pixmap, &path, col, opacity, clip.as_ref());
    }
    if !any {
        return;
    }
    let fs = cs.font_size.unwrap_or(16.0);
    let list = |name: &str, first: &str| commas(cs.get(name).unwrap_or(first));
    let sizes = list("background-size", "auto");
    let places = list("background-position", "0% 0%");
    let repeats = list("background-repeat", "repeat");
    let along = |v: &str, all: f32| -> Option<f32> {
        match v.strip_suffix('%').and_then(num) {
            Some(p) => Some(p / 100.0 * all),
            None => parse_length_px(v, fs, on.vw, on.vh),
        }
    };
    // The first picture is on top.
    for (i, picture) in pictures.iter().enumerate().rev() {
        if picture == "none" {
            continue;
        }
        let source = call(picture, "url").map(|u| u.trim_matches('"'));
        let own = match source {
            Some(source) => match page.picture_size(source, zoom(on.vw, on.vh)) {
                Some(size) => Some(size),
                None => continue,
            },
            None => None,
        };
        // The size of one tile.
        let (iw, ih) = own.unwrap_or((w, h));
        let size = &sizes[i % sizes.len()];
        let (tw, th) = match (size.as_str(), own) {
            ("cover" | "contain", None) => (w, h),
            ("cover", _) => {
                let s = (w / iw).max(h / ih);
                (iw * s, ih * s)
            }
            ("contain", _) => {
                let s = (w / iw).min(h / ih);
                (iw * s, ih * s)
            }
            _ => {
                let parts = words(size);
                let tw = parts.first().and_then(|v| along(v, w));
                let th = parts.get(1).and_then(|v| along(v, h));
                match (tw, th, own) {
                    (Some(a), Some(b), _) => (a, b),
                    (Some(a), None, Some(_)) => (a, a * ih / iw),
                    (None, Some(b), Some(_)) => (b * iw / ih, b),
                    (a, b, _) => (a.unwrap_or(iw), b.unwrap_or(ih)),
                }
            }
        };
        if tw < 0.5 || th < 0.5 {
            continue;
        }
        let (px, py) =
            values::position(&places[i % places.len()]).unwrap_or(("0%".into(), "0%".into()));
        let tx = x + along(&px, w - tw).unwrap_or(0.0);
        let ty = y + along(&py, h - th).unwrap_or(0.0);
        let repeat = repeats[i % repeats.len()].as_str();
        let (mut rx, mut ry) = (
            matches!(repeat, "repeat" | "repeat-x"),
            matches!(repeat, "repeat" | "repeat-y"),
        );
        // One tile that fills the box is the same as many.
        rx &= tx > x + 0.01 || tx + tw < x + w - 0.01;
        ry &= ty > y + 0.01 || ty + th < y + h - 0.01;

        if source.is_none() && !rx && !ry && tw >= w && th >= h {
            if let Some(shader) = gradient(picture, (tx, ty, tw, th), opacity, fs, on) {
                let paint = Paint {
                    shader,
                    anti_alias: true,
                    ..Default::default()
                };
                pixmap.fill_path(
                    &path,
                    &paint,
                    FillRule::Winding,
                    Transform::identity(),
                    clip.as_ref(),
                );
            }
            continue;
        }
        let Some(mask) = rounded_mask(pixmap, place, radii, clip_rect) else {
            continue;
        };
        if !rx && !ry {
            match source {
                Some(source) => {
                    draw_tile(page, pixmap, source, (tx, ty, tw, th), opacity, Some(&mask))
                }
                None => {
                    let shader = gradient(picture, (tx, ty, tw, th), opacity, fs, on);
                    if let (Some(shader), Some(rect)) =
                        (shader, SkiaRect::from_xywh(tx, ty, tw, th))
                    {
                        let paint = Paint {
                            shader,
                            anti_alias: true,
                            ..Default::default()
                        };
                        pixmap.fill_rect(rect, &paint, Transform::identity(), Some(&mask));
                    }
                }
            }
            continue;
        }
        // Draw one tile and let it repeat.
        let (pw, ph) = (tw.round().clamp(1.0, 4096.0), th.round().clamp(1.0, 4096.0));
        let Some(mut tile) = Pixmap::new(pw as u32, ph as u32) else {
            continue;
        };
        match source {
            Some(source) => draw_tile(page, &mut tile, source, (0.0, 0.0, pw, ph), 1.0, None),
            None => {
                let shader = gradient(picture, (0.0, 0.0, pw, ph), 1.0, fs, on);
                if let (Some(shader), Some(rect)) = (shader, SkiaRect::from_xywh(0.0, 0.0, pw, ph))
                {
                    let paint = Paint {
                        shader,
                        ..Default::default()
                    };
                    tile.fill_rect(rect, &paint, Transform::identity(), None);
                }
            }
        }
        let shader = Pattern::new(
            tile.as_ref(),
            SpreadMode::Repeat,
            FilterQuality::Bilinear,
            opacity.clamp(0.0, 1.0),
            Transform::from_scale(tw / pw, th / ph).post_translate(tx, ty),
        );
        let area = (
            if rx { x } else { tx },
            if ry { y } else { ty },
            if rx { w } else { tw },
            if ry { h } else { th },
        );
        if let Some(rect) = SkiaRect::from_xywh(area.0, area.1, area.2, area.3) {
            let paint = Paint {
                shader,
                ..Default::default()
            };
            pixmap.fill_rect(rect, &paint, Transform::identity(), Some(&mask));
        }
    }
}

fn gradient<'a>(
    picture: &str,
    place: Rect,
    opacity: f32,
    fs: f32,
    on: Screen,
) -> Option<Shader<'a>> {
    if let Some(inner) = call(picture, "linear-gradient") {
        linear_gradient(&commas(inner), place, opacity)
    } else {
        radial_gradient(
            &commas(call(picture, "radial-gradient")?),
            place,
            opacity,
            fs,
            on,
        )
    }
}

fn linear_gradient<'a>(parts: &[String], (x, y, w, h): Rect, opacity: f32) -> Option<Shader<'a>> {
    // To a corner: the middle colour runs through the two other corners.
    let corner = |dx: f32, dy: f32| (dx * h).atan2(dy * w).to_degrees();
    let first = parts[0].as_str();
    let (angle, from) = if let Some(deg) = first.strip_suffix("deg").and_then(num) {
        (deg, 1)
    } else {
        match first {
            "to top" => (0.0, 1),
            "to right" => (90.0, 1),
            "to bottom" => (180.0, 1),
            "to left" => (270.0, 1),
            "to top right" | "to right top" => (corner(1.0, 1.0), 1),
            "to bottom right" | "to right bottom" => (corner(1.0, -1.0), 1),
            "to bottom left" | "to left bottom" => (corner(-1.0, -1.0), 1),
            "to top left" | "to left top" => (corner(-1.0, 1.0), 1),
            _ => (180.0, 0),
        }
    };
    let stops = gradient_stops(&parts[from..], opacity)?;
    let rad = (angle - 90.0).to_radians();
    let dx = rad.cos();
    let dy = rad.sin();
    let half = (dx.abs() * w + dy.abs() * h) / 2.0;
    let cx = x + w / 2.0;
    let cy = y + h / 2.0;
    let p0 = tiny_skia::Point::from_xy(cx - dx * half, cy - dy * half);
    let p1 = tiny_skia::Point::from_xy(cx + dx * half, cy + dy * half);
    LinearGradient::new(p0, p1, stops, SpreadMode::Pad, Transform::identity())
}

/// Out to the farthest corner, as in CSS.
fn radial_gradient<'a>(
    parts: &[String],
    (x, y, w, h): Rect,
    opacity: f32,
    fs: f32,
    on: Screen,
) -> Option<Shader<'a>> {
    let shape = values::radial_shape(&parts[0]);
    let from = usize::from(shape.is_some());
    let (circle, px, py) = shape.unwrap_or((false, "50%".into(), "50%".into()));
    let stops = gradient_stops(&parts[from..], opacity)?;
    let along = |v: &str, all: f32| match v.strip_suffix('%').and_then(num) {
        Some(p) => p / 100.0 * all,
        None => parse_length_px(v, fs, on.vw, on.vh).unwrap_or(0.0),
    };
    let (cx, cy) = (along(&px, w), along(&py, h));
    let (sx, sy) = (cx.max(w - cx).max(0.5), cy.max(h - cy).max(0.5));
    let (rx, ry) = if circle {
        let r = sx.hypot(sy);
        (r, r)
    } else {
        (sx * std::f32::consts::SQRT_2, sy * std::f32::consts::SQRT_2)
    };
    let center = tiny_skia::Point::from_xy(0.0, 0.0);
    RadialGradient::new(
        center,
        center,
        1.0,
        stops,
        SpreadMode::Pad,
        Transform::from_scale(rx, ry).post_translate(x + cx, y + cy),
    )
}

fn gradient_stops(parts: &[String], opacity: f32) -> Option<Vec<GradientStop>> {
    let mut stops: Vec<(Option<f32>, Rgba)> = Vec::new();
    for part in parts {
        let w = words(part);
        let color = parse_color(w.first()?)?;
        let at = w
            .get(1)
            .and_then(|p| p.strip_suffix('%'))
            .and_then(num)
            .map(|p| p / 100.0);
        stops.push((at, color));
    }
    if stops.len() < 2 {
        return None;
    }
    let last = stops.len() - 1;
    stops[0].0.get_or_insert(0.0);
    stops[last].0.get_or_insert(1.0);
    // Never back, and even between the places that are given.
    let mut far = f32::MIN;
    for (at, _) in &mut stops {
        if let Some(at) = at {
            *at = at.max(far);
            far = *at;
        }
    }
    let mut i = 0;
    while i < last {
        let next = (i + 1..=last).find(|n| stops[*n].0.is_some())?;
        let (a, b) = (stops[i].0?, stops[next].0?);
        for (n, stop) in stops[i + 1..next].iter_mut().enumerate() {
            stop.0 = Some(a + (b - a) * (n + 1) as f32 / (next - i) as f32);
        }
        i = next;
    }
    Some(
        stops
            .into_iter()
            .map(|(at, c)| {
                let a = (f32::from(c.a) * opacity / 255.0).clamp(0.0, 1.0);
                GradientStop::new(
                    at.unwrap_or(0.0).clamp(0.0, 1.0),
                    tiny_skia::Color::from_rgba8(c.r, c.g, c.b, (a * 255.0).round() as u8),
                )
            })
            .collect(),
    )
}

fn draw_border(
    pixmap: &mut Pixmap,
    cs: &ComputedStyle,
    (x, y, w, h): Rect,
    radii: Radii,
    on: Screen,
    opacity: f32,
    clip: Option<&Mask>,
) {
    let side = |name: &str| {
        let get = |what: &str| cs.get(&format!("border-{name}-{what}"));
        let color = get("color")
            .and_then(parse_color)
            .or(cs.color)
            .unwrap_or(Rgba::rgb(255, 255, 255));
        (
            border_width(cs, name, on.vw, on.vh),
            get("style").unwrap_or("none").to_string(),
            color,
        )
    };
    let all = SIDES.map(side);
    let line = |width: f32, style: &str, around: bool| {
        let mut stroke = Stroke {
            width,
            ..Default::default()
        };
        if around {
            stroke.line_cap = LineCap::Round;
            stroke.line_join = LineJoin::Round;
        }
        match style {
            "dashed" => stroke.dash = StrokeDash::new(vec![width * 4.0, width * 3.0], 0.0),
            "dotted" => {
                stroke.line_cap = LineCap::Round;
                stroke.dash = StrokeDash::new(vec![0.01, width * 2.0], 0.0);
            }
            _ => {}
        }
        stroke
    };
    if all.iter().all(|s| *s == all[0]) {
        let (bw, style, color) = &all[0];
        let a = (f32::from(color.a) * opacity).round() as u8;
        if *bw <= 0.0 || a == 0 {
            return;
        }
        let half = bw / 2.0;
        let inner = (x + half, y + half, (w - bw).max(0.0), (h - bw).max(0.0));
        if let Some(path) = corners_path(inner, grow(radii, -half)) {
            let mut paint = Paint::default();
            paint.set_color_rgba8(color.r, color.g, color.b, a);
            paint.anti_alias = true;
            pixmap.stroke_path(
                &path,
                &paint,
                &line(*bw, style, true),
                Transform::identity(),
                clip,
            );
        }
        return;
    }
    let ends = [
        (x, y, x + w, y),
        (x + w, y, x + w, y + h),
        (x, y + h, x + w, y + h),
        (x, y, x, y + h),
    ];
    for (i, ((bw, style, color), (x0, y0, x1, y1))) in all.iter().zip(ends).enumerate() {
        let a = (f32::from(color.a) * opacity).round() as u8;
        if *bw <= 0.0 || a == 0 {
            continue;
        }
        let half = bw / 2.0;
        let (dx, dy) = [(0.0, half), (-half, 0.0), (0.0, -half), (half, 0.0)][i];
        let mut pb = PathBuilder::new();
        pb.move_to(x0 + dx, y0 + dy);
        pb.line_to(x1 + dx, y1 + dy);
        if let Some(path) = pb.finish() {
            let mut paint = Paint::default();
            paint.set_color_rgba8(color.r, color.g, color.b, a);
            pixmap.stroke_path(
                &path,
                &paint,
                &line(*bw, style, false),
                Transform::identity(),
                clip,
            );
        }
    }
}

fn draw_svg_tree(
    dst: &mut Pixmap,
    tree: &resvg::usvg::Tree,
    (x, y, w, h): Rect,
    (ax, ay): (f32, f32),
    opacity: f32,
    clip: Option<&Mask>,
) {
    // Nothing larger than the screen is worth drawing sharper.
    let (tw, th) = (
        w.round().clamp(1.0, 8192.0) as u32,
        h.round().clamp(1.0, 8192.0) as u32,
    );
    let on_screen = intersect(
        (x, y, w, h),
        (0.0, 0.0, dst.width() as f32, dst.height() as f32),
    );
    if on_screen.2 <= 0.0 || on_screen.3 <= 0.0 {
        return;
    }
    let Some(mut tmp) = Pixmap::new(tw, th) else {
        return;
    };
    let (sw, sh) = (tree.size().width(), tree.size().height());
    if sw <= 0.0 || sh <= 0.0 {
        return;
    }
    let scale = (w / sw).min(h / sh);
    let ox = (w - sw * scale) * ax;
    let oy = (h - sh * scale) * ay;
    // Bridge tiny-skia 0.11 buffer into resvg's re-exported tiny-skia 0.12 PixmapMut.
    if let Some(mut resvg_pm) = resvg::tiny_skia::PixmapMut::from_bytes(tmp.data_mut(), tw, th) {
        let tf = resvg::tiny_skia::Transform::from_scale(scale, scale).post_translate(ox, oy);
        resvg::render(tree, tf, &mut resvg_pm);
    }
    let paint = PixmapPaint {
        opacity: opacity.clamp(0.0, 1.0),
        quality: FilterQuality::Bilinear,
        ..Default::default()
    };
    dst.draw_pixmap(
        x.round() as i32,
        y.round() as i32,
        tmp.as_ref(),
        &paint,
        Transform::identity(),
        clip,
    );
}
