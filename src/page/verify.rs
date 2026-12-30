//! The check of the page as it is drawn: the login controls keep their place
//! in every state, with every fold open or closed and at every moment of an
//! animation (H16), and text that nobody can see is reported (H20).

use std::collections::{BTreeMap, BTreeSet};

use chrono::Local;

use super::css::{parse_color, MediaCondition, Rgba, Stylesheet};
use super::diagnostics::{Problem, ProblemBag};
use super::html::{read_link, Element, HtmlDoc, Link, Node};
use super::layout::{
    each, intersect, measure_approx, scene, BoxKind, Build, Item, PageView, Rect, Scene,
};
use super::motion::{self, Moment};
use super::preview::PreviewPreset;
use super::render::build_state_attrs;
use super::spec::{find_slot, MAX_SELECTOR_WORK};
use super::syntax::{call, commas, words};
use crate::ui::form::Shown;
use crate::ui::screens::{login, Clock};

const VIEWPORTS: [(f32, f32); 3] = [(1920.0, 1080.0), (1280.0, 800.0), (1024.0, 768.0)];

type Attrs = BTreeMap<String, String>;

/// Whether the page asks too much of the computer; says so.
pub fn too_heavy(doc: &HtmlDoc, sheet: &Stylesheet, errors: &mut ProblemBag) -> bool {
    let mut elements = 0usize;
    each(doc, &mut |_| elements += 1);
    // `.a .b` counts as two.
    let selectors: usize = sheet
        .rules
        .iter()
        .flat_map(|r| &r.selectors)
        .map(|s| s.parts.len())
        .sum();
    if elements * selectors > MAX_SELECTOR_WORK {
        errors.push(Problem::new(
            "page-too-heavy",
            format!(
                "{elements} elements with {selectors} parts of CSS selectors (`.a .b` has two) are too much for one page: at most {MAX_SELECTOR_WORK} when multiplied. Use fewer selectors or elements."
            ),
            1,
            1,
        ));
        return true;
    }
    false
}

/// The page as it starts, with every fold closed, each one open by itself,
/// and all open; with the words for a message. Other combinations are looked
/// at when a person asks for one ([`slot_faults`]).
fn fold_views(doc: &HtmlDoc, first: &PageView) -> Vec<(String, PageView)> {
    let mut folds: Vec<&Element> = Vec::new();
    each(doc, &mut |el| {
        if el.tag == "details" {
            folds.push(el);
        }
    });
    let mut views = vec![(String::new(), first.clone())];
    if folds.is_empty() {
        return views;
    }
    let mut add = |what: String, open: BTreeSet<usize>| {
        if !views.iter().any(|(_, v)| v.open == open) {
            let view = PageView {
                open,
                ..first.clone()
            };
            views.push((what, view));
        }
    };
    add(" with every `<details>` closed".into(), BTreeSet::new());
    for fold in &folds {
        add(
            format!(" with the `<details>` on line {} open", fold.line),
            BTreeSet::from([fold.uid]),
        );
    }
    add(
        " with every `<details>` open".into(),
        folds.iter().map(|f| f.uid).collect(),
    );
    views
}

/// What is wrong with the slots of a picture, as the code of the problem and
/// the slot: the rules of [`verify_drawn`], for the screen a person is at.
pub fn slot_faults(
    doc: &HtmlDoc,
    scene: &Scene,
    vw: f32,
    vh: f32,
    zoom: f32,
) -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    check_slots(doc, scene, (vw, vh, zoom), "", &mut |problem, slot| {
        out.insert((problem.code, slot.to_string()));
    });
    for (i, rec) in scene.records.iter().enumerate() {
        if rec.motion.is_some() {
            for slot in over_slots(scene, i) {
                out.insert(("animation-over-slot".to_string(), slot));
            }
        }
    }
    out
}

