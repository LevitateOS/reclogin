//! What each CSS property may be set to: one table for the check, the design
//! guide and the renderer. A value that no row reads is an error, so nothing
//! an author writes is ever passed over in silence.
//!
//! Values arrive as [`super::syntax::value_text`]: decoded, in lower case,
//! with single spaces. Shorthands are taken apart into the longhands the
//! renderer draws.

use super::css::{num, parse_color, parse_length_px};
use super::motion;
use super::syntax::{call, commas, words};

/// Longhand names and their values.
pub type Longhands = Vec<(String, String)>;

pub enum Read {
    /// The property itself: is this a value it takes?
    One(fn(&str) -> bool),
    /// A shorthand: the longhands it sets.
    Many(fn(&str) -> Option<Longhands>),
}

pub struct Property {
    pub name: &'static str,
    /// The values it takes, as the guide and an error say it.
    pub takes: &'static str,
    pub read: Read,
}

/// The largest length accepted, in pixels, and the largest font size.
pub const MAX_LENGTH_PX: f32 = 10_000.0;
pub const MAX_FONT_PX: f32 = 400.0;
/// Bounds that keep a grid small.
pub const MAX_GRID_TRACKS: usize = 40;

const LENGTH: &str = "<length>";

fn is(v: &str, words: &[&str]) -> bool {
    words.contains(&v)
}

/// A length without `%`; the size of the screen does not matter here.
fn length(v: &str) -> bool {
    parse_length_px(v, 16.0, 1920.0, 1080.0).is_some_and(|px| px.abs() <= MAX_LENGTH_PX)
}

fn percent(v: &str) -> bool {
    v.strip_suffix('%')
        .and_then(num)
        .is_some_and(|p| p.abs() <= 1000.0)
}

fn below_zero(v: &str) -> bool {
    v.starts_with('-')
}

/// A length or `%`, which may be below zero.
fn lp(v: &str) -> bool {
    length(v) || percent(v)
}

fn size(v: &str) -> bool {
    lp(v) && !below_zero(v)
}

fn number(v: &str, min: f32, max: f32) -> bool {
    num(v).is_some_and(|n| n >= min && n <= max)
}

fn whole(v: &str, min: i32, max: i32) -> bool {
    v.parse::<i32>().is_ok_and(|n| n >= min && n <= max)
}

fn color(v: &str) -> bool {
    v == "currentcolor" || parse_color(v).is_some()
}

fn one(name: &str, value: impl Into<String>) -> (String, String) {
    (name.to_string(), value.into())
}

/// `top right bottom left` out of one to four values.
fn four(v: &str, names: [&str; 4], ok: fn(&str) -> bool) -> Option<Longhands> {
    let w = words(v);
    if w.is_empty() || w.len() > 4 || !w.iter().all(|x| ok(x)) {
        return None;
    }
    let at = |i: usize| match (i, w.len()) {
        (_, 1) => 0,
        (0 | 2, 2) => 0,
        (1 | 3, 2) => 1,
        (3, 3) => 1,
        (i, _) => i,
    };
    Some((0..4).map(|i| one(names[i], w[at(i)].clone())).collect())
}

/// One or two values into two longhands.
fn two(v: &str, names: [&str; 2], ok: [fn(&str) -> bool; 2]) -> Option<Longhands> {
    let w = words(v);
    let first = w.first()?;
    let second = w.get(1).unwrap_or(first);
    (w.len() <= 2 && ok[0](first) && ok[1](second))
        .then(|| vec![one(names[0], first.clone()), one(names[1], second.clone())])
}

const ALIGN: &[&str] = &[
    "normal",
    "stretch",
    "start",
    "end",
    "flex-start",
    "flex-end",
    "center",
    "baseline",
];
const CONTENT: &[&str] = &[
    "normal",
    "start",
    "end",
    "flex-start",
    "flex-end",
    "center",
    "stretch",
    "space-between",
    "space-around",
    "space-evenly",
];

