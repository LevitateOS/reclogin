//! `@keyframes` and `animation`: what an animation changes at a moment, how
//! far it can ever move, and when it has come to rest.
//!
//! Only what does not touch the layout can move: opacity, `translate` and
//! colours. Every timing curve stays between its two keyframes, so the
//! keyframes themselves bound everything an animation can do, at any moment.

use std::collections::BTreeMap;

use super::css::{num, parse_color, parse_length_px, ComputedStyle, Rgba, Stylesheet};
use super::syntax::{call, commas, words};
use super::values::{self, Longhands};

/// Limits (H3).
pub const MAX_KEYFRAMES: usize = 24;
pub const MAX_STOPS: usize = 20;
pub const MAX_ANIMATED: usize = 24;
pub const MAX_SECONDS: f32 = 60.0;
/// Light and dark changing more often than this in a second can harm people
/// (WCAG 2.3.1: three flashes, so six changes).
pub const MAX_CHANGES_PER_SECOND: f32 = 6.0;
/// Movement that lasts longer needs a way to pause it (WCAG 2.2.2).
pub const LONG_SECONDS: f32 = 5.0;

/// The properties a keyframe may set.
pub const KEYFRAME_PROPERTIES: &[&str] = &[
    "opacity",
    "transform",
    "color",
    "background-color",
    "border-color",
];

pub const DIRECTIONS: &[&str] = &["normal", "reverse", "alternate", "alternate-reverse"];
pub const FILLS: &[&str] = &["none", "forwards", "backwards", "both"];
pub const TIMING_TEXT: &str = "linear, ease, ease-in, ease-out, ease-in-out, step-start, step-end, steps(<count>, start or end), cubic-bezier(x1, y1, x2, y2) with every number from 0 to 1";

#[derive(Debug, Clone)]
pub struct Keyframes {
    pub name: String,
    pub stops: Vec<Stop>,
    pub line: usize,
    pub column: usize,
}

#[derive(Debug, Clone)]
pub struct Stop {
    /// 0 to 1.
    pub at: f32,
    pub values: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Timing {
    Linear,
    Bezier(f32, f32, f32, f32),
    Steps(u32, bool),
}

impl Timing {
    pub fn read(v: &str) -> Option<Timing> {
        Some(match v {
            "linear" => Timing::Linear,
            "ease" => Timing::Bezier(0.25, 0.1, 0.25, 1.0),
            "ease-in" => Timing::Bezier(0.42, 0.0, 1.0, 1.0),
            "ease-out" => Timing::Bezier(0.0, 0.0, 0.58, 1.0),
            "ease-in-out" => Timing::Bezier(0.42, 0.0, 0.58, 1.0),
            "step-start" => Timing::Steps(1, true),
            "step-end" => Timing::Steps(1, false),
            _ => {
                if let Some(inner) = call(v, "steps") {
                    let p = commas(inner);
                    let n = p[0].parse::<u32>().ok().filter(|n| (1..=100).contains(n))?;
                    let start = match p.get(1).map(String::as_str) {
                        None | Some("end" | "jump-end") => false,
                        Some("start" | "jump-start") => true,
                        _ => return None,
                    };
                    return (p.len() <= 2).then_some(Timing::Steps(n, start));
                }
                let p: Vec<f32> = commas(call(v, "cubic-bezier")?)
                    .iter()
                    .map(|n| num(n).filter(|n| (0.0..=1.0).contains(n)))
                    .collect::<Option<_>>()?;
                let [a, b, c, d] = p[..] else { return None };
                Timing::Bezier(a, b, c, d)
            }
        })
    }