/// Whether each protected slot stays visible, enabled, on the screen, large
/// enough and uncovered, in the key states ([`PreviewPreset::VERIFY_STATES`])
/// on three screens; then [`hidden_text`].
pub fn verify_drawn(
    doc: &HtmlDoc,
    sheet: &Stylesheet,
    errors: &mut ProblemBag,
    warnings: &mut ProblemBag,
) {
    let mut with_slot = BTreeSet::new();
    each(doc, &mut |el| {
        if el.contains_slot() {
            with_slot.insert(el.uid);
        }
    });
    let first = PageView::first(doc, false);
    let mut views = fold_views(doc, &first);
    if sheet.asks_for_reduced_motion() {
        for (what, view) in views.clone() {
            views.push((
                format!("{what} with reduced motion"),
                PageView {
                    reduced: true,
                    ..view
                },
            ));
        }
    }

    let now = Local::now();
    let mut told: BTreeSet<(String, String)> = BTreeSet::new();
    let names: BTreeSet<String> = asked_attrs(sheet)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    for (n, (what, view)) in views.iter().enumerate() {
        let mut looked: BTreeSet<Attrs> = BTreeSet::new();
        for preset in PreviewPreset::VERIFY_STATES {
            let state_name = preset.as_str();
            let mut attrs = preset_attrs(*preset, now).0;
            attrs.retain(|name, _| names.contains(name));
            // The same picture again says nothing new.
            if !looked.insert(attrs.clone()) && n > 0 {
                continue;
            }
            for (vw, vh) in VIEWPORTS {
                let build = Build {
                    doc,
                    sheet,
                    vw,
                    vh,
                    zoom: 1.0,
                    root: &attrs,
                    view,
                };
                let Ok(scene) = scene(&build, &mut |r, k, a| measure_approx(r, k, a)) else {
                    continue;
                };
                let place = format!(
                    "At {}x{} (state `{state_name}`){what}",
                    vw as u32, vh as u32
                );
                let mut report = |problem: Problem, slot: &str| {
                    // A fold or preference only adds what was not said yet.
                    let fresh = told.insert((problem.code.clone(), slot.to_string()));
                    if n == 0 || fresh {
                        errors.push(
                            problem
                                .with_param("slot", slot)
                                .with_param("state", state_name),
                        );
                    }
                };
                check_slots(doc, &scene, (vw, vh, 1.0), &place, &mut report);
            }
        }
    }

    check_motion(doc, sheet, &first, &with_slot, errors, warnings);
}

/// The three usual screens, and one for every `@media` of the page about the
/// size of the screen, so that each of its rules is looked at once.
fn screens(sheet: &Stylesheet) -> Vec<(f32, f32)> {
    let mut out = VIEWPORTS.to_vec();
    for media in sheet.rules.iter().filter_map(|r| r.media.as_ref()) {
        if out.len() >= 12 {
            break;
        }
        let (mut w, mut h) = (0.0f32, 0.0f32);
        let (mut max_w, mut max_h) = (3840.0f32, 2160.0f32);
        let mut ratio = 1.6;
        for c in &media.conditions {
            match *c {
                MediaCondition::MinWidth(v) => w = w.max(v),
                MediaCondition::MaxWidth(v) => max_w = max_w.min(v),
                MediaCondition::MinHeight(v) => h = h.max(v),
                MediaCondition::MaxHeight(v) => max_h = max_h.min(v),
                MediaCondition::MinAspectRatio(v) | MediaCondition::MaxAspectRatio(v) => ratio = v,
                MediaCondition::ReducedMotion(_) => {}
            }
        }
        if out
            .iter()
            .any(|(w, h)| media.matches(*w, *h, false) || media.matches(*w, *h, true))
        {
            continue;
        }
        let w = if w > 0.0 {
            w
        } else if h > 0.0 {
            (h * ratio).min(max_w)
        } else {
            max_w
        };
        let h = if h > 0.0 { h } else { (w / ratio).min(max_h) };
        if (320.0..=8192.0).contains(&w) && (200.0..=8192.0).contains(&h) {
            out.push((w.round(), h.round()));
        }
    }
    out
}