fn align(v: &str) -> bool {
    is(v, ALIGN)
}
fn align_self(v: &str) -> bool {
    v == "auto" || align(v)
}
fn content(v: &str) -> bool {
    is(v, CONTENT)
}
fn gap(v: &str) -> bool {
    v == "normal" || size(v)
}

/// The width of a border line; its words as CSS gives them.
pub fn line_width(v: &str) -> Option<String> {
    match v {
        "thin" => Some("1px".into()),
        "medium" => Some("3px".into()),
        "thick" => Some("5px".into()),
        _ => (length(v) && !below_zero(v)).then(|| v.to_string()),
    }
}

fn line_style(v: &str) -> bool {
    is(v, &["none", "hidden", "solid", "dashed", "dotted"])
}

const SIDES: [&str; 4] = ["top", "right", "bottom", "left"];

/// `<width> <style> <colour>` in any order, for the named sides.
fn border(v: &str, sides: &[&str]) -> Option<Longhands> {
    let (mut width, mut style, mut ink) = (None, None, None);
    let w = words(v);
    if w.is_empty() {
        return None;
    }
    for word in w {
        if line_style(&word) && style.is_none() {
            style = Some(word);
        } else if let Some(px) = line_width(&word).filter(|_| width.is_none()) {
            width = Some(px);
        } else if color(&word) && ink.is_none() {
            ink = Some(word);
        } else {
            return None;
        }
    }
    let mut out = Vec::new();
    for side in sides {
        out.push(one(
            &format!("border-{side}-width"),
            width.clone().unwrap_or("3px".into()),
        ));
        out.push(one(
            &format!("border-{side}-style"),
            style.clone().unwrap_or("none".into()),
        ));
        out.push(one(
            &format!("border-{side}-color"),
            ink.clone().unwrap_or("currentcolor".into()),
        ));
    }
    Some(out)
}

const CORNERS: [&str; 4] = [
    "border-top-left-radius",
    "border-top-right-radius",
    "border-bottom-right-radius",
    "border-bottom-left-radius",
];