    /// 0 to 1 in, 0 to 1 out.
    fn ease(self, p: f32) -> f32 {
        let p = p.clamp(0.0, 1.0);
        match self {
            Timing::Linear => p,
            Timing::Steps(n, start) => {
                let n = n as f32;
                (((p * n).floor() + f32::from(u8::from(start))) / n).min(1.0)
            }
            Timing::Bezier(x1, y1, x2, y2) => {
                let at = |a: f32, b: f32, t: f32| {
                    let u = 1.0 - t;
                    3.0 * u * u * t * a + 3.0 * u * t * t * b + t * t * t
                };
                let (mut lo, mut hi) = (0.0f32, 1.0f32);
                for _ in 0..20 {
                    let mid = (lo + hi) / 2.0;
                    if at(x1, x2, mid) < p {
                        lo = mid;
                    } else {
                        hi = mid;
                    }
                }
                at(y1, y2, (lo + hi) / 2.0).clamp(0.0, 1.0)
            }
        }
    }
}

pub fn seconds(v: &str) -> Option<f32> {
    if let Some(ms) = v.strip_suffix("ms") {
        return num(ms).map(|n| n / 1000.0);
    }
    v.strip_suffix('s').and_then(num)
}

fn count(v: &str) -> bool {
    v == "infinite" || num(v).is_some_and(|n| (0.0..=1000.0).contains(&n))
}

/// `none`, or a name `@keyframes` may have.
pub fn name(v: &str) -> bool {
    v == "none" || keyframes_name(v)
}

pub fn keyframes_name(v: &str) -> bool {
    !v.is_empty()
        && !v.starts_with(|c: char| c.is_ascii_digit())
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        && !DIRECTIONS.contains(&v)
        && !FILLS.contains(&v)
        && !matches!(v, "infinite" | "inherit" | "initial" | "unset")
        && Timing::read(v).is_none()
}

pub fn shorthand(v: &str) -> Option<Longhands> {
    let list = commas(v);
    if list.len() > 4 {
        return None;
    }
    let mut out: [Vec<String>; 7] = Default::default();
    for item in &list {
        let mut set: [Option<String>; 7] = Default::default();
        for word in words(item) {
            // In the order of the longhands below; a second time is the delay.
            let slot = if seconds(&word).is_some() {
                if set[1].is_none() {
                    1
                } else {
                    2
                }
            } else if Timing::read(&word).is_some() {
                3
            } else if count(&word) {
                4
            } else if DIRECTIONS.contains(&word.as_str()) {
                5
            } else if FILLS.contains(&word.as_str()) && word != "none" {
                6
            } else if name(&word) {
                0
            } else {
                return None;
            };
            if set[slot].replace(word).is_some() {
                return None;
            }
        }
        let first = ["none", "0s", "0s", "ease", "1", "normal", "none"];
        for (i, value) in set.into_iter().enumerate() {
            out[i].push(value.unwrap_or(first[i].into()));
        }
    }
    let names = [
        "animation-name",
        "animation-duration",
        "animation-delay",
        "animation-timing-function",
        "animation-iteration-count",
        "animation-direction",
        "animation-fill-mode",
    ];
    let longhands: Longhands = names
        .iter()
        .zip(out)
        .map(|(n, list)| (n.to_string(), list.join(", ")))
        .collect();
    longhands
        .iter()
        .all(|(n, value)| values::read(n, value).is_some())
        .then_some(longhands)
}

/// When a frame is drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Moment {
    /// Seconds since the page came on the screen.
    At(f32),
    /// Everything has come to rest: a finished animation at its end, an
    /// endless one as if it was not there.
    Rest,
}

/// A distance as pixels and as a share of the element's own box.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Distance {
    pub px: f32,
    pub share: f32,
}

impl Distance {
    fn read(v: &str, fs: f32, vw: f32, vh: f32) -> Option<Distance> {
        if let Some(p) = v.strip_suffix('%') {
            return Some(Distance {
                px: 0.0,
                share: num(p)? / 100.0,
            });
        }
        Some(Distance {
            px: parse_length_px(v, fs, vw, vh)?,
            share: 0.0,
        })
    }

    pub fn of(self, side: f32) -> f32 {
        self.px + self.share * side
    }
}

pub type Offset = (Distance, Distance);