/// The attributes of the root element in a preset, and whether the page
/// itself is what is shown (not a question of the host over it).
fn preset_attrs(preset: PreviewPreset, now: chrono::DateTime<Local>) -> (Attrs, bool) {
    let (state, form, second) = preset.build(None, now);
    let clock = Clock::at(now, state.clock_24h);
    let view = login::View {
        state: &state,
        form: &form,
        clock: &clock,
    };
    let page = second || matches!(form.shown(&state), Shown::Page(_));
    (build_state_attrs(&view, second), page)
}

fn check_slots(
    doc: &HtmlDoc,
    scene: &Scene,
    (vw, vh, zoom): (f32, f32, f32),
    place: &str,
    report: &mut dyn FnMut(Problem, &str),
) {
    let mut seen = BTreeSet::new();
    for (i, rec) in scene.records.iter().enumerate() {
        let (Some(name), BoxKind::Slot) = (rec.slot_name.as_deref(), rec.kind) else {
            continue;
        };
        seen.insert(name.to_string());
        let Some(def) = find_slot(name) else { continue };
        let item = &scene.items[i];
        let (x, y, w, h) = (item.x, item.y, item.w, item.h);
        let slot = format!("{place}, protected slot `<ap-slot name=\"{name}\">`");
        let mut say = |code: &str, text: String| {
            report(
                Problem::new(code, format!("{slot} {text}"), rec.line, rec.column),
                name,
            );
        };
        if !rec.visible() {
            say("slot-hidden", "has `visibility: hidden`.".into());
        }
        if rec.style.pointer_events.as_deref() == Some("none") {
            say("slot-disabled", "has `pointer-events: none`.".into());
        }
        if w < def.min_w * zoom - 0.5 || h < def.min_h * zoom - 0.5 {
            say(
                "slot-too-small",
                format!(
                    "is {w:.0}×{h:.0}px (minimum {}×{}px).",
                    def.min_w as u32, def.min_h as u32
                ),
            );
        }
        if x < -1.0 || y < -1.0 || x + w > vw + 1.0 || y + h > vh + 1.0 {
            say(
                "slot-offscreen",
                format!(
                    "extends outside the viewport ({x:.0},{y:.0}..{:.0},{:.0}).",
                    x + w,
                    y + h
                ),
            );
        }
        if item.opacity < 0.85 {
            say(
                "slot-faded",
                format!("has effective opacity {:.2} (minimum 0.85).", item.opacity),
            );
        }
        // What the page puts over at least 15% of the slot.
        for (n, over) in scene.items.iter().enumerate() {
            let cover = &scene.records[n];
            if n == i
                || scene.is_in(n, i)
                || !item.is_below(over)
                || cover.kind == BoxKind::Slot && n < i
            {
                continue;
            }
            let hides = match cover.kind {
                BoxKind::Image | BoxKind::Svg => over.opacity >= 0.4,
                BoxKind::Element => cover.has_opaque_background(over.opacity),
                BoxKind::Slot | BoxKind::Text | BoxKind::Marker(_) => true,
            };
            if !hides {
                continue;
            }
            // As it is drawn: not what a box with `overflow: hidden` cuts off.
            let drawn = (over.x, over.y, over.w, over.h);
            let drawn = over.clip.map_or(drawn, |c| intersect(c, drawn));
            let part = intersect((x, y, w, h), drawn);
            let share = part.2 * part.3 / (w * h).max(1.0);
            if share >= 0.15 {
                say(
                    "slot-covered",
                    format!(
                    "is {:.0}% covered by `<{}>` (line {}). Move or lower the covering element.",
                    share * 100.0, cover.tag, cover.line
                ),
                );
                break;
            }
        }
    }
    for (name, loc) in &doc.slots {
        if !seen.contains(name) {
            report(
                Problem::new(
                    "slot-hidden",
                    format!("{place}, protected slot `<ap-slot name=\"{name}\">` is hidden (`display: none` on the slot or an ancestor)."),
                    loc.line,
                    loc.column,
                ),
                name,
            );
        }
    }
}