fn flex(v: &str) -> Option<Longhands> {
    let set = |grow: &str, shrink: &str, basis: &str| {
        Some(vec![
            one("flex-grow", grow),
            one("flex-shrink", shrink),
            one("flex-basis", basis),
        ])
    };
    match v {
        "none" => return set("0", "0", "auto"),
        "auto" => return set("1", "1", "auto"),
        "initial" => return set("0", "1", "auto"),
        _ => {}
    }
    let w = words(v);
    let grow = |x: &str| number(x, 0.0, 1000.0);
    let basis = |x: &str| x == "auto" || size(x);
    match w.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [a] if grow(a) => set(a, "1", "0px"),
        [a] if basis(a) => set("1", "1", a),
        [a, b] if grow(a) && grow(b) => set(a, b, "0px"),
        [a, b] if grow(a) && basis(b) => set(a, "1", b),
        [a, b, c] if grow(a) && grow(b) && basis(c) => set(a, b, c),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Grid

fn min_track(v: &str) -> bool {
    is(v, &["auto", "min-content", "max-content"]) || size(v)
}

fn fraction(v: &str) -> bool {
    v.strip_suffix("fr").is_some_and(|n| number(n, 0.0, 1000.0))
}

fn track(v: &str) -> bool {
    if let Some(inner) = call(v, "minmax") {
        let p = commas(inner);
        return p.len() == 2 && min_track(&p[0]) && (min_track(&p[1]) || fraction(&p[1]));
    }
    min_track(v) || fraction(v)
}

/// The number of tracks of a track list; `None`: not one.
fn tracks(v: &str) -> Option<usize> {
    let mut count = 0usize;
    let mut auto_repeats = 0;
    let list = words(v);
    if list.is_empty() {
        return None;
    }
    for word in list {
        if let Some(inner) = call(&word, "repeat") {
            let (times, what) = inner.split_once(',')?;
            let what = words(what.trim());
            if what.is_empty() || !what.iter().all(|t| track(t)) {
                return None;
            }
            if is(times.trim(), &["auto-fill", "auto-fit"]) {
                // CSS needs a fixed size to know how many fit.
                let fixed = |t: &String| match call(t, "minmax") {
                    Some(inner) => commas(inner).iter().any(|p| size(p)),
                    None => size(t),
                };
                auto_repeats += 1;
                if auto_repeats > 1 || !what.iter().all(fixed) {
                    return None;
                }
                count += what.len();
            } else {
                let n: usize = times.trim().parse().ok().filter(|n| *n >= 1)?;
                count = count.saturating_add(n.saturating_mul(what.len()));
            }
        } else if track(&word) {
            count += 1;
        } else {
            return None;
        }
        if count > MAX_GRID_TRACKS {
            return None;
        }
    }
    Some(count)
}

fn grid_place(v: &str) -> bool {
    let limit = MAX_GRID_TRACKS as i32;
    v == "auto"
        || v.strip_prefix("span ").is_some_and(|n| whole(n, 1, limit))
        || (whole(v, -limit, limit) && v != "0")
}

fn grid_line(v: &str, names: [&str; 2]) -> Option<Longhands> {
    let (start, end) = match v.split_once('/') {
        Some((a, b)) => (a.trim(), b.trim()),
        None => (v, "auto"),
    };
    (grid_place(start) && grid_place(end)).then(|| vec![one(names[0], start), one(names[1], end)])
}

// ---------------------------------------------------------------------------
// Pictures behind a box

const POSITION_X: &[&str] = &["left", "center", "right"];
const POSITION_Y: &[&str] = &["top", "center", "bottom"];

/// A place in a box as `x y`, each a length or `%`.
pub fn position(v: &str) -> Option<(String, String)> {
    let share = |w: &str| match w {
        "left" | "top" => "0%".to_string(),
        "center" => "50%".to_string(),
        "right" | "bottom" => "100%".to_string(),
        other => other.to_string(),
    };
    let w = words(v);
    match w.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [a] if is(a, &["top", "bottom"]) => Some(("50%".into(), share(a))),
        [a] if is(a, POSITION_X) || lp(a) => Some((share(a), "50%".into())),
        [a, b] if (is(a, POSITION_X) || lp(a)) && (is(b, POSITION_Y) || lp(b)) => {
            Some((share(a), share(b)))
        }
        [a, b] if is(a, POSITION_Y) && is(b, POSITION_X) => Some((share(b), share(a))),
        _ => None,
    }
}

fn bg_size(v: &str) -> bool {
    if is(v, &["cover", "contain"]) {
        return true;
    }
    let w = words(v);
    (1..=2).contains(&w.len()) && w.iter().all(|x| x == "auto" || size(x))
}

fn bg_repeat(v: &str) -> bool {
    is(v, &["repeat", "no-repeat", "repeat-x", "repeat-y"])
}

/// One colour of a gradient, with an optional place in `%`.
fn gradient_stop(v: &str) -> bool {
    let w = words(v);
    match w.as_slice() {
        [c] => parse_color(c).is_some(),
        [c, p] => parse_color(c).is_some() && percent(p),
        _ => false,
    }
}

const TOWARDS: &[&str] = &[
    "to top",
    "to right",
    "to bottom",
    "to left",
    "to top right",
    "to right top",
    "to bottom right",
    "to right bottom",
    "to bottom left",
    "to left bottom",
    "to top left",
    "to left top",
];

/// The shape and centre of a radial gradient: (circle, x, y).
pub fn radial_shape(v: &str) -> Option<(bool, String, String)> {
    let (shape, at) = match v.split_once("at ") {
        Some((shape, at)) => (shape.trim(), at),
        None => (v, "center"),
    };
    let circle = match shape {
        "circle" => true,
        "" | "ellipse" => false,
        _ => return None,
    };
    let (x, y) = position(at)?;
    Some((circle, x, y))
}

