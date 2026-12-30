//! From the elements and styles of an Agent Page to boxes on the screen:
//! the layout tree (`taffy`), and for every box its place, clip, opacity and
//! order of painting at a moment. The renderer and the check both use it, so
//! what is checked is what is drawn.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use taffy::geometry::{Line, Point, Rect as TaffyRect, Size as TaffySize};
use taffy::prelude::{TaffyAuto, TaffyMaxContent, TaffyMinContent};
use taffy::style::{
    AlignItems, AvailableSpace, BoxSizing, Dimension, Direction, Display, FlexDirection, FlexWrap,
    GridAutoFlow, GridPlacement, GridTemplateComponent, JustifyContent, LengthPercentage,
    LengthPercentageAuto, MaxTrackSizingFunction, MinTrackSizingFunction, Overflow, Position,
    RepetitionCount, Style as TaffyStyle, TrackSizingFunction,
};
use taffy::style_helpers::{fr, length, percent, repeat};
use taffy::{NodeId, TaffyTree};

use super::css::{num, parse_length_px, resolve_style, ComputedStyle, Env, Rgba, Stylesheet};
use super::html::{plan_table, Element, HtmlDoc, Node};
use super::motion::{Moment, Motion, Offset};
use super::syntax::{call, commas, words};
use super::values;

pub type Rect = (f32, f32, f32, f32);

/// What the person did on the page, and when it is looked at.
#[derive(Debug, Clone, PartialEq)]
pub struct PageView {
    /// The `<details>` that are open, by [`Element::uid`].
    pub open: BTreeSet<usize>,
    /// How far boxes with `overflow: hidden` are scrolled by a link.
    pub scroll: BTreeMap<usize, (f32, f32)>,
    pub moment: Moment,
    /// The person prefers less movement.
    pub reduced: bool,
    /// The summary or link that has the focus.
    pub focus: Option<usize>,
    /// When the animations of each element began, by [`Element::uid`], with
    /// their names: they start when the element comes on the screen. `None`:
    /// all at 0.
    pub since: Option<Playing>,
}

pub type Playing = BTreeMap<usize, (String, f32)>;

impl PageView {
    /// The page as it first comes on the screen.
    pub fn first(doc: &HtmlDoc, reduced: bool) -> PageView {
        let mut open = BTreeSet::new();
        each(doc, &mut |el| {
            if el.tag == "details" && el.attrs.contains_key("open") {
                open.insert(el.uid);
            }
        });
        PageView {
            open,
            scroll: BTreeMap::new(),
            moment: Moment::Rest,
            reduced,
            focus: None,
            since: None,
        }
    }
}