/// Animations: none on a slot or on what holds one, none that can ever come
/// over one, no flashes. The keyframes bound where an element can be at any
/// moment, so this holds between the moments that are looked at too.
fn check_motion(
    doc: &HtmlDoc,
    sheet: &Stylesheet,
    first: &PageView,
    with_slot: &BTreeSet<usize>,
    errors: &mut ProblemBag,
    warnings: &mut ProblemBag,
) {
    if sheet.keyframes.is_empty() {
        return;
    }
    let views = fold_views(doc, first);
    let mut told: BTreeSet<(&str, usize)> = BTreeSet::new();
    let screens = screens(sheet);
    for attrs in all_attrs(sheet) {
        for (vw, vh) in screens.iter().copied() {
            for (what, view) in &views {
                let build = Build {
                    doc,
                    sheet,
                    vw,
                    vh,
                    zoom: 1.0,
                    root: &attrs,
                    view,
                };
                let Ok(scene) = scene(&build, &mut |r, k, a| measure_approx(r, k, a)) else {
                    continue;
                };
                for (i, rec) in scene.records.iter().enumerate() {
                    let named = rec.style.get("animation-name").is_some_and(|n| n != "none");
                    if named
                        && with_slot.contains(&rec.uid)
                        && told.insert(("slot-animated", rec.uid))
                    {
                        errors.push(Problem::new(
                            "slot-animated",
                            format!(
                                "`<{}>` is a protected slot or has one in it, so it cannot have an `animation`: the login controls never move, fade or change. Animate an element beside them.",
                                scene.records[i].tag
                            ),
                            rec.line,
                            rec.column,
                        ));
                    }
                }
                let moving: Vec<usize> = (0..scene.records.len())
                    .filter(|i| scene.records[*i].motion.is_some())
                    .collect();
                if moving.len() > motion::MAX_ANIMATED && told.insert(("count", 0)) {
                    let rec = &scene.records[moving[motion::MAX_ANIMATED]];
                    errors.push(Problem::new(
                        "too-many-animations",
                        format!(
                            "{} elements are animated at once; at most {} are allowed.",
                            moving.len(),
                            motion::MAX_ANIMATED
                        ),
                        rec.line,
                        rec.column,
                    ));
                }
                for i in moving {
                    let rec = &scene.records[i];
                    let Some(motion) = &rec.motion else { continue };
                    let mut tell = |bag: &mut ProblemBag, code: &'static str, text: String| {
                        if told.insert((code, rec.uid)) {
                            bag.push(Problem::new(code, text, rec.line, rec.column));
                        }
                    };
                    if let Some(rate) = motion.flashes() {
                        tell(errors, "animation-flashes", format!(
                            "The animation of `<{}>` changes its light {rate:.0} times a second. At most {} are allowed (WCAG 2.3.1): make it slower.",
                            rec.tag, motion::MAX_CHANGES_PER_SECOND
                        ));
                    }
                    if motion.lasts() > motion::LONG_SECONDS {
                        tell(warnings, "animation-too-long", format!(
                            "The animation of `<{}>` goes on for more than {} seconds and nobody can pause it here (WCAG 2.2.2). Let it end, with `animation-iteration-count`.",
                            rec.tag, motion::LONG_SECONDS
                        ));
                    }
                    if let Some(slot) = over_slots(&scene, i).first() {
                        tell(errors, "animation-over-slot", format!(
                            "At {}x{}{what}, the animated `<{}>` can come over the protected slot `<ap-slot name=\"{slot}\">` while it runs. Keep everything it does away from the slots.",
                            vw as u32, vh as u32, rec.tag
                        ));
                    }
                }
            }
        }
    }
}