fn picture(v: &str) -> bool {
    if v == "none" || v.starts_with("url(") {
        return true;
    }
    let (inner, first_ok): (&str, fn(&str) -> bool) =
        if let Some(inner) = call(v, "linear-gradient") {
            (inner, |f| {
                is(f, TOWARDS)
                    || f.strip_suffix("deg")
                        .is_some_and(|d| number(d, -3600.0, 3600.0))
            })
        } else if let Some(inner) = call(v, "radial-gradient") {
            (inner, |f| radial_shape(f).is_some())
        } else {
            return false;
        };
    let parts = commas(inner);
    let stops = if first_ok(&parts[0]) {
        &parts[1..]
    } else {
        &parts[..]
    };
    (2..=16).contains(&stops.len()) && stops.iter().all(|s| gradient_stop(s))
}

/// The most pictures one background may lay over each other.
const MAX_LAYERS: usize = 4;

fn layers(v: &str, ok: fn(&str) -> bool) -> bool {
    let list = commas(v);
    list.len() <= MAX_LAYERS && list.iter().all(|x| ok(x))
}

fn background(v: &str) -> Option<Longhands> {
    let list = commas(v);
    if list.len() > MAX_LAYERS {
        return None;
    }
    let (mut images, mut places, mut sizes, mut repeats) = (vec![], vec![], vec![], vec![]);
    let mut ink = None;
    for (i, layer) in list.iter().enumerate() {
        let (mut image, mut repeat) = (None, None);
        let (mut place, mut size): (Vec<String>, Vec<String>) = (vec![], vec![]);
        let mut in_size = false;
        let w = words(layer);
        if w.is_empty() {
            return None;
        }
        for word in w {
            if word == "/" {
                if place.is_empty() || in_size {
                    return None;
                }
                in_size = true;
            } else if in_size && size.len() < 2 && bg_size(&word) {
                size.push(word);
            } else if picture(&word) && image.is_none() {
                image = Some(word);
            } else if bg_repeat(&word) && repeat.is_none() {
                repeat = Some(word);
            } else if color(&word) && ink.is_none() && i + 1 == list.len() {
                ink = Some(word);
            } else if !in_size
                && place.len() < 2
                && (is(&word, POSITION_X) || is(&word, POSITION_Y) || lp(&word))
            {
                place.push(word);
            } else {
                return None;
            }
        }
        if in_size && !bg_size(&size.join(" ")) {
            return None;
        }
        let place = if place.is_empty() {
            "0% 0%".into()
        } else {
            place.join(" ")
        };
        position(&place)?;
        images.push(image.unwrap_or("none".into()));
        places.push(place);
        sizes.push(if size.is_empty() {
            "auto".into()
        } else {
            size.join(" ")
        });
        repeats.push(repeat.unwrap_or("repeat".into()));
    }
    Some(vec![
        one("background-color", ink.unwrap_or("transparent".into())),
        one("background-image", images.join(", ")),
        one("background-position", places.join(", ")),
        one("background-size", sizes.join(", ")),
        one("background-repeat", repeats.join(", ")),
    ])
}

fn shadow(v: &str) -> bool {
    if v == "none" {
        return true;
    }
    layers(v, |s| {
        let w = words(s);
        let colors = w.iter().filter(|x| parse_color(x).is_some()).count();
        let lengths = w.iter().filter(|x| length(x)).count();
        colors <= 1 && (2..=4).contains(&lengths) && colors + lengths == w.len()
    })
}

// ---------------------------------------------------------------------------
// Text

const FONTS: &[&str] = &["serif", "serif-display", "sans", "sans-serif", "system-ui"];

/// The first name of a font list that this login screen has.
pub fn font(v: &str) -> Option<&'static str> {
    commas(v).iter().find_map(|name| {
        let name = name.trim_matches('"');
        FONTS.iter().find(|f| **f == name).copied()
    })
}