/// `transform` of an element.
pub fn offset(v: &str, fs: f32, vw: f32, vh: f32) -> Option<Offset> {
    let (x, y) = values::translate(v)?;
    Some((
        Distance::read(&x, fs, vw, vh)?,
        Distance::read(&y, fs, vw, vh)?,
    ))
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Value {
    Opacity(f32),
    Move(Offset),
    Ink(Rgba),
}

fn mix(a: Value, b: Value, p: f32) -> Value {
    let l = |a: f32, b: f32| a + (b - a) * p;
    let d = |a: Distance, b: Distance| Distance {
        px: l(a.px, b.px),
        share: l(a.share, b.share),
    };
    match (a, b) {
        (Value::Opacity(a), Value::Opacity(b)) => Value::Opacity(l(a, b)),
        (Value::Move(a), Value::Move(b)) => Value::Move((d(a.0, b.0), d(a.1, b.1))),
        (Value::Ink(a), Value::Ink(b)) => {
            let alpha = l(f32::from(a.a), f32::from(b.a));
            let c = |x: u8, y: u8| {
                if alpha <= 0.0 {
                    return 0;
                }
                let v = l(f32::from(x) * f32::from(a.a), f32::from(y) * f32::from(b.a));
                (v / alpha).round().clamp(0.0, 255.0) as u8
            };
            Value::Ink(Rgba {
                r: c(a.r, b.r),
                g: c(a.g, b.g),
                b: c(a.b, b.b),
                a: alpha.round() as u8,
            })
        }
        _ => b,
    }
}

struct Run {
    duration: f32,
    delay: f32,
    /// `None`: endless.
    count: Option<f32>,
    timing: Timing,
    direction: String,
    fill: String,
    /// The values of each property, by place; both ends are always there.
    tracks: Vec<(&'static str, Vec<(f32, Value)>)>,
}

/// The animations of one element, with its own values filled in.
pub struct Motion {
    runs: Vec<Run>,
    /// The moment it is at, counted from when its element came on the screen.
    pub now: Moment,
}

/// What the animations change at a moment.
#[derive(Debug, Clone, Default)]
pub struct Sample {
    pub opacity: Option<f32>,
    pub offset: Option<Offset>,
    pub color: Option<Rgba>,
    pub background: Option<Rgba>,
    pub border: Option<Rgba>,
    /// Seconds until the picture changes again; `None`: at rest.
    pub next: Option<f32>,
}

impl Motion {
    /// The animations `style` asks for; `None`: none.
    pub fn of(style: &ComputedStyle, sheet: &Stylesheet, vw: f32, vh: f32) -> Option<Motion> {
        let list = |prop: &str, first: &str| commas(style.get(prop).unwrap_or(first));
        let names = list("animation-name", "none");
        if names.iter().all(|n| n == "none") {
            return None;
        }
        let lists = [
            list("animation-duration", "0s"),
            list("animation-delay", "0s"),
            list("animation-timing-function", "ease"),
            list("animation-iteration-count", "1"),
            list("animation-direction", "normal"),
            list("animation-fill-mode", "none"),
        ];
        let fs = style.font_size.unwrap_or(16.0);
        let mut runs = Vec::new();
        for (i, name) in names.iter().enumerate() {
            let Some(frames) = sheet.keyframes.iter().find(|k| k.name == *name) else {
                continue;
            };
            let at = |n: usize| lists[n][i % lists[n].len()].as_str();
            let mut tracks = Vec::new();
            for prop in KEYFRAME_PROPERTIES {
                let read = |v: &str| -> Option<Value> {
                    let v = super::css::resolve_vars(v, &style.vars, 0);
                    Some(match *prop {
                        "opacity" => Value::Opacity(values::opacity(&v)?),
                        "transform" => Value::Move(offset(&v, fs, vw, vh)?),
                        _ => Value::Ink(if v == "currentcolor" {
                            style.color?
                        } else {
                            parse_color(&v)?
                        }),
                    })
                };
                let mut points: Vec<(f32, Value)> = frames
                    .stops
                    .iter()
                    .filter_map(|s| Some((s.at, read(s.values.get(*prop)?)?)))
                    .collect();
                if points.is_empty() {
                    continue;
                }
                let base = match *prop {
                    "opacity" => Value::Opacity(style.opacity.unwrap_or(1.0)),
                    "transform" => Value::Move(style.offset(vw, vh)),
                    "color" => Value::Ink(style.color.unwrap_or(Rgba::rgb(255, 255, 255))),
                    "background-color" => {
                        Value::Ink(style.background_color.unwrap_or(Rgba::TRANSPARENT))
                    }
                    _ => Value::Ink(
                        style
                            .get("border-top-color")
                            .and_then(parse_color)
                            .unwrap_or(Rgba::TRANSPARENT),
                    ),
                };
                if points[0].0 > 0.0 {
                    points.insert(0, (0.0, base));
                }
                if points.last().is_some_and(|(p, _)| *p < 1.0) {
                    points.push((1.0, base));
                }
                tracks.push((*prop, points));
            }
            if tracks.is_empty() {
                continue;
            }
            runs.push(Run {
                duration: seconds(at(0)).unwrap_or(0.0),
                delay: seconds(at(1)).unwrap_or(0.0),
                timing: Timing::read(at(2)).unwrap_or(Timing::Linear),
                count: num(at(3)),
                direction: at(4).to_string(),
                fill: at(5).to_string(),
                tracks,
            });
        }
        (!runs.is_empty()).then_some(Motion {
            runs,
            now: Moment::Rest,
        })
    }

    pub fn sample(&self, moment: Moment) -> Sample {
        let mut out = Sample::default();
        for run in &self.runs {
            let (progress, next) = run.progress(moment);
            if let Some(next) = next {
                out.next = Some(out.next.map_or(next, |n: f32| n.min(next)));
            }
            let Some(p) = progress else { continue };
            for (prop, points) in &run.tracks {
                let after = points.iter().position(|(at, _)| *at > p);
                let value = match after {
                    None => points[points.len() - 1].1,
                    Some(0) => points[0].1,
                    Some(i) => {
                        let (a, b) = (points[i - 1], points[i]);
                        mix(a.1, b.1, run.timing.ease((p - a.0) / (b.0 - a.0)))
                    }
                };
                match (*prop, value) {
                    (_, Value::Opacity(o)) => out.opacity = Some(o),
                    (_, Value::Move(m)) => out.offset = Some(m),
                    ("color", Value::Ink(c)) => out.color = Some(c),
                    ("background-color", Value::Ink(c)) => out.background = Some(c),
                    (_, Value::Ink(c)) => out.border = Some(c),
                }
            }
        }
        out
    }

    /// Everywhere the element can be, as the extent of its offset from its
    /// place in the layout: (left, top, right, bottom).
    pub fn reach(&self, base: Offset, w: f32, h: f32) -> (f32, f32, f32, f32) {
        let (x, y) = (base.0.of(w), base.1.of(h));
        let mut r = (x, y, x, y);
        for value in self.values() {
            if let Value::Move((dx, dy)) = value {
                let (x, y) = (dx.of(w), dy.of(h));
                r = (r.0.min(x), r.1.min(y), r.2.max(x), r.3.max(y));
            }
        }
        r
    }

    pub fn moves(&self) -> bool {
        self.values().any(|v| matches!(v, Value::Move(_)))
    }

    pub fn only_fades(&self) -> bool {
        self.values().all(|v| matches!(v, Value::Opacity(_)))
    }

    /// The highest opacity it ever reaches, if it sets one.
    pub fn most_opaque(&self) -> Option<f32> {
        self.values()
            .filter_map(|v| match v {
                Value::Opacity(o) => Some(o),
                _ => None,
            })
            .reduce(f32::max)
    }

    fn values(&self) -> impl Iterator<Item = Value> + '_ {
        self.runs
            .iter()
            .flat_map(|r| &r.tracks)
            .flat_map(|(_, points)| points.iter().map(|(_, v)| *v))
    }

    /// Changes of light in a second, when there are enough to be flashes.
    pub fn flashes(&self) -> Option<f32> {
        self.runs
            .iter()
            .flat_map(|r| {
                r.tracks.iter().filter_map(|(prop, points)| {
                    if *prop == "transform" {
                        return None;
                    }
                    let turns = points.windows(2).filter(|w| w[0].1 != w[1].1).count();
                    let back = !r.direction.starts_with("alternate")
                        && points.first().map(|p| p.1) != points.last().map(|p| p.1);
                    let one = (turns + usize::from(back)) as f32;
                    let all = r.count.map_or(f32::INFINITY, |n| n * one);
                    (all > 6.0).then(|| one / r.duration.max(0.001))
                })
            })
            .reduce(f32::max)
            .filter(|n| *n > MAX_CHANGES_PER_SECOND)
    }

    /// Seconds until it rests; infinite when it never does.
    pub fn lasts(&self) -> f32 {
        self.runs
            .iter()
            .map(|r| r.delay.max(0.0) + r.count.map_or(f32::INFINITY, |n| n * r.duration))
            .fold(0.0, f32::max)
    }
}

impl Run {
    /// The place between the first and last keyframe, and the seconds until
    /// that changes.
    fn progress(&self, moment: Moment) -> (Option<f32>, Option<f32>) {
        let total = self.count.map_or(f32::INFINITY, |n| n * self.duration);
        let endless = self.duration > 0.0 && total.is_infinite();
        let local = match moment {
            Moment::Rest if endless => return (None, None),
            Moment::Rest => f32::INFINITY,
            Moment::At(t) => t - self.delay,
        };
        let turned = |round: f32, p: f32| {
            let odd = round.rem_euclid(2.0) >= 1.0;
            let back = match self.direction.as_str() {
                "reverse" => true,
                "alternate" => odd,
                "alternate-reverse" => !odd,
                _ => false,
            };
            if back {
                1.0 - p
            } else {
                p
            }
        };
        if local < 0.0 {
            let filled = matches!(self.fill.as_str(), "backwards" | "both");
            return (filled.then(|| turned(0.0, 0.0)), Some(-local));
        }
        if self.duration <= 0.0 || local >= total {
            if !matches!(self.fill.as_str(), "forwards" | "both") {
                return (None, None);
            }
            let n = self.count.unwrap_or(1.0);
            let part = n.fract();
            let (round, p) = if n <= 0.0 {
                (0.0, 0.0)
            } else if part > 0.0 {
                (n.floor(), part)
            } else {
                (n - 1.0, 1.0)
            };
            return (Some(turned(round, p)), None);
        }
        let rounds = local / self.duration;
        (Some(turned(rounds.floor(), rounds.fract())), Some(0.0))
    }
}