pub fn each<'a>(doc: &'a HtmlDoc, f: &mut dyn FnMut(&'a Element)) {
    for node in &doc.roots {
        if let Node::Element(el) = node {
            el.walk(f);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxKind {
    Element,
    Text,
    Image,
    Svg,
    Slot,
    /// The arrow of a `<summary>`; open or closed.
    Marker(bool),
}

/// A piece of text with one style, inside a paragraph.
pub struct Run {
    pub text: String,
    pub style: ComputedStyle,
    /// The element that holds the text, and which child of it this is.
    pub from: (usize, usize),
    pub link: Option<usize>,
}

pub struct BoxRecord {
    pub uid: usize,
    pub tag: String,
    pub kind: BoxKind,
    pub style: ComputedStyle,
    pub runs: Vec<Run>,
    pub img_src: Option<String>,
    pub slot_name: Option<String>,
    pub svg_key: Option<(usize, usize)>,
    pub line: usize,
    pub column: usize,
    pub parent: Option<usize>,
    pub motion: Option<Motion>,
    /// Takes no more room than its longest word (a table's caption).
    narrow: bool,
    /// A new stacking context, and its place in the one above.
    context: bool,
    positioned: bool,
    z: i32,
    offset: Offset,
}

impl BoxRecord {
    pub fn visible(&self) -> bool {
        self.style.visibility.as_deref() != Some("hidden")
    }

    pub fn wraps(&self) -> bool {
        !matches!(self.style.get("white-space"), Some("nowrap" | "pre"))
    }

    pub fn paints_box(&self) -> bool {
        self.style.background_color.is_some_and(|c| c.a > 0)
            || self.has_picture()
            || self.style.get("box-shadow").is_some_and(|s| s != "none")
            || SIDES
                .iter()
                .any(|s| border_width(&self.style, s, 0.0, 0.0) > 0.0)
    }

    pub fn has_picture(&self) -> bool {
        self.style
            .get("background-image")
            .is_some_and(|v| commas(v).iter().any(|l| l != "none"))
    }

    pub fn has_opaque_background(&self, effective_opacity: f32) -> bool {
        effective_opacity >= 0.4
            && (self.style.background_color.is_some_and(|bg| bg.a >= 160) || self.has_picture())
    }
}

/// A box on the screen.
#[derive(Debug, Clone)]
pub struct Item {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub clip: Option<Rect>,
    pub opacity: f32,
    /// Everywhere it can be while the animations run.
    pub reach: Rect,
    /// It or something it is in has an animation.
    pub animated: bool,
    /// The edges of what is in it, for scrolling: left, top, right, bottom.
    pub content: Rect,
    pub scrolled: (f32, f32),
    key: Vec<(i32, u8, usize)>,
    /// Without boxes that belong to no element (a table row's cells are
    /// inside the row for effects, not for layout).
    placed: bool,
}

impl Item {
    /// Whether the page's own order puts `other` over this one.
    pub fn is_below(&self, other: &Item) -> bool {
        other.placed && self.key < other.key
    }
}

pub struct Scene {
    pub records: Vec<BoxRecord>,
    /// One for each record.
    pub items: Vec<Item>,
    /// Records in the order they are painted; slots come last, so nothing on
    /// the page can ever be above one.
    pub order: Vec<usize>,
    /// Seconds until an animation changes the picture.
    pub next: Option<f32>,
    /// When each animation of this picture began.
    pub playing: Playing,
}

/// The size of a leaf, and its baseline.
pub type Measured = (TaffySize<f32>, Option<f32>);

pub struct Build<'a> {
    pub doc: &'a HtmlDoc,
    pub sheet: &'a Stylesheet,
    pub vw: f32,
    pub vh: f32,
    /// As [`Env::zoom`].
    pub zoom: f32,
    pub root: &'a BTreeMap<String, String>,
    pub view: &'a PageView,
}

/// The size of a text, picture or slot: its box, the sides that are known,
/// and the room there is.
pub type Measure<'a> =
    dyn FnMut(&BoxRecord, TaffySize<Option<f32>>, TaffySize<AvailableSpace>) -> Measured + 'a;

pub fn scene(build: &Build, measure: &mut Measure) -> Result<Scene> {
    let env = Env {
        vw: build.vw,
        vh: build.vh,
        zoom: build.zoom,
        reduced: build.view.reduced,
        root: build.root,
        open: &build.view.open,
    };
    let mut b = Builder {
        tree: TaffyTree::new(),
        records: Vec::new(),
        env,
        sheet: build.sheet,
        moment: if build.view.reduced {
            Moment::Rest
        } else {
            build.view.moment
        },
        next: None,
        since: build.view.since.as_ref(),
        playing: Playing::new(),
    };
    let screen = TaffySize {
        width: Dimension::length(build.vw),
        height: Dimension::length(build.vh),
    };
    let root = b.tree.new_leaf(TaffyStyle {
        display: Display::Block,
        position: Position::Relative,
        size: screen,
        ..Default::default()
    })?;
    for node in &build.doc.roots {
        if let Node::Element(el) = node {
            if let Some(id) = b.element(el, &[], None, Parent::Block)? {
                b.tree.add_child(root, id)?;
            }
        }
    }
    let Builder {
        mut tree,
        records,
        next,
        playing,
        ..
    } = b;
    let available = TaffySize {
        width: AvailableSpace::Definite(build.vw),
        height: AvailableSpace::Definite(build.vh),
    };
    tree.compute_layout_with_measure(root, available, |inputs, _, context, _| {
        let Some(i) = context else {
            return taffy::LayoutOutput::from_outer_size(TaffySize {
                width: inputs.known_dimensions.width.unwrap_or(0.0),
                height: inputs.known_dimensions.height.unwrap_or(0.0),
            });
        };
        let (size, baseline) = measure(
            &records[*i],
            inputs.known_dimensions,
            inputs.available_space,
        );
        match baseline {
            Some(y) => taffy::LayoutOutput::from_sizes_and_baselines(
                size,
                taffy::ScrollableOverflow::ZERO,
                taffy::Baselines::from_first(Some(y)),
            ),
            None => taffy::LayoutOutput::from_outer_size(size),
        }
    })?;

    let mut places: Vec<Option<(Rect, Rect)>> = Vec::new();
    places.resize_with(records.len(), || None);
    for child in tree.children(root)? {
        place(&tree, child, 0.0, 0.0, &mut places)?;
    }
    Ok(Scene {
        playing,
        ..effects(records, places, build, next)
    })
}

fn place(
    tree: &TaffyTree<usize>,
    node: NodeId,
    px: f32,
    py: f32,
    out: &mut [Option<(Rect, Rect)>],
) -> Result<()> {
    let layout = tree.layout(node)?;
    let (x, y) = (px + layout.location.x, py + layout.location.y);
    if let Some(i) = tree.get_node_context(node) {
        out[*i] = Some(((x, y, layout.size.width, layout.size.height), {
            let all = layout.scrollable_overflow_rect.rect();
            let b = layout.border;
            (
                all.left,
                all.top,
                all.right + b.left + b.right,
                all.bottom + b.top + b.bottom,
            )
        }));
    }
    for child in tree.children(node)? {
        place(tree, child, x, y, out)?;
    }
    Ok(())
}

/// What passes from an element to what is in it.
struct Effect {
    dx: f32,
    dy: f32,
    clip: Option<Rect>,
    opacity: f32,
    /// How far animations above can take it: left, top, right, bottom.
    sweep: Rect,
    animated: bool,
    /// The painting order of what is in the flow, and of what is positioned.
    flow: Vec<(i32, u8, usize)>,
    context: Vec<(i32, u8, usize)>,
}

fn effects(
    records: Vec<BoxRecord>,
    places: Vec<Option<(Rect, Rect)>>,
    build: &Build,
    next: Option<f32>,
) -> Scene {
    let mut items: Vec<Item> = Vec::with_capacity(records.len());
    let mut effects: Vec<Effect> = Vec::with_capacity(records.len());
    let top = Effect {
        dx: 0.0,
        dy: 0.0,
        clip: None,
        opacity: 1.0,
        sweep: (0.0, 0.0, 0.0, 0.0),
        animated: false,
        flow: Vec::new(),
        context: Vec::new(),
    };
    for (i, rec) in records.iter().enumerate() {
        let up = rec.parent.map_or(&top, |p| &effects[p]);
        let ((bx, by, w, h), content) = places[i].unwrap_or_default();
        let (ox, oy) = (rec.offset.0.of(w), rec.offset.1.of(h));
        let (dx, dy) = (up.dx + ox, up.dy + oy);
        let (x, y) = (bx + dx, by + dy);
        let own = match &rec.motion {
            Some(motion) if !build.view.reduced => {
                motion.reach(rec.style.offset(build.vw, build.vh), w, h)
            }
            _ => (ox, oy, ox, oy),
        };
        let sweep = (
            up.sweep.0 + own.0,
            up.sweep.1 + own.1,
            up.sweep.2 + own.2,
            up.sweep.3 + own.3,
        );
        let reach = (
            bx + sweep.0,
            by + sweep.1,
            w + sweep.2 - sweep.0,
            h + sweep.3 - sweep.1,
        );
        let opacity = up.opacity
            * if rec.kind == BoxKind::Text {
                1.0
            } else {
                rec.style.opacity.unwrap_or(1.0)
            };
        let animated = up.animated || rec.motion.is_some();
        let extend = |base: &[(i32, u8, usize)], z: i32, layer: u8| {
            let mut key = base.to_vec();
            key.push((z, layer, i));
            key
        };
        let (key, flow, context) = if rec.context {
            let key = extend(&up.context, rec.z, 1);
            (key.clone(), key.clone(), key)
        } else if rec.positioned {
            let key = extend(&up.context, 0, 1);
            (key.clone(), key, up.context.clone())
        } else {
            (extend(&up.flow, 0, 0), up.flow.clone(), up.context.clone())
        };
        let hides = |prop: &str| matches!(rec.style.get(prop), Some("hidden" | "clip"));
        let (hide_x, hide_y) = (hides("overflow-x"), hides("overflow-y"));
        let mut clip = up.clip;
        if (hide_x || hide_y) && rec.kind == BoxKind::Element {
            let wide = 100_000.0;
            let own = (
                if hide_x { x } else { -wide },
                if hide_y { y } else { -wide },
                if hide_x { w } else { 2.0 * wide },
                if hide_y { h } else { 2.0 * wide },
            );
            clip = Some(clip.map_or(own, |c| intersect(c, own)));
        }
        let scrolled = build
            .view
            .scroll
            .get(&rec.uid)
            .filter(|_| rec.kind == BoxKind::Element);
        let (sx, sy) = scrolled.map_or((0.0, 0.0), |s| {
            (
                scroll_limit(hide_x, s.0, content.0, content.2, w),
                scroll_limit(hide_y, s.1, content.1, content.3, h),
            )
        });
        items.push(Item {
            x,
            y,
            w,
            h,
            clip: up.clip,
            opacity,
            reach,
            animated,
            content,
            scrolled: (sx, sy),
            key,
            placed: places[i].is_some(),
        });
        effects.push(Effect {
            dx: dx - sx,
            dy: dy - sy,
            clip,
            opacity,
            sweep: (sweep.0 - sx, sweep.1 - sy, sweep.2 - sx, sweep.3 - sy),
            animated,
            flow,
            context,
        });
    }
    let mut order: Vec<usize> = (0..records.len()).filter(|i| items[*i].placed).collect();
    order.sort_by(|a, b| {
        let slot = |i: usize| records[i].kind == BoxKind::Slot;
        (slot(*a), &items[*a].key).cmp(&(slot(*b), &items[*b].key))
    });
    Scene {
        records,
        items,
        order,
        next,
        playing: Playing::new(),
    }
}

/// How far a box may be scrolled: not past what is in it.
fn scroll_limit(hides: bool, by: f32, from: f32, to: f32, side: f32) -> f32 {
    if hides {
        by.clamp(from.min(0.0), (to - side).max(0.0))
    } else {
        0.0
    }
}

pub fn intersect(a: Rect, b: Rect) -> Rect {
    let x0 = a.0.max(b.0);
    let y0 = a.1.max(b.1);
    let x1 = (a.0 + a.2).min(b.0 + b.2);
    let y1 = (a.1 + a.3).min(b.1 + b.3);
    (x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
}

impl Scene {
    /// Whether `above` is `below` or something `below` is in.
    pub fn is_in(&self, below: usize, above: usize) -> bool {
        let mut at = Some(below);
        while let Some(i) = at {
            if i == above {
                return true;
            }
            at = self.records[i].parent;
        }
        false
    }

    pub fn element(&self, uid: usize) -> Option<usize> {
        self.records
            .iter()
            .position(|r| r.uid == uid && !matches!(r.kind, BoxKind::Text | BoxKind::Marker(_)))
    }

    /// The part of a box that is not cut off, on a screen of this size.
    pub fn seen(&self, i: usize, vw: f32, vh: f32) -> Rect {
        let item = &self.items[i];
        let screen = intersect((0.0, 0.0, vw, vh), (item.x, item.y, item.w, item.h));
        item.clip.map_or(screen, |c| intersect(c, screen))
    }

    /// How boxes must be scrolled to bring the element `uid` into view.
    /// Boxes with a slot in them never move.
    pub fn scroll_to(&self, doc: &HtmlDoc, uid: usize, scroll: &mut BTreeMap<usize, (f32, f32)>) {
        // Inline text has no box of its own: use the paragraph it is in.
        let Some(target) = self.element(uid).or_else(|| {
            self.records.iter().position(|r| {
                r.runs
                    .iter()
                    .any(|run| run.from.0 == uid || run.link == Some(uid))
            })
        }) else {
            return;
        };
        let t = &self.items[target];
        let (mut x, mut y) = (t.x, t.y);
        let mut with_slot = BTreeSet::new();
        each(doc, &mut |el| {
            if el.contains_slot() {
                with_slot.insert(el.uid);
            }
        });
        let mut at = self.records[target].parent;
        while let Some(i) = at {
            let (rec, item) = (&self.records[i], &self.items[i]);
            at = rec.parent;
            if rec.kind != BoxKind::Element || with_slot.contains(&rec.uid) {
                continue;
            }
            let hides = |prop: &str| matches!(rec.style.get(prop), Some("hidden" | "clip"));
            // The least movement that shows all of it, or its start.
            let shift = |pos: f32, side: f32, from: f32, room: f32| {
                if pos < from || side > room {
                    pos - from
                } else {
                    (pos + side - from - room).max(0.0)
                }
            };
            let (c, (sx, sy)) = (item.content, item.scrolled);
            let dx = scroll_limit(
                hides("overflow-x"),
                sx + shift(x, t.w, item.x, item.w),
                c.0,
                c.2,
                item.w,
            ) - sx;
            let dy = scroll_limit(
                hides("overflow-y"),
                sy + shift(y, t.h, item.y, item.h),
                c.1,
                c.3,
                item.h,
            ) - sy;
            if dx != 0.0 || dy != 0.0 {
                scroll.insert(rec.uid, (item.scrolled.0 + dx, item.scrolled.1 + dy));
                x -= dx;
                y -= dy;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Building the tree

/// How the box above lays out its children.
#[derive(Clone, Copy, PartialEq)]
enum Parent {
    Block,
    /// Flex or grid: every child is a box of its own.
    Boxes,
}

struct Builder<'a> {
    tree: TaffyTree<usize>,
    records: Vec<BoxRecord>,
    env: Env<'a>,
    sheet: &'a Stylesheet,
    moment: Moment,
    next: Option<f32>,
    since: Option<&'a Playing>,
    playing: Playing,
}

/// A child of a block, before lines are made of it.
enum Piece<'a> {
    Run(Box<Run>),
    Atom(&'a Element),
    /// A block of its own, or something out of the flow.
    Block(&'a Element),
}

fn inline_tag(tag: &str) -> bool {
    matches!(
        tag,
        "span" | "strong" | "em" | "b" | "i" | "small" | "code" | "a" | "br" | "img" | "svg"
    )
}

fn is_inline(el: &Element, style: &ComputedStyle) -> bool {
    match style.display.as_deref() {
        Some("inline" | "inline-block" | "inline-flex" | "inline-grid") => true,
        Some(_) => false,
        None => inline_tag(&el.tag),
    }
}

/// Whether an inline element is only text in another style, so that it can
/// break over lines with the text around it.
fn is_plain(el: &Element, style: &ComputedStyle) -> bool {
    const BOX: &[&str] = &[
        "background-color",
        "background-image",
        "box-shadow",
        "opacity",
        "transform",
        "animation-name",
        "width",
        "height",
        "min-width",
        "min-height",
        "max-width",
        "max-height",
        "position",
        "overflow-x",
        "overflow-y",
        "z-index",
        "aspect-ratio",
    ];
    matches!(style.display.as_deref(), None | Some("inline"))
        && !matches!(
            el.tag.as_str(),
            "img" | "svg" | "ap-slot" | "table" | "details"
        )
        && !el.attrs.contains_key("dir")
        && style.visibility.as_deref() != Some("hidden")
        && !BOX.iter().any(|p| style.get(p).is_some())
        && !style
            .raw
            .keys()
            .any(|k| k.starts_with("margin") || k.starts_with("padding") || k.starts_with("border"))
}

impl Builder<'_> {
    /// The style of an element, with its animations at this moment.
    fn style(
        &mut self,
        chain: &[&Element],
        parent: Option<&ComputedStyle>,
    ) -> (ComputedStyle, Option<Motion>) {
        let mut style = resolve_style(chain, self.sheet, &self.env, parent);
        if style.is("display", "none") {
            return (style, None);
        }
        // The check refuses an animation on a slot or on what holds one; on a
        // screen it did not look at, it does not run.
        let mut motion = chain
            .last()
            .filter(|el| !el.contains_slot())
            .and_then(|_| Motion::of(&style, self.sheet, self.env.vw, self.env.vh));
        if let Some(motion) = &mut motion {
            if let Moment::At(now) = self.moment {
                let names = style.get("animation-name").unwrap_or("none").to_string();
                let uid = chain.last().map_or(0, |el| el.uid);
                let began = self.since.map_or(0.0, |since| {
                    since
                        .get(&uid)
                        .filter(|(n, _)| *n == names)
                        .map_or(now, |(_, t)| *t)
                });
                self.playing.insert(uid, (names, began));
                motion.now = Moment::At(now - began);
            }
            let sample = motion.sample(motion.now);
            if let Some(next) = sample.next.filter(|_| self.moment != Moment::Rest) {
                self.next = Some(self.next.map_or(next, |n| n.min(next)));
            }
            let mut set = |names: &[&str], c: Rgba| {
                let text = format!("#{:02x}{:02x}{:02x}{:02x}", c.r, c.g, c.b, c.a);
                for name in names {
                    style.raw.insert((*name).to_string(), text.clone());
                }
            };
            if let Some(c) = sample.color {
                set(&["color"], c);
            }
            if let Some(c) = sample.background {
                set(&["background-color"], c);
            }
            if let Some(c) = sample.border {
                set(
                    &[
                        "border-top-color",
                        "border-right-color",
                        "border-bottom-color",
                        "border-left-color",
                    ],
                    c,
                );
            }
            style.color = sample.color.or(style.color);
            style.background_color = sample.background.or(style.background_color);
            style.opacity = sample.opacity.or(style.opacity);
        }
        (style, motion)
    }

    fn record(
        &mut self,
        el: &Element,
        kind: BoxKind,
        style: ComputedStyle,
        parent: Option<usize>,
    ) -> usize {
        self.records.push(BoxRecord {
            uid: el.uid,
            tag: el.tag.clone(),
            kind,
            style,
            runs: Vec::new(),
            img_src: None,
            slot_name: None,
            svg_key: None,
            line: el.line,
            column: el.column,
            parent,
            motion: None,
            narrow: false,
            context: false,
            positioned: false,
            z: 0,
            offset: Offset::default(),
        });
        self.records.len() - 1
    }

    fn element(
        &mut self,
        el: &Element,
        above: &[&Element],
        parent: Option<usize>,
        around: Parent,
    ) -> Result<Option<NodeId>> {
        let mut chain = above.to_vec();
        chain.push(el);
        let up = parent.map(|p| self.records[p].style.clone());
        let (style, motion) = self.style(&chain, up.as_ref());
        self.styled(el, &chain, parent, around, style, motion)
    }

    /// Record an element and give the style of its box.
    fn start(
        &mut self,
        el: &Element,
        parent: Option<usize>,
        around: Parent,
        style: ComputedStyle,
        motion: Option<Motion>,
    ) -> (usize, TaffyStyle) {
        let kind = match el.tag.as_str() {
            "ap-slot" => BoxKind::Slot,
            "img" => BoxKind::Image,
            "svg" => BoxKind::Svg,
            _ => BoxKind::Element,
        };
        let (vw, vh) = (self.env.vw, self.env.vh);
        let positioned = matches!(style.get("position"), Some("relative" | "absolute"));
        let z = style.get("z-index").and_then(|v| v.parse::<i32>().ok());
        let transformed = style.get("transform").is_some_and(|t| t != "none");
        let offset = motion
            .as_ref()
            .and_then(|m| m.sample(m.now).offset)
            .unwrap_or_else(|| style.offset(vw, vh));
        let mut box_style = to_taffy_style(&style, &el.tag, vw, vh);
        // Like in a browser, a moved box holds what is `absolute` in it.
        if (transformed || motion.is_some()) && box_style.position == Position::Static {
            box_style.position = Position::Relative;
            box_style.inset = TaffyRect::auto();
        }
        let context = transformed
            || motion.is_some()
            || style.opacity.is_some_and(|o| o < 1.0)
            || (z.is_some() && (positioned || around == Parent::Boxes));
        let i = self.record(el, kind, style, parent);
        let rec = &mut self.records[i];
        rec.img_src = (kind == BoxKind::Image)
            .then(|| el.attr("src").map(str::to_string))
            .flatten();
        rec.slot_name = (kind == BoxKind::Slot)
            .then(|| el.attr("name").map(str::to_string))
            .flatten();
        rec.svg_key = (kind == BoxKind::Svg).then_some((el.line, el.column));
        rec.motion = motion;
        rec.context = context;
        rec.positioned = positioned;
        rec.z = z.unwrap_or(0);
        rec.offset = offset;
        (i, box_style)
    }

    fn styled(
        &mut self,
        el: &Element,
        chain: &[&Element],
        parent: Option<usize>,
        around: Parent,
        style: ComputedStyle,
        motion: Option<Motion>,
    ) -> Result<Option<NodeId>> {
        if style.is("display", "none") {
            return Ok(None);
        }
        if el.tag == "table" {
            return self
                .table(el, chain, parent, around, style, motion)
                .map(Some);
        }
        let (i, mut box_style) = self.start(el, parent, around, style, motion);
        if self.records[i].kind != BoxKind::Element {
            return Ok(Some(self.tree.new_leaf_with_context(box_style, i)?));
        }
        if el.tag == "hr" {
            if box_style.size.height == Dimension::AUTO {
                box_style.size.height = Dimension::length(1.0);
            }
            if box_style.size.width == Dimension::AUTO {
                box_style.size.width = Dimension::percent(1.0);
            }
        }
        let display = box_style.display;
        let node = self.tree.new_leaf_with_context(box_style, i)?;
        let children = self.children(el, chain, i, display == Display::Block)?;
        if !children.is_empty() {
            self.tree.set_children(node, &children)?;
        }
        Ok(Some(node))
    }

    /// The boxes of what is in an element.
    fn children(
        &mut self,
        el: &Element,
        chain: &[&Element],
        i: usize,
        block: bool,
    ) -> Result<Vec<NodeId>> {
        let style = self.records[i].style.clone();
        let closed = el.tag == "details" && !self.env.open.contains(&el.uid);
        let mut nodes: Vec<(i32, NodeId)> = Vec::new();
        if block {
            let mut line: Vec<Piece> = Vec::new();
            if el.tag == "summary" {
                let open = chain
                    .iter()
                    .rev()
                    .nth(1)
                    .is_some_and(|up| self.env.open.contains(&up.uid));
                nodes.extend(self.marker(el, i, &style, open)?.map(|n| (0, n)));
            }
            let mut pieces = Vec::new();
            self.pieces(el, chain, &style, None, closed, &mut pieces);
            for piece in pieces {
                if let Piece::Block(child) = &piece {
                    nodes.extend(
                        self.lines(std::mem::take(&mut line), chain, i, &style)?
                            .map(|n| (0, n)),
                    );
                    if let Some(id) = self.element(child, chain, Some(i), Parent::Block)? {
                        nodes.push((0, id));
                    }
                } else {
                    line.push(piece);
                }
            }
            nodes.extend(self.lines(line, chain, i, &style)?.map(|n| (0, n)));
            if el.tag == "summary" && nodes.len() > 1 {
                // The arrow and the words stand next to each other.
                let ids: Vec<NodeId> = nodes.iter().map(|(_, n)| *n).collect();
                let words = self.tree.new_with_children(
                    TaffyStyle {
                        display: Display::Block,
                        flex_grow: 1.0,
                        min_size: TaffySize {
                            width: LengthPercentageAuto::length(0.0),
                            height: LengthPercentageAuto::AUTO,
                        },
                        direction: direction(&style),
                        ..Default::default()
                    },
                    &ids[1..],
                )?;
                let row = self.tree.new_with_children(
                    TaffyStyle {
                        display: Display::Flex,
                        direction: direction(&style),
                        ..Default::default()
                    },
                    &[ids[0], words],
                )?;
                nodes = vec![(0, row)];
            }
        } else {
            for (n, child) in el.children.iter().enumerate() {
                match child {
                    Node::Text(raw) => {
                        let run = Run {
                            text: raw.clone(),
                            style: style.clone(),
                            from: (el.uid, n),
                            link: (el.tag == "a").then_some(el.uid),
                        };
                        nodes.extend(self.text(vec![run], el, i, &style)?.map(|n| (0, n)));
                    }
                    Node::Element(child) => {
                        if closed && child.tag != "summary" {
                            continue;
                        }
                        let mark = self.records.len();
                        if let Some(id) = self.element(child, chain, Some(i), Parent::Boxes)? {
                            let order = self.records[mark].style.get("order");
                            nodes.push((order.and_then(|o| o.parse().ok()).unwrap_or(0), id));
                        }
                    }
                }
            }
        }
        nodes.sort_by_key(|(order, _)| *order);
        Ok(nodes.into_iter().map(|(_, id)| id).collect())
    }

    /// Take the children of a block apart into text and boxes.
    fn pieces<'a>(
        &mut self,
        el: &'a Element,
        chain: &[&Element],
        style: &ComputedStyle,
        link: Option<usize>,
        closed: bool,
        out: &mut Vec<Piece<'a>>,
    ) {
        let link = if el.tag == "a" { Some(el.uid) } else { link };
        for (n, child) in el.children.iter().enumerate() {
            match child {
                Node::Text(raw) => out.push(Piece::Run(Box::new(Run {
                    text: raw.clone(),
                    style: style.clone(),
                    from: (el.uid, n),
                    link,
                }))),
                Node::Element(child) => {
                    if closed && child.tag != "summary" {
                        continue;
                    }
                    let mut path = chain.to_vec();
                    path.push(child);
                    let own = resolve_style(&path, self.sheet, &self.env, Some(style));
                    if own.is("display", "none") {
                        continue;
                    }
                    if own.is("position", "absolute") || !is_inline(child, &own) {
                        out.push(Piece::Block(child));
                    } else if child.tag == "br" {
                        out.push(Piece::Run(Box::new(Run {
                            text: "\n".into(),
                            style: ComputedStyle {
                                raw: BTreeMap::from([(
                                    "white-space".to_string(),
                                    "pre".to_string(),
                                )]),
                                ..style.clone()
                            },
                            from: (child.uid, 0),
                            link: None,
                        })));
                    } else if is_plain(child, &own) {
                        let mut inner = Vec::new();
                        self.pieces(child, &path, &own, link, false, &mut inner);
                        // A block inside a line of text is drawn as a box in it.
                        out.extend(inner.into_iter().map(|p| match p {
                            Piece::Block(el) => Piece::Atom(el),
                            other => other,
                        }));
                    } else {
                        out.push(Piece::Atom(child));
                    }
                }
            }
        }
    }

    /// Lines of text and boxes in a block.
    fn lines(
        &mut self,
        line: Vec<Piece>,
        chain: &[&Element],
        i: usize,
        style: &ComputedStyle,
    ) -> Result<Option<NodeId>> {
        let Some(el) = chain.last() else {
            return Ok(None);
        };
        if line.iter().all(|p| matches!(p, Piece::Run(_))) {
            let runs = line
                .into_iter()
                .filter_map(|p| match p {
                    Piece::Run(run) => Some(*run),
                    _ => None,
                })
                .collect();
            return self.text(runs, el, i, style);
        }
        // Text and boxes together: a row that wraps, with the baselines level.
        let mut nodes = Vec::new();
        let mut runs: Vec<Run> = Vec::new();
        let mut space = false;
        let ends = |runs: &[Run]| {
            let blank = |c: char| c.is_ascii_whitespace();
            (
                runs.first().is_some_and(|r| r.text.starts_with(blank)),
                runs.last().is_some_and(|r| r.text.ends_with(blank)),
            )
        };
        let mut all: Vec<Option<Piece>> = line.into_iter().map(Some).collect();
        all.push(None);
        for piece in all {
            let atom = match piece {
                Some(Piece::Run(run)) => {
                    runs.push(*run);
                    continue;
                }
                Some(Piece::Atom(el) | Piece::Block(el)) => Some(el),
                None => None,
            };
            let (before, after) = ends(&runs);
            let gap = |space: bool| {
                if space {
                    style.font_size.unwrap_or(16.0) * 0.25
                } else {
                    0.0
                }
            };
            if let Some(id) = self.text(std::mem::take(&mut runs), el, i, style)? {
                self.indent(id, gap((space || before) && !nodes.is_empty()), style.rtl)?;
                nodes.push(id);
                space = after;
            } else {
                space = space || before || after;
            }
            let Some(atom) = atom else { break };
            // It may sit in inline elements that are only text styles: their
            // style passes on through the chain of selectors.
            let path = path_to(el, atom);
            let mut above = chain.to_vec();
            above.extend(&path);
            let mut up = style.clone();
            for n in chain.len()..above.len() {
                up = resolve_style(&above[..=n], self.sheet, &self.env, Some(&up));
            }
            above.push(atom);
            let (own, motion) = self.style(&above, Some(&up));
            if let Some(id) = self.styled(atom, &above, Some(i), Parent::Boxes, own, motion)? {
                let mut s = self.tree.style(id)?.clone();
                s.flex_shrink = if s.size.width == Dimension::AUTO && atom.tag != "img" {
                    1.0
                } else {
                    0.0
                };
                self.tree.set_style(id, s)?;
                self.indent(id, gap(space && !nodes.is_empty()), style.rtl)?;
                nodes.push(id);
                space = false;
            }
        }
        if nodes.is_empty() {
            return Ok(None);
        }
        let row = TaffyStyle {
            display: Display::Flex,
            flex_wrap: if matches!(style.get("white-space"), Some("nowrap" | "pre")) {
                FlexWrap::NoWrap
            } else {
                FlexWrap::Wrap
            },
            align_items: AlignItems::BASELINE,
            justify_content: match physical_align(style) {
                Some(cosmic_text::Align::Center) => JustifyContent::CENTER,
                Some(cosmic_text::Align::Right) if !style.rtl => JustifyContent::END,
                Some(cosmic_text::Align::Left) if style.rtl => JustifyContent::END,
                _ => JustifyContent::START,
            },
            direction: direction(style),
            ..Default::default()
        };
        Ok(Some(self.tree.new_with_children(row, &nodes)?))
    }

    /// Space before a box in a line, on top of its own margin.
    fn indent(&mut self, id: NodeId, gap: f32, rtl: bool) -> Result<()> {
        if gap > 0.0 {
            let mut s = self.tree.style(id)?.clone();
            let side = if rtl {
                &mut s.margin.right
            } else {
                &mut s.margin.left
            };
            if *side == LengthPercentageAuto::length(0.0) {
                *side = LengthPercentageAuto::length(gap);
            }
            self.tree.set_style(id, s)?;
        }
        Ok(())
    }

    /// One paragraph, with white space as CSS says. `None`: nothing in it.
    fn text(
        &mut self,
        runs: Vec<Run>,
        el: &Element,
        parent: usize,
        style: &ComputedStyle,
    ) -> Result<Option<NodeId>> {
        let mut done: Vec<Run> = Vec::new();
        // At the start of a line a space is not drawn.
        let mut open = true;
        for mut run in runs {
            let mode = run.style.get("white-space").unwrap_or("normal").to_string();
            let mut text = String::new();
            if matches!(mode.as_str(), "pre" | "pre-wrap") {
                text = run.text.replace('\r', "").replace('\t', "        ");
                if let (Some(rest), "pre", 0) =
                    (text.strip_prefix('\n'), el.tag.as_str(), run.from.1)
                {
                    text = rest.to_string();
                }
                if text == "\n" {
                    trim_end(&mut done);
                }
                if let Some(last) = text.chars().last() {
                    open = last == '\n';
                }
            } else {
                for c in run.text.chars() {
                    if c == '\n' && mode == "pre-line" {
                        let kept = text.trim_end_matches(' ').len();
                        text.truncate(kept);
                        text.push('\n');
                        open = true;
                    } else if c.is_ascii_whitespace() {
                        if !open {
                            text.push(' ');
                            open = true;
                        }
                    } else {
                        text.push(c);
                        open = false;
                    }
                }
            }
            run.text = transform_text(text, run.style.get("text-transform"));
            if !run.text.is_empty() {
                done.push(run);
            }
        }
        trim_end(&mut done);
        if done.iter().all(|r| {
            r.text
                .trim_matches(|c: char| c.is_ascii_whitespace())
                .is_empty()
        }) {
            return Ok(None);
        }
        let i = self.record(el, BoxKind::Text, style.clone(), Some(parent));
        self.records[i].tag = "#text".into();
        self.records[i].runs = done;
        self.records[i].narrow = el.tag == "caption";
        Ok(Some(
            self.tree.new_leaf_with_context(TaffyStyle::default(), i)?,
        ))
    }

    /// The arrow before a summary.
    fn marker(
        &mut self,
        el: &Element,
        parent: usize,
        style: &ComputedStyle,
        open: bool,
    ) -> Result<Option<NodeId>> {
        let i = self.record(el, BoxKind::Marker(open), style.clone(), Some(parent));
        let fs = style.font_size.unwrap_or(16.0);
        let mut box_style = TaffyStyle {
            size: TaffySize {
                width: Dimension::length(fs * 0.7),
                height: Dimension::AUTO,
            },
            align_self: Some(AlignItems::START),
            flex_shrink: 0.0,
            ..Default::default()
        };
        let gap = LengthPercentageAuto::length(fs * 0.4);
        if style.rtl {
            box_style.margin.left = gap;
        } else {
            box_style.margin.right = gap;
        }
        Ok(Some(self.tree.new_leaf_with_context(box_style, i)?))
    }

    /// A table: a grid whose columns are as wide as their cells ask, with the
    /// caption above it.
    fn table(
        &mut self,
        el: &Element,
        chain: &[&Element],
        parent: Option<usize>,
        around: Parent,
        style: ComputedStyle,
        motion: Option<Motion>,
    ) -> Result<NodeId> {
        let plan = plan_table(el);
        let (i, own) = self.start(el, parent, around, style, motion);
        let given = own.size.width != Dimension::AUTO;
        // The outer box holds the caption and the grid.
        let outer = TaffyStyle {
            display: Display::Block,
            item_is_table: true,
            position: own.position,
            inset: own.inset,
            margin: own.margin,
            size: TaffySize {
                width: own.size.width,
                height: Dimension::AUTO,
            },
            min_size: TaffySize {
                width: own.min_size.width,
                height: LengthPercentageAuto::AUTO,
            },
            max_size: TaffySize {
                width: own.max_size.width,
                height: LengthPercentageAuto::AUTO,
            },
            flex_grow: own.flex_grow,
            flex_shrink: own.flex_shrink,
            flex_basis: own.flex_basis,
            align_self: own.align_self,
            justify_self: own.justify_self,
            grid_row: own.grid_row.clone(),
            grid_column: own.grid_column.clone(),
            direction: own.direction,
            ..Default::default()
        };
        let auto = TaffyRect::<LengthPercentageAuto>::zero();
        let mut columns =
            vec![GridTemplateComponent::Single(TrackSizingFunction::AUTO); plan.columns.max(1)];
        let mut nodes: Vec<NodeId> = Vec::new();

        // Sections and rows are painted behind their cells.
        let mut holders: BTreeMap<usize, (usize, ComputedStyle)> = BTreeMap::new();
        let place = |row: usize, rows: usize, col: usize, cols: usize| {
            (
                Line {
                    start: GridPlacement::Line((row as i16 + 1).into()),
                    end: GridPlacement::Span(rows as u16),
                },
                Line {
                    start: GridPlacement::Line((col as i16 + 1).into()),
                    end: GridPlacement::Span(cols as u16),
                },
            )
        };
        let mut backdrop = |b: &mut Self,
                            el: &Element,
                            above: &[&Element],
                            up: usize,
                            row: usize,
                            rows: usize|
         -> Result<bool> {
            let mut path = above.to_vec();
            path.push(el);
            let up_style = b.records[up].style.clone();
            let (style, motion) = b.style(&path, Some(&up_style));
            if style.is("display", "none") {
                return Ok(false);
            }
            let (n, mut s) = b.start(el, Some(up), Parent::Block, style.clone(), motion);
            (s.grid_row, s.grid_column) = place(row, rows.max(1), 0, plan.columns.max(1));
            s.display = Display::Block;
            s.margin = auto;
            nodes.push(b.tree.new_leaf_with_context(s, n)?);
            holders.insert(el.uid, (n, style));
            Ok(true)
        };
        let mut shown = vec![true; plan.rows.len()];
        for (section, first, rows) in &plan.sections {
            if !backdrop(self, section, chain, i, *first, *rows)? {
                shown[*first..first + rows].fill(false);
            }
        }
        // Rows and their cells in the order of the source of each row.
        let mut hidden: BTreeSet<usize> = BTreeSet::new();
        for (r, (row, section)) in plan.rows.iter().enumerate() {
            let mut above = chain.to_vec();
            above.extend(section.iter());
            let up = section
                .and_then(|s| self.records.iter().rposition(|r| r.uid == s.uid))
                .unwrap_or(i);
            if !shown[r] || !backdrop(self, row, &above, up, r, 1)? {
                hidden.insert(r);
            }
        }
        for cell in &plan.cells {
            if hidden.contains(&cell.row) {
                continue;
            }
            let (row, section) = plan.rows[cell.row];
            let Some((up, up_style)) = holders.get(&row.uid).cloned() else {
                continue;
            };
            let mut path = chain.to_vec();
            path.extend(section.iter());
            path.push(row);
            path.push(cell.el);
            let (style, motion) = self.style(&path, Some(&up_style));
            if style.is("display", "none") {
                continue;
            }
            if let Some(share) = style
                .get("width")
                .and_then(|w| w.strip_suffix('%'))
                .and_then(num)
            {
                if cell.cols == 1 {
                    columns[cell.col] = GridTemplateComponent::Single(percent(share / 100.0));
                }
            }
            let (n, mut s) = self.start(cell.el, Some(up), Parent::Block, style, motion);
            (s.grid_row, s.grid_column) = place(cell.row, cell.rows, cell.col, cell.cols);
            // A width widens the column; the cell always fills it.
            if s.min_size.width == LengthPercentageAuto::AUTO {
                if let Some(px) = self.records[n].style.get("width").and_then(|w| {
                    parse_length_px(
                        w,
                        self.records[n].style.font_size.unwrap_or(16.0),
                        self.env.vw,
                        self.env.vh,
                    )
                }) {
                    s.min_size.width = LengthPercentageAuto::length(px);
                }
            }
            s.size.width = Dimension::AUTO;
            s.display = Display::Flex;
            s.flex_direction = FlexDirection::Column;
            s.flex_wrap = FlexWrap::NoWrap;
            s.justify_content = JustifyContent::CENTER;
            s.align_items = AlignItems::STRETCH;
            s.margin = auto;
            let node = self.tree.new_leaf_with_context(s, n)?;
            let children = self.children(cell.el, &path, n, true)?;
            self.tree.set_children(node, &children)?;
            nodes.push(node);
        }
        let grid = TaffyStyle {
            display: Display::Grid,
            position: Position::Static,
            inset: TaffyRect::auto(),
            margin: auto,
            size: TaffySize {
                width: if given {
                    Dimension::percent(1.0)
                } else {
                    Dimension::AUTO
                },
                height: own.size.height,
            },
            min_size: TaffySize {
                width: LengthPercentageAuto::AUTO,
                height: own.min_size.height,
            },
            max_size: TaffySize {
                width: LengthPercentageAuto::AUTO,
                height: own.max_size.height,
            },
            grid_template_columns: columns,
            grid_template_rows: Vec::new(),
            grid_auto_flow: GridAutoFlow::Row,
            align_items: AlignItems::STRETCH,
            justify_items: AlignItems::STRETCH,
            align_content: JustifyContent::NORMAL,
            justify_content: JustifyContent::NORMAL,
            ..own
        };
        let grid = self.tree.new_leaf_with_context(grid, i)?;
        self.tree.set_children(grid, &nodes)?;
        let mut parts = Vec::new();
        if let Some(caption) = plan.caption {
            parts.extend(self.element(caption, chain, Some(i), Parent::Block)?);
        }
        parts.push(grid);
        Ok(self.tree.new_with_children(outer, &parts)?)
    }
}

/// The inline elements between a block and a box in its text.
fn path_to<'a>(block: &'a Element, atom: &Element) -> Vec<&'a Element> {
    fn find<'a>(el: &'a Element, uid: usize, path: &mut Vec<&'a Element>) -> bool {
        for child in el.elements() {
            if child.uid == uid {
                return true;
            }
            path.push(child);
            if find(child, uid, path) {
                return true;
            }
            path.pop();
        }
        false
    }
    let mut path = Vec::new();
    find(block, atom.uid, &mut path);
    path
}

fn trim_end(runs: &mut Vec<Run>) {
    while let Some(last) = runs.last_mut() {
        if matches!(last.style.get("white-space"), Some("pre" | "pre-wrap")) {
            return;
        }
        let kept = last.text.trim_end_matches(' ').len();
        last.text.truncate(kept);
        if !last.text.is_empty() {
            return;
        }
        runs.pop();
    }
}

fn transform_text(s: String, how: Option<&str>) -> String {
    match how {
        Some("uppercase") => s.to_uppercase(),
        Some("lowercase") => s.to_lowercase(),
        Some("capitalize") => {
            let mut start = true;
            let mut out = String::with_capacity(s.len());
            for c in s.chars() {
                if start && c.is_alphabetic() {
                    out.extend(c.to_uppercase());
                } else {
                    out.push(c);
                }
                start = c.is_whitespace() || (start && !c.is_alphanumeric());
            }
            out
        }
        _ => s,
    }
}

/// The side text stands on; `None`: at the start of the line.
pub fn physical_align(style: &ComputedStyle) -> Option<cosmic_text::Align> {
    use cosmic_text::Align;
    match (style.get("text-align")?, style.rtl) {
        ("center", _) => Some(Align::Center),
        ("left", _) | ("end", true) => Some(Align::Left),
        ("right", _) | ("end", false) => Some(Align::Right),
        _ => None,
    }
}

/// The height of a line in pixels, where `normal` is `normal` times the size.
pub fn line_height(style: &ComputedStyle, normal: f32) -> f32 {
    let fs = style.font_size.unwrap_or(16.0);
    match style.get("line-height") {
        None | Some("normal") => normal * fs,
        Some(v) => match (num(v), v.strip_suffix('%').and_then(num)) {
            (Some(times), _) => times * fs,
            (_, Some(share)) => share / 100.0 * fs,
            _ => parse_length_px(v, fs, 0.0, 0.0).unwrap_or(normal * fs),
        },
    }
}

impl BoxRecord {
    /// The width a paragraph may take: `None`, as wide as it likes; zero,
    /// broken at every word.
    pub fn room(
        &self,
        known: TaffySize<Option<f32>>,
        available: TaffySize<AvailableSpace>,
    ) -> Option<f32> {
        known.width.or(match available.width {
            AvailableSpace::Definite(w) => Some(w),
            AvailableSpace::MinContent if self.wraps() => Some(0.0),
            _ if self.narrow => Some(0.0),
            _ => None,
        })
    }
}

/// Sizes without fonts and pictures, for the check, which has neither.
pub fn measure_approx(
    rec: &BoxRecord,
    known: TaffySize<Option<f32>>,
    available: TaffySize<AvailableSpace>,
) -> Measured {
    let size = match rec.kind {
        BoxKind::Text => {
            let room = rec.room(known, available);
            let (mut width, mut height) = (0.0f32, 0.0f32);
            let mut line = (0.0f32, 0.0f32, 0.0f32);
            let mut end = |line: &mut (f32, f32, f32)| {
                let rows = match room {
                    Some(room) if rec.wraps() && line.0 > room => {
                        width = width.max(room.max(line.2));
                        (line.0 / room.max(line.2).max(1.0)).ceil()
                    }
                    _ => {
                        width = width.max(line.0);
                        1.0
                    }
                };
                height += rows * line.1;
                *line = (0.0, 0.0, 0.0);
            };
            for run in &rec.runs {
                let fs = run.style.font_size.unwrap_or(16.0);
                let char_width = |c: char| {
                    if u32::from(c) >= 0x2E80 {
                        fs
                    } else {
                        fs * 0.56
                    }
                };
                for (i, part) in run.text.split('\n').enumerate() {
                    if i > 0 {
                        line.1 = line.1.max(line_height(&run.style, 1.3));
                        end(&mut line);
                    }
                    line.0 += part.chars().map(char_width).sum::<f32>();
                    line.1 = line.1.max(line_height(&run.style, 1.3));
                    for word in part.split(' ') {
                        line.2 = line.2.max(word.chars().map(char_width).sum());
                    }
                }
            }
            end(&mut line);
            TaffySize {
                width: known.width.unwrap_or(width),
                height: known.height.unwrap_or(height),
            }
        }
        BoxKind::Image | BoxKind::Svg => fit_intrinsic(known, 64.0, 64.0),
        BoxKind::Slot => {
            let def = rec.slot_name.as_deref().and_then(super::spec::find_slot);
            let (w, h) = def.map_or((160.0, 48.0), |d| (d.min_w, d.min_h));
            TaffySize {
                width: known.width.unwrap_or(w),
                height: known.height.unwrap_or(h),
            }
        }
        BoxKind::Marker(_) => TaffySize {
            width: known.width.unwrap_or(0.0),
            height: known.height.unwrap_or(line_height(&rec.style, 1.3)),
        },
        BoxKind::Element => TaffySize {
            width: known.width.unwrap_or(0.0),
            height: known.height.unwrap_or(0.0),
        },
    };
    (size, None)
}

pub fn fit_intrinsic(known: TaffySize<Option<f32>>, iw: f32, ih: f32) -> TaffySize<f32> {
    let ratio = if ih > 0.0 && iw > 0.0 { iw / ih } else { 1.0 };
    let (width, height) = match (known.width, known.height) {
        (Some(w), Some(h)) => (w, h),
        (Some(w), None) => (w, w / ratio),
        (None, Some(h)) => (h * ratio, h),
        (None, None) => (iw, ih),
    };
    TaffySize { width, height }
}

// ---------------------------------------------------------------------------
// CSS to layout

pub const SIDES: [&str; 4] = ["top", "right", "bottom", "left"];

/// The width of a border line; none without a style.
pub fn border_width(cs: &ComputedStyle, side: &str, vw: f32, vh: f32) -> f32 {
    if matches!(
        cs.get(&format!("border-{side}-style")),
        None | Some("none" | "hidden")
    ) {
        return 0.0;
    }
    cs.get(&format!("border-{side}-width"))
        .and_then(|v| parse_length_px(v, cs.font_size.unwrap_or(16.0), vw, vh))
        .unwrap_or(3.0)
}

fn direction(cs: &ComputedStyle) -> Direction {
    if cs.rtl {
        Direction::Rtl
    } else {
        Direction::Ltr
    }
}

fn to_taffy_style(cs: &ComputedStyle, tag: &str, vw: f32, vh: f32) -> TaffyStyle {
    let mut s = TaffyStyle::default();
    let fs = cs.font_size.unwrap_or(16.0);
    let lp = |name: &str| cs.get(name).and_then(|v| lp(v, fs, vw, vh));
    let lpa = |name: &str| cs.get(name).and_then(|v| lpa(v, fs, vw, vh));
    let dim = |name: &str| cs.get(name).and_then(|v| dim(v, fs, vw, vh));
    let number = |name: &str| cs.get(name).and_then(num);

    s.display = match cs.get("display") {
        Some("flex" | "inline-flex") => Display::Flex,
        Some("grid" | "inline-grid") => Display::Grid,
        _ => Display::Block,
    };
    let _ = tag;
    s.position = match cs.get("position") {
        Some("absolute") => Position::Absolute,
        Some("relative") => Position::Relative,
        _ => Position::Static,
    };
    s.direction = direction(cs);
    if cs.is("box-sizing", "content-box") {
        s.box_sizing = BoxSizing::ContentBox;
    }
    let overflow = |name: &str| match cs.get(name) {
        Some("hidden") => Overflow::Hidden,
        Some("clip") => Overflow::Clip,
        _ => Overflow::Visible,
    };
    s.overflow = Point {
        x: overflow("overflow-x"),
        y: overflow("overflow-y"),
    };

    s.flex_direction = match cs.get("flex-direction") {
        Some("column") => FlexDirection::Column,
        Some("row-reverse") => FlexDirection::RowReverse,
        Some("column-reverse") => FlexDirection::ColumnReverse,
        _ => FlexDirection::Row,
    };
    s.flex_wrap = match cs.get("flex-wrap") {
        Some("wrap") => FlexWrap::Wrap,
        Some("wrap-reverse") => FlexWrap::WrapReverse,
        _ => FlexWrap::NoWrap,
    };
    s.flex_grow = number("flex-grow").unwrap_or(s.flex_grow);
    s.flex_shrink = number("flex-shrink").unwrap_or(s.flex_shrink);
    s.flex_basis = dim("flex-basis").unwrap_or(s.flex_basis);

    let align = |name: &str| cs.get(name).and_then(align_items);
    s.align_items = align("align-items").unwrap_or(AlignItems::NORMAL);
    s.align_self = align("align-self");
    s.justify_items = align("justify-items").unwrap_or(AlignItems::NORMAL);
    s.justify_self = align("justify-self");
    let content = |name: &str| cs.get(name).and_then(align_content);
    s.justify_content = content("justify-content").unwrap_or(JustifyContent::NORMAL);
    s.align_content = content("align-content").unwrap_or(JustifyContent::NORMAL);
    s.gap.height = lp("row-gap").unwrap_or(s.gap.height);
    s.gap.width = lp("column-gap").unwrap_or(s.gap.width);

    if let Some(v) = cs.get("grid-template-columns") {
        s.grid_template_columns = grid_tracks(v, fs, vw, vh);
    }
    if let Some(v) = cs.get("grid-template-rows") {
        s.grid_template_rows = grid_tracks(v, fs, vw, vh);
    }
    let auto = |name: &str| -> Vec<TrackSizingFunction> {
        cs.get(name)
            .map(|v| {
                words(v)
                    .iter()
                    .filter_map(|t| track(t, fs, vw, vh))
                    .collect()
            })
            .unwrap_or_default()
    };
    s.grid_auto_columns = auto("grid-auto-columns");
    s.grid_auto_rows = auto("grid-auto-rows");
    s.grid_auto_flow = match cs.get("grid-auto-flow") {
        Some("column") => GridAutoFlow::Column,
        Some("dense" | "row dense") => GridAutoFlow::RowDense,
        Some("column dense") => GridAutoFlow::ColumnDense,
        _ => GridAutoFlow::Row,
    };
    let line = |a: &str, b: &str| Line {
        start: placement(cs.get(a)),
        end: placement(cs.get(b)),
    };
    s.grid_column = line("grid-column-start", "grid-column-end");
    s.grid_row = line("grid-row-start", "grid-row-end");

    s.size.width = dim("width").unwrap_or(s.size.width);
    s.size.height = dim("height").unwrap_or(s.size.height);
    s.min_size.width = lpa("min-width").unwrap_or(s.min_size.width);
    s.min_size.height = lpa("min-height").unwrap_or(s.min_size.height);
    s.max_size.width = lpa("max-width").unwrap_or(s.max_size.width);
    s.max_size.height = lpa("max-height").unwrap_or(s.max_size.height);
    s.aspect_ratio = cs.get("aspect-ratio").and_then(values::ratio);

    if s.position != Position::Static {
        s.inset.top = lpa("top").unwrap_or(s.inset.top);
        s.inset.right = lpa("right").unwrap_or(s.inset.right);
        s.inset.bottom = lpa("bottom").unwrap_or(s.inset.bottom);
        s.inset.left = lpa("left").unwrap_or(s.inset.left);
    }
    s.margin.top = lpa("margin-top").unwrap_or(s.margin.top);
    s.margin.right = lpa("margin-right").unwrap_or(s.margin.right);
    s.margin.bottom = lpa("margin-bottom").unwrap_or(s.margin.bottom);
    s.margin.left = lpa("margin-left").unwrap_or(s.margin.left);
    s.padding.top = lp("padding-top").unwrap_or(s.padding.top);
    s.padding.right = lp("padding-right").unwrap_or(s.padding.right);
    s.padding.bottom = lp("padding-bottom").unwrap_or(s.padding.bottom);
    s.padding.left = lp("padding-left").unwrap_or(s.padding.left);
    let edge = |side: &str| LengthPercentage::length(border_width(cs, side, vw, vh));
    s.border = TaffyRect {
        top: edge("top"),
        right: edge("right"),
        bottom: edge("bottom"),
        left: edge("left"),
    };
    s
}

fn share(v: &str) -> Option<f32> {
    v.strip_suffix('%').and_then(num).map(|p| p / 100.0)
}

fn dim(v: &str, fs: f32, vw: f32, vh: f32) -> Option<Dimension> {
    if v == "auto" {
        return Some(Dimension::AUTO);
    }
    share(v)
        .map(Dimension::percent)
        .or_else(|| parse_length_px(v, fs, vw, vh).map(Dimension::length))
}

fn lp(v: &str, fs: f32, vw: f32, vh: f32) -> Option<LengthPercentage> {
    share(v)
        .map(LengthPercentage::percent)
        .or_else(|| parse_length_px(v, fs, vw, vh).map(LengthPercentage::length))
}

fn lpa(v: &str, fs: f32, vw: f32, vh: f32) -> Option<LengthPercentageAuto> {
    if v == "auto" || v == "none" {
        return Some(LengthPercentageAuto::AUTO);
    }
    share(v)
        .map(LengthPercentageAuto::percent)
        .or_else(|| parse_length_px(v, fs, vw, vh).map(LengthPercentageAuto::length))
}

fn align_items(v: &str) -> Option<AlignItems> {
    Some(match v {
        "start" => AlignItems::START,
        "end" => AlignItems::END,
        "flex-start" => AlignItems::FLEX_START,
        "flex-end" => AlignItems::FLEX_END,
        "center" => AlignItems::CENTER,
        "baseline" => AlignItems::BASELINE,
        "stretch" => AlignItems::STRETCH,
        _ => return None,
    })
}

fn align_content(v: &str) -> Option<JustifyContent> {
    Some(match v {
        "start" => JustifyContent::START,
        "end" => JustifyContent::END,
        "flex-start" => JustifyContent::FLEX_START,
        "flex-end" => JustifyContent::FLEX_END,
        "center" => JustifyContent::CENTER,
        "stretch" => JustifyContent::STRETCH,
        "space-between" => JustifyContent::SPACE_BETWEEN,
        "space-evenly" => JustifyContent::SPACE_EVENLY,
        "space-around" => JustifyContent::SPACE_AROUND,
        _ => return None,
    })
}

fn grid_tracks(v: &str, fs: f32, vw: f32, vh: f32) -> Vec<GridTemplateComponent<String>> {
    let mut out = Vec::new();
    for word in words(v) {
        if let Some((times, list)) = call(&word, "repeat").and_then(|inner| inner.split_once(',')) {
            let list: Vec<TrackSizingFunction> = words(list.trim())
                .iter()
                .filter_map(|t| track(t, fs, vw, vh))
                .collect();
            let count = match times.trim() {
                "auto-fill" => RepetitionCount::AutoFill,
                "auto-fit" => RepetitionCount::AutoFit,
                n => RepetitionCount::Count(n.parse().unwrap_or(1)),
            };
            out.push(repeat(count, list));
        } else if let Some(one) = track(&word, fs, vw, vh) {
            out.push(GridTemplateComponent::Single(one));
        }
    }
    out
}

fn track(v: &str, fs: f32, vw: f32, vh: f32) -> Option<TrackSizingFunction> {
    if let Some((min, max)) = call(v, "minmax").and_then(|inner| inner.split_once(',')) {
        return Some(TrackSizingFunction {
            min: min_track(min.trim(), fs, vw, vh)?,
            max: max_track(max.trim(), fs, vw, vh)?,
        });
    }
    if let Some(f) = v.strip_suffix("fr").and_then(num) {
        return Some(fr(f));
    }
    match v {
        "auto" => Some(TrackSizingFunction::AUTO),
        "min-content" => Some(TrackSizingFunction::MIN_CONTENT),
        "max-content" => Some(TrackSizingFunction::MAX_CONTENT),
        _ => share(v)
            .map(percent)
            .or_else(|| parse_length_px(v, fs, vw, vh).map(length)),
    }
}

fn min_track(v: &str, fs: f32, vw: f32, vh: f32) -> Option<MinTrackSizingFunction> {
    match v {
        "auto" => Some(MinTrackSizingFunction::AUTO),
        "min-content" => Some(MinTrackSizingFunction::MIN_CONTENT),
        "max-content" => Some(MinTrackSizingFunction::MAX_CONTENT),
        _ => share(v)
            .map(MinTrackSizingFunction::percent)
            .or_else(|| parse_length_px(v, fs, vw, vh).map(MinTrackSizingFunction::length)),
    }
}

fn max_track(v: &str, fs: f32, vw: f32, vh: f32) -> Option<MaxTrackSizingFunction> {
    if let Some(f) = v.strip_suffix("fr").and_then(num) {
        return Some(MaxTrackSizingFunction::fr(f));
    }
    match v {
        "auto" => Some(MaxTrackSizingFunction::AUTO),
        "min-content" => Some(MaxTrackSizingFunction::MIN_CONTENT),
        "max-content" => Some(MaxTrackSizingFunction::MAX_CONTENT),
        _ => share(v)
            .map(MaxTrackSizingFunction::percent)
            .or_else(|| parse_length_px(v, fs, vw, vh).map(MaxTrackSizingFunction::length)),
    }
}

fn placement(v: Option<&str>) -> GridPlacement<String> {
    let v = v.unwrap_or("auto");
    if let Some(n) = v.strip_prefix("span ").and_then(|n| n.parse::<u16>().ok()) {
        return GridPlacement::Span(n);
    }
    v.parse::<i16>()
        .map_or(GridPlacement::Auto, |n| GridPlacement::Line(n.into()))
}