/// `translate` as (x, y), each a length or `%` of the element's own box.
pub fn translate(v: &str) -> Option<(String, String)> {
    if v == "none" {
        return Some(("0".into(), "0".into()));
    }
    if let Some(x) = call(v, "translatex").filter(|x| lp(x)) {
        return Some((x.into(), "0".into()));
    }
    if let Some(y) = call(v, "translatey").filter(|y| lp(y)) {
        return Some(("0".into(), y.into()));
    }
    let parts = commas(call(v, "translate")?);
    match parts.as_slice() {
        [x] if lp(x) => Some((x.clone(), "0".into())),
        [x, y] if lp(x) && lp(y) => Some((x.clone(), y.clone())),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// The table

macro_rules! row {
    ($name:literal, $takes:expr, one $f:expr) => {
        Property {
            name: $name,
            takes: $takes,
            read: Read::One($f),
        }
    };
    ($name:literal, $takes:expr, many $f:expr) => {
        Property {
            name: $name,
            takes: $takes,
            read: Read::Many($f),
        }
    };
}

const SIZE: &str = "<length>, <percent>";
const SIZE_AUTO: &str = "<length>, <percent>, auto";
const SIGNED_AUTO: &str = "<length>, <percent> (also below zero), auto";
const ALIGN_TEXT: &str = "normal, stretch, start, end, flex-start, flex-end, center, baseline";
const SELF_TEXT: &str = "auto, normal, stretch, start, end, flex-start, flex-end, center, baseline";
const CONTENT_TEXT: &str = "normal, start, end, flex-start, flex-end, center, stretch, space-between, space-around, space-evenly";
const TRACKS_TEXT: &str = "a list of <length>, <percent>, <number>fr, auto, min-content, max-content, minmax(a, b), repeat(<count>, …), repeat(auto-fill or auto-fit, …) with a fixed size";
const LINE_TEXT: &str =
    "<width> <style> <colour> in any order; style is none, solid, dashed or dotted";
const PLACE_TEXT: &str = "auto, a line number, span <count>";

pub const PROPERTIES: &[Property] = &[
    // Display and box
    row!("display", "block, inline, inline-block, flex, inline-flex, grid, inline-grid, none", one |v| {
        is(v, &["block", "inline", "inline-block", "flex", "inline-flex", "grid", "inline-grid", "none"])
    }),
    row!("position", "static, relative, absolute", one |v| is(v, &["static", "relative", "absolute"])),
    row!("top", SIGNED_AUTO, one |v| v == "auto" || lp(v)),
    row!("right", SIGNED_AUTO, one |v| v == "auto" || lp(v)),
    row!("bottom", SIGNED_AUTO, one |v| v == "auto" || lp(v)),
    row!("left", SIGNED_AUTO, one |v| v == "auto" || lp(v)),
    row!("inset", "one to four of the values of `top`", many |v| four(v, SIDES, |x| x == "auto" || lp(x))),
    row!("z-index", "auto, a whole number", one |v| v == "auto" || whole(v, -10_000, 10_000)),
    row!("box-sizing", "border-box, content-box", one |v| is(v, &["border-box", "content-box"])),
    row!("width", SIZE_AUTO, one |v| v == "auto" || size(v)),
    row!("height", SIZE_AUTO, one |v| v == "auto" || size(v)),
    row!("min-width", SIZE_AUTO, one |v| v == "auto" || size(v)),
    row!("min-height", SIZE_AUTO, one |v| v == "auto" || size(v)),
    row!("max-width", "<length>, <percent>, none", one |v| v == "none" || size(v)),
    row!("max-height", "<length>, <percent>, none", one |v| v == "none" || size(v)),
    row!("margin", "one to four of <length>, <percent>, auto", many |v| {
        four(v, ["margin-top", "margin-right", "margin-bottom", "margin-left"], |x| x == "auto" || lp(x))
    }),
    row!("margin-top", SIGNED_AUTO, one |v| v == "auto" || lp(v)),
    row!("margin-right", SIGNED_AUTO, one |v| v == "auto" || lp(v)),
    row!("margin-bottom", SIGNED_AUTO, one |v| v == "auto" || lp(v)),
    row!("margin-left", SIGNED_AUTO, one |v| v == "auto" || lp(v)),
    row!("padding", "one to four of <length>, <percent>", many |v| {
        four(v, ["padding-top", "padding-right", "padding-bottom", "padding-left"], size)
    }),
    row!("padding-top", SIZE, one size),
    row!("padding-right", SIZE, one size),
    row!("padding-bottom", SIZE, one size),
    row!("padding-left", SIZE, one size),
    row!("overflow", "visible, hidden, clip", many |v| {
        is(v, &["visible", "hidden", "clip"]).then(|| vec![one("overflow-x", v), one("overflow-y", v)])
    }),
    row!("overflow-x", "visible, hidden, clip", one |v| is(v, &["visible", "hidden", "clip"])),
    row!("overflow-y", "visible, hidden, clip", one |v| is(v, &["visible", "hidden", "clip"])),
    row!("visibility", "visible, hidden", one |v| is(v, &["visible", "hidden"])),
    row!("opacity", "0 to 1, or <percent>", one |v| opacity(v).is_some()),
    row!("pointer-events", "auto, none", one |v| is(v, &["auto", "none"])),
    row!("aspect-ratio", "auto, <number>, <number> / <number>", one |v| v == "auto" || ratio(v).is_some()),
    row!("transform", "none, translate(x, y), translateX(x), translateY(y) with <length> or <percent>", one |v| {
        translate(v).is_some()
    }),
    // Flexbox
    row!("flex", "none, auto, <grow> <shrink> <basis>", many flex),
    row!("flex-direction", "row, row-reverse, column, column-reverse", one |v| {
        is(v, &["row", "row-reverse", "column", "column-reverse"])
    }),
    row!("flex-wrap", "nowrap, wrap, wrap-reverse", one |v| is(v, &["nowrap", "wrap", "wrap-reverse"])),
    row!("flex-grow", "<number>", one |v| number(v, 0.0, 1000.0)),
    row!("flex-shrink", "<number>", one |v| number(v, 0.0, 1000.0)),
    row!("flex-basis", SIZE_AUTO, one |v| v == "auto" || size(v)),
    row!("align-items", ALIGN_TEXT, one align),
    row!("align-self", SELF_TEXT, one align_self),
    row!("align-content", CONTENT_TEXT, one content),
    row!("justify-content", CONTENT_TEXT, one content),
    row!("justify-items", ALIGN_TEXT, one align),
    row!("justify-self", SELF_TEXT, one align_self),
    row!("place-items", "one or two of the values of `align-items`", many |v| {
        two(v, ["align-items", "justify-items"], [align, align])
    }),
    row!("place-content", "one or two of the values of `align-content`", many |v| {
        two(v, ["align-content", "justify-content"], [content, content])
    }),
    row!("place-self", "one or two of the values of `align-self`", many |v| {
        two(v, ["align-self", "justify-self"], [align_self, align_self])
    }),
    row!("gap", "one or two of normal, <length>, <percent>", many |v| two(v, ["row-gap", "column-gap"], [gap, gap])),
    row!("row-gap", "normal, <length>, <percent>", one gap),
    row!("column-gap", "normal, <length>, <percent>", one gap),
    row!("order", "a whole number", one |v| whole(v, -1000, 1000)),
    // Grid
    row!("grid-template-columns", TRACKS_TEXT, one |v| v == "none" || tracks(v).is_some()),
    row!("grid-template-rows", TRACKS_TEXT, one |v| v == "none" || tracks(v).is_some()),
    row!("grid-auto-columns", "a list of track sizes without `repeat()`", one |v| !v.contains("repeat(") && tracks(v).is_some()),
    row!("grid-auto-rows", "a list of track sizes without `repeat()`", one |v| !v.contains("repeat(") && tracks(v).is_some()),
    row!("grid-auto-flow", "row, column, dense, row dense, column dense", one |v| {
        is(v, &["row", "column", "dense", "row dense", "column dense"])
    }),
    row!("grid-column", "<start> / <end>, each auto, a line number or span <count>", many |v| {
        grid_line(v, ["grid-column-start", "grid-column-end"])
    }),
    row!("grid-column-start", PLACE_TEXT, one grid_place),
    row!("grid-column-end", PLACE_TEXT, one grid_place),
    row!("grid-row", "<start> / <end>, each auto, a line number or span <count>", many |v| {
        grid_line(v, ["grid-row-start", "grid-row-end"])
    }),
    row!("grid-row-start", PLACE_TEXT, one grid_place),
    row!("grid-row-end", PLACE_TEXT, one grid_place),
    // Background and borders
    row!("background", "<colour>, <picture>, <position> / <size>, <repeat>; up to 4 layers with commas, the colour in the last", many background),
    row!("background-color", "<colour>", one color),
    row!("background-image", "none, url(…), linear-gradient(…), radial-gradient(…); up to 4 with commas", one |v| layers(v, picture)),
    row!("background-size", "cover, contain, or one or two of auto, <length>, <percent>", one |v| layers(v, bg_size)),
    row!("background-position", "one or two of left, center, right, top, bottom, <length>, <percent>", one |v| {
        layers(v, |x| position(x).is_some())
    }),
    row!("background-repeat", "repeat, no-repeat, repeat-x, repeat-y", one |v| layers(v, bg_repeat)),
    row!("border", LINE_TEXT, many |v| border(v, &SIDES)),
    row!("border-top", LINE_TEXT, many |v| border(v, &["top"])),
    row!("border-right", LINE_TEXT, many |v| border(v, &["right"])),
    row!("border-bottom", LINE_TEXT, many |v| border(v, &["bottom"])),
    row!("border-left", LINE_TEXT, many |v| border(v, &["left"])),
    row!("border-width", "one to four of <length>, thin, medium, thick", many |v| {
        let set = four(
            v,
            ["border-top-width", "border-right-width", "border-bottom-width", "border-left-width"],
            |x| line_width(x).is_some(),
        )?;
        set.into_iter().map(|(n, x)| Some((n, line_width(&x)?))).collect()
    }),
    row!("border-style", "one to four of none, solid, dashed, dotted", many |v| {
        four(v, ["border-top-style", "border-right-style", "border-bottom-style", "border-left-style"], line_style)
    }),
    row!("border-color", "one to four of <colour>", many |v| {
        four(v, ["border-top-color", "border-right-color", "border-bottom-color", "border-left-color"], color)
    }),
    row!("border-radius", "one to four of <length>, <percent>", many |v| four(v, CORNERS, size)),
    row!("border-top-left-radius", SIZE, one size),
    row!("border-top-right-radius", SIZE, one size),
    row!("border-bottom-right-radius", SIZE, one size),
    row!("border-bottom-left-radius", SIZE, one size),
    row!("box-shadow", "none, or <x> <y> <blur> <spread> <colour>, up to 4 with commas (no `inset`)", one shadow),
    row!("object-fit", "fill, contain, cover", one |v| is(v, &["fill", "contain", "cover"])),
    // Text
    row!("color", "<colour>", one color),
    row!("font-family", "a list with at least one of serif, serif-display, sans, sans-serif, system-ui; other names are passed over", one |v| {
        font(v).is_some()
    }),
    row!("font-size", SIZE, one |v| {
        size(v) && parse_length_px(v, 16.0, 1920.0, 1080.0).is_none_or(|px| px <= MAX_FONT_PX)
    }),
    row!("font-weight", "normal, bold, 1 to 1000", one |v| is(v, &["normal", "bold"]) || whole(v, 1, 1000)),
    row!("font-style", "normal, italic", one |v| is(v, &["normal", "italic"])),
    row!("line-height", "normal, 0.5 to 5, <length>, <percent>", one |v| {
        v == "normal" || number(v, 0.5, 5.0) || (size(v) && num(v).is_none())
    }),
    row!("letter-spacing", "normal, <length>", one |v| v == "normal" || length(v)),
    row!("text-align", "start, end, left, right, center", one |v| is(v, &["start", "end", "left", "right", "center"])),
    row!("text-decoration", "none, underline", one |v| is(v, &["none", "underline"])),
    row!("text-transform", "none, uppercase, lowercase, capitalize", one |v| {
        is(v, &["none", "uppercase", "lowercase", "capitalize"])
    }),
    row!("white-space", "normal, nowrap, pre, pre-wrap, pre-line", one |v| {
        is(v, &["normal", "nowrap", "pre", "pre-wrap", "pre-line"])
    }),
    // Motion
    row!("animation", "none, or <name> <duration> <timing> <delay> <count> <direction> <fill>, up to 4 with commas", many motion::shorthand),
    row!("animation-name", "none, or names of `@keyframes`", one |v| layers(v, motion::name)),
    row!("animation-duration", "0s to 60s", one |v| layers(v, |x| motion::seconds(x).is_some_and(|s| (0.0..=motion::MAX_SECONDS).contains(&s)))),
    row!("animation-delay", "-60s to 60s", one |v| layers(v, |x| motion::seconds(x).is_some_and(|s| s.abs() <= motion::MAX_SECONDS))),
    row!("animation-timing-function", motion::TIMING_TEXT, one |v| layers(v, |x| motion::Timing::read(x).is_some())),
    row!("animation-iteration-count", "infinite, 0 to 1000", one |v| layers(v, |x| x == "infinite" || number(x, 0.0, 1000.0))),
    row!("animation-direction", "normal, reverse, alternate, alternate-reverse", one |v| layers(v, |x| is(x, motion::DIRECTIONS))),
    row!("animation-fill-mode", "none, forwards, backwards, both", one |v| layers(v, |x| is(x, motion::FILLS))),
];

pub fn opacity(v: &str) -> Option<f32> {
    let n = match v.strip_suffix('%') {
        Some(p) => num(p)? / 100.0,
        None => num(v)?,
    };
    (0.0..=1.0).contains(&n).then_some(n)
}

pub fn ratio(v: &str) -> Option<f32> {
    let r = match v.split_once('/') {
        Some((a, b)) => num(a.trim())? / num(b.trim())?,
        None => num(v)?,
    };
    (r.is_finite() && (0.01..=100.0).contains(&r)).then_some(r)
}

pub fn property(name: &str) -> Option<&'static Property> {
    PROPERTIES.iter().find(|p| p.name == name)
}

/// The longhands `name: value` sets; `None`: the value is not one it takes.
pub fn read(name: &str, value: &str) -> Option<Longhands> {
    let property = property(name)?;
    match property.read {
        Read::One(ok) => (is(value, &["inherit", "initial", "unset"]) || ok(value))
            .then(|| vec![one(name, value)]),
        Read::Many(split) => split(value),
    }
}

/// What a `--reclogin-*` property takes.
pub fn hook_ok(name: &str, value: &str) -> bool {
    if name == "--reclogin-radius" {
        parse_length_px(value, 16.0, 1920.0, 1080.0).is_some_and(|px| (0.0..=24.0).contains(&px))
    } else {
        parse_color(value).is_some()
    }
}

pub fn hook_takes(name: &str) -> &'static str {
    if name == "--reclogin-radius" {
        "a length from 0 to 24px"
    } else {
        "a colour"
    }
}