/// The slots that an animated element, or something in it, can touch.
fn over_slots(scene: &Scene, animated: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let slots: Vec<usize> = (0..scene.records.len())
        .filter(|i| scene.records[*i].kind == BoxKind::Slot)
        .collect();
    for (n, item) in scene.items.iter().enumerate() {
        let rec = &scene.records[n];
        if !scene.is_in(n, animated) || !rec.visible() {
            continue;
        }
        let draws = match rec.kind {
            BoxKind::Element => rec.paints_box(),
            _ => true,
        };
        if !draws {
            continue;
        }
        // Words that only fade, under a slot: the slot is drawn over them.
        let mut only_fades = rec.kind == BoxKind::Text;
        let mut at = Some(n);
        while let Some(i) = at {
            only_fades &= scene.records[i]
                .motion
                .as_ref()
                .is_none_or(|m| m.only_fades());
            at = scene.records[i].parent;
        }
        for slot in &slots {
            let s = &scene.items[*slot];
            let part = intersect((s.x, s.y, s.w, s.h), item.reach);
            if part.2 > 0.5 && part.3 > 0.5 && !only_fades {
                let name = scene.records[*slot].slot_name.clone().unwrap_or_default();
                if !out.contains(&name) {
                    out.push(name);
                }
            }
        }
    }
    out
}

/// The `[data-…]` of the page's selectors, with their values.
fn asked_attrs(sheet: &Stylesheet) -> BTreeSet<(String, String)> {
    sheet
        .rules
        .iter()
        .flat_map(|r| &r.selectors)
        .flat_map(|s| &s.parts)
        .flat_map(|(_, c)| &c.attrs)
        .filter(|a| a.name.starts_with("data-"))
        .map(|a| {
            (
                a.name.clone(),
                a.value.clone().unwrap_or_else(|| "true".into()),
            )
        })
        .collect()
}

/// The states a page can be seen in: every preset, and every value that a
/// `[data-…]` selector of the page names.
pub fn all_attrs(sheet: &Stylesheet) -> Vec<Attrs> {
    let now = Local::now();
    let mut out: Vec<Attrs> = Vec::new();
    let names: BTreeSet<String> = asked_attrs(sheet)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    let mut add = |mut attrs: Attrs| {
        // What no selector asks for makes no difference.
        attrs.retain(|name, _| names.contains(name));
        if !out.contains(&attrs) {
            out.push(attrs);
        }
    };
    let named = asked_attrs(sheet);
    let second = named.contains(&("data-screen".into(), "second".into()));
    for preset in PreviewPreset::ALL {
        let (attrs, page) = preset_attrs(*preset, now);
        if page && (second || !preset.is_second_screen()) {
            add(attrs);
        }
    }
    let login = preset_attrs(PreviewPreset::Login, now).0;
    for (name, value) in named.into_iter().take(64) {
        // The questions of the host stand over the page.
        if name == "data-screen"
            && matches!(
                value.as_str(),
                "second" | "shutdown" | "keyboard" | "conversation"
            )
        {
            continue;
        }
        let mut attrs = login.clone();
        attrs.insert(name, value);
        add(attrs);
    }
    out
}

/// Boxes looked at for hidden text at most. A page that needs more is not
/// reported on: better no warning than a false one.
const MAX_LOOKS: usize = 150_000;

/// Text that no state, fold, link or moment brings into view (H20). Only for
/// the check: the greeter shows no warnings.
pub fn hidden_text(doc: &HtmlDoc, sheet: &Stylesheet, warnings: &mut ProblemBag) {
    let first = &PageView::first(doc, false);
    let mut looks = 0;
    // Every text by its element and place in it, with why it is not seen.
    let mut left: BTreeMap<(usize, usize), (String, &Element, String)> = BTreeMap::new();
    let mut links: Vec<usize> = Vec::new();
    let mut by_id: BTreeMap<&str, usize> = BTreeMap::new();
    let mut skip: BTreeSet<usize> = BTreeSet::new();
    each(doc, &mut |el| {
        if let Some(id) = el.id() {
            by_id.entry(id).or_insert(el.uid);
        }
        if el.tag == "svg" || el.tag == "ap-slot" {
            el.walk(&mut |e| {
                skip.insert(e.uid);
            });
        }
    });
    each(doc, &mut |el| {
        if let Some(Ok(Link::Page(id))) = el.attr("href").map(read_link) {
            links.extend(by_id.get(id));
        }
        if skip.contains(&el.uid) {
            return;
        }
        for (n, child) in el.children.iter().enumerate() {
            if let Node::Text(text) = child {
                let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                if !text.is_empty() {
                    left.insert((el.uid, n), (text, el, "it is not displayed".into()));
                }
            }
        }
    });

    let mut open = first.clone();
    each(doc, &mut |el| {
        if el.tag == "details" {
            open.open.insert(el.uid);
        }
    });
    let mut views = vec![first.clone()];
    if open.open != first.open {
        views.push(open);
    }
    if !sheet.keyframes.is_empty() {
        for view in views.clone() {
            for t in [0.0, 0.25, 0.5, 1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 60.0] {
                views.push(PageView {
                    moment: Moment::At(t),
                    ..view.clone()
                });
            }
        }
    }
    let screens = screens(sheet);
    for attrs in all_attrs(sheet) {
        for (vw, vh) in &screens {
            for view in &views {
                if left.is_empty() {
                    return;
                }
                let build = Build {
                    doc,
                    sheet,
                    vw: *vw,
                    vh: *vh,
                    zoom: 1.0,
                    root: &attrs,
                    view,
                };
                let Ok(now) = scene(&build, &mut |r, k, a| measure_approx(r, k, a)) else {
                    continue;
                };
                looks += now.records.len();
                if looks > MAX_LOOKS {
                    return;
                }
                look(&now, *vw, *vh, &mut left);
                // After a link brought its target into view.
                if view.moment == Moment::Rest && !left.is_empty() {
                    for target in &links {
                        let mut view = view.clone();
                        now.scroll_to(doc, *target, &mut view.scroll);
                        if view.scroll.is_empty() {
                            continue;
                        }
                        let build = Build {
                            doc,
                            sheet,
                            vw: *vw,
                            vh: *vh,
                            zoom: 1.0,
                            root: &attrs,
                            view: &view,
                        };
                        if let Ok(after) = scene(&build, &mut |r, k, a| measure_approx(r, k, a)) {
                            looks += after.records.len();
                            look(&after, *vw, *vh, &mut left);
                        }
                    }
                }
            }
        }
    }
    for (text, el, why) in left.into_values() {
        let short: String = text.chars().take(60).collect();
        let dots = if short.len() < text.len() { "…" } else { "" };
        warnings.push(
            Problem::new(
                "hidden-text",
                format!("Nobody can see the text \"{short}{dots}\" in `<{}>` in any state of the login screen: {why}. Show it or remove it (H20).", el.tag),
                el.line,
                el.column,
            )
            .with_param("tag", el.tag.as_str()),
        );
    }
}

/// Take out the texts that can be seen now, and note why the others cannot.
fn look(
    scene: &Scene,
    vw: f32,
    vh: f32,
    left: &mut BTreeMap<(usize, usize), (String, &Element, String)>,
) {
    for (place, i) in scene.order.iter().enumerate() {
        let rec = &scene.records[*i];
        if rec.kind != BoxKind::Text || !rec.runs.iter().any(|r| left.contains_key(&r.from)) {
            continue;
        }
        let item = &scene.items[*i];
        let seen = scene.seen(*i, vw, vh);
        let away = seen.2 * seen.3 < 0.1 * (item.w * item.h) || seen.2 < 1.0 || seen.3 < 1.0;
        let mut behind: Option<Option<Vec<Rgba>>> = None;
        for run in &rec.runs {
            if !left.contains_key(&run.from) {
                continue;
            }
            let size = run.style.font_size.unwrap_or(16.0);
            let ink = run.style.color;
            let why = if size < 8.0 {
                Some(format!("its size is {size:.0}px"))
            } else if run.style.visibility.as_deref() == Some("hidden") {
                Some("it has `visibility: hidden`".into())
            } else if away {
                Some("it is off the screen or cut off".into())
            } else if item.opacity * ink.map_or(1.0, |c| f32::from(c.a) / 255.0) < 0.1 {
                Some("it is transparent".into())
            } else if covered(scene, place, seen) {
                Some("something is drawn over it".into())
            } else {
                let behind = behind.get_or_insert_with(|| backdrop(scene, place, seen));
                match (ink, behind) {
                    (Some(ink), Some(colors))
                        if colors.iter().all(|c| {
                            over(
                                Rgba {
                                    a: (f32::from(ink.a) * item.opacity) as u8,
                                    ..ink
                                },
                                *c,
                            )
                            .contrast_ratio(*c)
                                < 1.15
                        }) =>
                    {
                        Some("it has the colour of its background".into())
                    }
                    _ => None,
                }
            };
            match why {
                None => {
                    left.remove(&run.from);
                }
                Some(why) => {
                    if let Some(entry) = left.get_mut(&run.from) {
                        entry.2 = why;
                    }
                }
            }
        }
    }
}