/// What the words in the table mean, for the guide.
pub fn legend() -> String {
    format!(
        "- `{LENGTH}`: `px`, `em`, `rem`, `vw`, `vh`, `vmin`, `vmax`, `0`, or `calc()`, `min()`, `max()`, `clamp()` of these without `%`; at most {MAX_LENGTH_PX:.0}px. `font-size` at most {MAX_FONT_PX:.0}px.\n\
         - `<percent>`: `50%`, on its own.\n\
         - `<colour>`: `#rgb`, `#rgba`, `#rrggbb`, `#rrggbbaa`, `rgb()`, `rgba()`, `hsl()`, `hsla()`, `transparent`, `currentcolor` (not in a gradient or shadow), or a CSS colour name.\n\
         - `<picture>`: `url(\"brand/<file>\")`, `url(\"assets/<file>\")`, `linear-gradient(<angle>deg or to <side>, <colour> <percent>, …)`, `radial-gradient(circle or ellipse at <position>, <colour> <percent>, …)` with 2 to 16 colours.\n\
         - `var(--name, <fallback>)` works in every value. `inherit`, `initial` and `unset` work on every property that is not a shorthand. A grid has at most {MAX_GRID_TRACKS} columns and {MAX_GRID_TRACKS} rows.\n"
    )
}