fn over(top: Rgba, below: Rgba) -> Rgba {
    let a = f32::from(top.a) / 255.0;
    let mix = |t: u8, b: u8| (f32::from(t) * a + f32::from(b) * (1.0 - a)).round() as u8;
    Rgba::rgb(
        mix(top.r, below.r),
        mix(top.g, below.g),
        mix(top.b, below.b),
    )
}

fn holds(item: &Item, part: Rect) -> bool {
    let both = intersect(part, (item.x, item.y, item.w, item.h));
    let both = item.clip.map_or(both, |c| intersect(c, both));
    both.2 * both.3 >= 0.9 * part.2 * part.3
}

fn covered(scene: &Scene, place: usize, part: Rect) -> bool {
    scene.order[place + 1..].iter().any(|i| {
        let (rec, item) = (&scene.records[*i], &scene.items[*i]);
        rec.kind == BoxKind::Element
            && rec.visible()
            && item.opacity >= 0.95
            && rec.style.background_color.is_some_and(|c| c.a >= 242)
            && holds(item, part)
    })
}

/// The colours that can be behind a text; `None`: a picture, or the login
/// screen's own background.
fn backdrop(scene: &Scene, place: usize, part: Rect) -> Option<Vec<Rgba>> {
    let mut colors: Option<Vec<Rgba>> = None;
    for i in &scene.order[..place] {
        let (rec, item) = (&scene.records[*i], &scene.items[*i]);
        if !rec.visible() || !holds(item, part) {
            continue;
        }
        let mut lay = |layer: Option<&[Rgba]>| {
            let Some(layer) = layer else {
                colors = None;
                return;
            };
            let faded = |c: &Rgba| Rgba {
                a: (f32::from(c.a) * item.opacity).round() as u8,
                ..*c
            };
            colors = if layer.iter().all(|c| faded(c).a >= 250) {
                Some(layer.to_vec())
            } else {
                colors.as_ref().map(|below| {
                    layer
                        .iter()
                        .flat_map(|c| below.iter().map(move |b| over(faded(c), *b)))
                        .take(64)
                        .collect()
                })
            };
        };
        match rec.kind {
            BoxKind::Element => {
                if let Some(c) = rec.style.background_color.filter(|c| c.a > 0) {
                    lay(Some(&[c]));
                }
                for picture in commas(rec.style.get("background-image").unwrap_or("none"))
                    .iter()
                    .rev()
                {
                    let stops = call(picture, "linear-gradient")
                        .or_else(|| call(picture, "radial-gradient"));
                    if let Some(stops) = stops {
                        let list: Vec<Rgba> = commas(stops)
                            .iter()
                            .filter_map(|s| parse_color(words(s).first()?))
                            .collect();
                        lay(Some(&list));
                    } else if picture != "none" {
                        lay(None);
                    }
                }
            }
            BoxKind::Image | BoxKind::Svg => lay(None),
            _ => {}
        }
    }
    colors
}
