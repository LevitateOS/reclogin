//! Pure-Rust Agent Page renderer (`taffy` Flexbox/Grid/Block + `tiny-skia` +
//! `cosmic-text` + `resvg`): the page, and over it the login controls that
//! the host draws in the slots. [`super::layout`] says where everything is,
//! [`super::draw`] paints the page's own boxes.
//!
//! Renders completely offline inside `reclogin-greeter`'s Landlock/seccomp
//! sandbox with zero browser, zero JavaScript, and zero C headers.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::rc::Rc;

use anyhow::Result;
use chrono::Local;
use taffy::geometry::Size as TaffySize;
use taffy::style::AvailableSpace;
use tiny_skia::{FillRule, Paint, Pixmap, Rect as SkiaRect, Stroke, StrokeDash, Transform};

use super::css::{parse_color, parse_length_px, ComputedStyle, Rgba, Stylesheet};
use super::draw::{self, rounded_rect_path};
use super::html::{is_safe_local_asset_url, read_link, Element, HtmlDoc, Link, Node};
use super::layout::{
    each, fit_intrinsic, intersect, measure_approx, scene, BoxKind, BoxRecord, Build, Measured,
    PageView, Playing, Rect, Scene,
};
use super::verify;
use crate::brand::{Palette, Rgb};
use crate::protocol::{MessageKind, PowerAction, RunningSession, State};
use crate::ui::form::{guest_running, Focus, Row, Screen, Shown};
use crate::ui::paint::icons::{self, Icon};
use crate::ui::paint::text::{Face, Style as TextStyle, Text};
use crate::ui::paint::{zoom, Area, Look, Painter};
use crate::ui::screens::login::Line;
use crate::ui::screens::{self, login, Target};
use crate::ui::stage::Stage;
use chrono::{Datelike, TimeZone};

/// What [`LoadedPage::draw_moving`] leaves behind, as in [`Drawn`].
pub struct Moved {
    pub next: Option<f32>,
    pub playing: Playing,
}

/// Loaded, validated Agent Page ready to draw on every frame with cached assets.
pub struct LoadedPage {
    pub doc: HtmlDoc,
    pub sheet: Stylesheet,
    /// `sheet` for the zooms of the screens that are there.
    zoomed: RefCell<Vec<(f32, Rc<Stylesheet>)>>,
    /// Decoded PNG assets keyed by `"brand/<file>"` or `"assets/<file>"`.
    pub(super) images: BTreeMap<String, Pixmap>,
    /// Pre-parsed SVG trees keyed by `"brand/<file>"` or `"assets/<file>"`.
    pub(super) svg_assets: BTreeMap<String, resvg::usvg::Tree>,
    /// Pre-parsed inline `<svg>` trees keyed by `(line, column)`.
    pub(super) inline_svgs: BTreeMap<(usize, usize), resvg::usvg::Tree>,
    pub has_session_slot: bool,
    pub has_layout_slot: bool,
    pub has_osk_slot: bool,
    pub fingerprint: String,
}

/// What a frame of the page leaves behind.
#[derive(Default)]
pub struct Drawn {
    pub hits: Vec<(Area, Target)>,
    /// The summaries and links that can have the focus, in their order.
    pub stops: Vec<usize>,
    /// Seconds until the picture changes by itself; `None`: it does not.
    pub next: Option<f32>,
    /// When its animations began; `None`: the page itself is not shown.
    pub playing: Option<Playing>,
}

impl LoadedPage {
    pub fn with_fingerprint(mut self, fingerprint: String) -> Self {
        self.fingerprint = fingerprint;
        self
    }

    pub fn compile(
        doc: HtmlDoc,
        sheet: Stylesheet,
        brand_dir: &Path,
        assets_dir: Option<&Path>,
    ) -> Self {
        let mut images = BTreeMap::new();
        let mut svg_assets = BTreeMap::new();
        let mut inline_svgs = BTreeMap::new();

        for node in &doc.roots {
            if let Node::Element(el) = node {
                collect_assets(
                    el,
                    brand_dir,
                    assets_dir,
                    &mut images,
                    &mut svg_assets,
                    &mut inline_svgs,
                );
            }
        }
        // Also preload local URLs referenced in CSS rules.
        for rule in &sheet.rules {
            for decl in &rule.declarations {
                let val = &decl.value;
                let mut rest = val.as_str();
                while let Some(idx) = rest.to_ascii_lowercase().find("url(") {
                    let after = &rest[idx + 4..];
                    if let Some(close) = after.find(')') {
                        let raw = after[..close]
                            .trim()
                            .trim_matches(|c| c == '"' || c == '\'');
                        load_asset_url(raw, brand_dir, assets_dir, &mut images, &mut svg_assets);
                        rest = &after[close + 1..];
                    } else {
                        break;
                    }
                }
            }
        }

        let has_session_slot = doc.slots.contains_key("session");
        let has_layout_slot = doc.slots.contains_key("layout");
        let has_osk_slot = doc.slots.contains_key("osk");

        LoadedPage {
            doc,
            sheet,
            zoomed: RefCell::default(),
            images,
            svg_assets,
            inline_svgs,
            has_session_slot,
            has_layout_slot,
            has_osk_slot,
            fingerprint: String::new(),
        }
    }

    /// The stylesheet with its lengths in device pixels.
    fn sheet_at(&self, zoom: f32) -> Rc<Stylesheet> {
        let mut all = self.zoomed.borrow_mut();
        if let Some((_, sheet)) = all.iter().find(|(z, _)| *z == zoom) {
            return sheet.clone();
        }
        if all.len() >= 4 {
            all.remove(0);
        }
        let sheet = Rc::new(self.sheet.zoomed(zoom));
        all.push((zoom, sheet.clone()));
        sheet
    }

    /// The size of a picture in device pixels.
    pub(super) fn picture_size(&self, source: &str, zoom: f32) -> Option<(f32, f32)> {
        let png = self
            .images
            .get(source)
            .map(|p| (p.width() as f32, p.height() as f32));
        png.or_else(|| {
            self.svg_assets
                .get(source)
                .map(|t| (t.size().width(), t.size().height()))
        })
        .filter(|(w, h)| *w > 0.0 && *h > 0.0)
        .map(|(w, h)| (w * zoom, h * zoom))
    }

    /// Where everything on the page is.
    fn scene(
        &self,
        look: &mut Look,
        (vw, vh): (f32, f32),
        view: &login::View,
        page: &PageView,
    ) -> Result<Scene> {
        self.scene_in(&build_state_attrs(view, false), look, (vw, vh), view, page)
    }

    /// The same with the attributes of another state on the root element.
    fn scene_in(
        &self,
        root: &BTreeMap<String, String>,
        look: &mut Look,
        (vw, vh): (f32, f32),
        view: &login::View,
        page: &PageView,
    ) -> Result<Scene> {
        let zoom = zoom(vw, vh);
        let build = Build {
            doc: &self.doc,
            sheet: &self.sheet_at(zoom),
            vw,
            vh,
            zoom,
            root,
            view: page,
        };
        scene(&build, &mut |rec, known, available| {
            if rec.kind == BoxKind::Slot {
                let slot = rec.slot_name.as_deref().unwrap_or("");
                let (w, h) = measure_slot(slot, view, self, vw / zoom, vh / zoom);
                let size = TaffySize {
                    width: known.width.unwrap_or(w * zoom),
                    height: known.height.unwrap_or(h * zoom),
                };
                return (size, None);
            }
            measure_real(rec, known, available, look, self, zoom)
        })
    }

    /// The person pressed a summary or a link. Opens or closes, or brings
    /// the target into view; `false`: nothing changed.
    pub fn activate(
        &self,
        look: &mut Look,
        size: (u32, u32),
        view: &login::View,
        page: &mut PageView,
        uid: usize,
    ) -> bool {
        let mut fold = None;
        let mut target = None;
        let mut ids: BTreeMap<&str, usize> = BTreeMap::new();
        each(&self.doc, &mut |el| {
            if let Some(id) = el.id() {
                ids.entry(id).or_insert(el.uid);
            }
            if el.tag == "details" && el.elements().any(|e| e.tag == "summary" && e.uid == uid) {
                fold = Some(el.uid);
            }
            if el.uid == uid && el.tag == "a" {
                target = el.attr("href").and_then(|h| read_link(h).ok());
            }
        });
        let mut next = page.clone();
        if let Some(fold) = fold {
            if !next.open.remove(&fold) {
                next.open.insert(fold);
            }
        } else if let Some(Link::Page(id)) = target {
            // A website is never opened: the login screen has no browser,
            // starts no program and uses no network.
            let Some(goal) = ids.get(id) else {
                return false;
            };
            self.reveal(look, size, view, &mut next, *goal);
        }
        if next == *page || !self.slots_stay(look, size, view, page, &next) {
            return false;
        }
        *page = next;
        true
    }

    /// Bring an element into view: open what it is in, and scroll.
    pub fn reveal(
        &self,
        look: &mut Look,
        size: (u32, u32),
        view: &login::View,
        page: &mut PageView,
        uid: usize,
    ) {
        each(&self.doc, &mut |el| {
            if el.tag == "details" {
                let mut inside = false;
                for child in el.elements().filter(|e| e.tag != "summary") {
                    child.walk(&mut |e| inside |= e.uid == uid);
                }
                if inside {
                    page.open.insert(el.uid);
                }
            }
        });
        if let Ok(scene) = self.scene(look, (size.0 as f32, size.1 as f32), view, page) {
            scene.scroll_to(&self.doc, uid, &mut page.scroll);
        }
    }

    /// Whether nothing is wrong with a slot after a press that was not wrong
    /// before it: hidden, faded, disabled, too small, off the screen,
    /// covered, or in the way of something that moves. The check looked at
    /// each fold by itself and at usual screens; this is the combination the
    /// person asks for, on this screen, with the real text. The folds stay as
    /// they are when the login goes on, so every state is looked at.
    fn slots_stay(
        &self,
        look: &mut Look,
        size: (u32, u32),
        view: &login::View,
        now: &PageView,
        next: &PageView,
    ) -> bool {
        let size = (size.0 as f32, size.1 as f32);
        let present = build_state_attrs(view, false);
        let mut states = vec![present.clone()];
        for state in verify::all_attrs(&self.sheet) {
            // Also for the person who is chosen here.
            if let (true, Some(user)) = (state.contains_key("data-user"), present.get("data-user"))
            {
                let mut own = state.clone();
                own.insert("data-user".to_string(), user.clone());
                if !states.contains(&own) {
                    states.push(own);
                }
            }
            if !states.contains(&state) {
                states.push(state);
            }
        }
        states.iter().all(|root| {
            let mut faults = |page: &PageView| {
                let scene = self.scene_in(root, look, size, view, page).ok()?;
                Some(verify::slot_faults(
                    &self.doc,
                    &scene,
                    size.0,
                    size.1,
                    zoom(size.0, size.1),
                ))
            };
            match (faults(now), faults(next)) {
                (Some(now), Some(next)) => next.is_subset(&now),
                _ => false,
            }
        })
    }

    /// Render the Agent Page (plus cohesive, host-protected overlays) into `target`.
    pub fn draw(
        &self,
        look: &mut Look,
        target: &mut Pixmap,
        view: &login::View,
        page: &PageView,
    ) -> Result<Drawn> {
        let (vw, vh) = (target.width() as f32, target.height() as f32);
        let on = draw::Screen { vw, vh };

        // Fill base with brand sunken surface in case the page has transparent edges.
        let base_bg = look.brand.palette.surface_sunken;
        target.fill(tiny_skia::Color::from_rgba8(
            base_bg.0, base_bg.1, base_bg.2, 255,
        ));

        let is_overlay = !matches!(view.form.shown(view.state), Shown::Page(_));
        let scene = self.scene(look, (vw, vh), view, page)?;
        let root_theme = root_theme(&scene, look, vw, vh);

        // Paint the Agent Page's root canvas first (background image, gradient,
        // color, border). For protected modal states (`conversation`, `shutdown`,
        // `keyboard`), skip child cards/text/slots and apply a protective scrim
        // so author HTML can never ghost behind or spoof PAM/power/OSK UI (H16),
        // then render the host-owned screen with the page's resolved
        // `--reclogin-*` palette and radius tokens.
        if is_overlay {
            {
                let mut painter = look.begin_raw(target);
                for i in &scene.order {
                    let rec = &scene.records[*i];
                    if rec.kind == BoxKind::Element && rec.parent.is_none() {
                        paint_page_item(self, &mut painter, &scene, *i, on);
                    }
                }
                fill_scrim(painter.pixmap_mut(), root_theme.surface_sunken, 155);
            }
            let mut painter =
                look.begin_overlay(target, root_theme.to_palette(), root_theme.radius);
            screens::draw(&mut painter, view);
            return Ok(Drawn {
                hits: painter.into_hits(),
                ..Drawn::default()
            });
        }

        let mut painter = look.begin_raw(target);
        let mut session_anchor: Option<(f32, f32, f32, f32, SlotTheme)> = None;
        let mut auth_anchor: Option<(f32, f32, f32, f32, SlotTheme)> = None;
        // The page first, then the slots: nothing of the page is ever above
        // a control, at any moment of an animation.
        let (slots, own): (Vec<usize>, Vec<usize>) = scene
            .order
            .iter()
            .partition(|i| scene.records[**i].kind == BoxKind::Slot);
        let mut stops: BTreeSet<usize> = BTreeSet::new();
        let mut ring: Vec<Rect> = Vec::new();
        for i in own {
            for (uid, area) in paint_page_item(self, &mut painter, &scene, i, on) {
                let item = &scene.items[i];
                let screen = intersect(area, (0.0, 0.0, vw, vh));
                let seen = item.clip.map_or(screen, |c| intersect(c, screen));
                let there = seen.2 > 0.5 && seen.3 > 0.5;
                if there || item.clip.is_some() {
                    stops.insert(uid);
                }
                if there {
                    if scene.records[i].style.pointer_events.as_deref() != Some("none") {
                        painter.hit_raw(seen.0, seen.1, seen.2, seen.3, Target::Page(uid));
                    }
                    if page.focus == Some(uid) {
                        ring.push(seen);
                    }
                }
            }
        }
        // The host's own controls are drawn in the page's pixels.
        let z = zoom(vw, vh);
        let (pw, ph) = (vw / z, vh / z);
        painter.set_scale(z);
        for r in ring {
            draw_focus_ring(&mut painter, in_page(r, z));
        }
        for i in slots {
            let (rec, item) = (&scene.records[i], &scene.items[i]);
            let fs = rec.style.font_size.unwrap_or(16.0);
            let theme = SlotTheme::from_style(&rec.style, painter.palette(), fs, vw, vh);
            let (x, y, w, h) = in_page((item.x, item.y, item.w, item.h), z);
            // A link under a slot cannot be pressed through it.
            painter.hit_raw(item.x, item.y, item.w, item.h, Target::Slot);
            if rec.visible() && item.w > 0.0 && item.h > 0.0 && item.opacity > 0.01 {
                draw::paint_box(self, painter.pixmap_mut(), rec, item, on);
                let name = rec.slot_name.as_deref().unwrap_or("");
                let s = slot_scale(pw, ph);
                draw_slot(&mut painter, name, view, self, &theme, x, y, w, h, s);
            }
            match rec.slot_name.as_deref() {
                Some("session") => session_anchor = Some((x, y, w, h, theme)),
                Some("auth") => auth_anchor = Some((x, y, w, h, theme)),
                _ => {}
            }
        }

        // Subtle safety bar at bottom-left if optional layout / osk slots were omitted
        // and the computer actually needs them.
        if (!self.has_layout_slot && view.state.layouts.len() > 1) || !self.has_osk_slot {
            draw_omitted_safety_bar(
                &mut painter,
                view,
                &root_theme,
                pw,
                ph,
                !self.has_layout_slot && view.state.layouts.len() > 1,
                !self.has_osk_slot,
            );
        }

        // Always draw open session menu on top of everything, anchored near
        // the session slot and themed with its resolved `--reclogin-*` tokens.
        if view.form.menu().is_some() {
            let anchor = session_anchor.as_ref().or(auth_anchor.as_ref());
            let menu_theme = anchor.map_or(&root_theme, |a| &a.4);
            let rect = anchor.map(|a| (a.0, a.1, a.2, a.3));
            draw_session_menu_overlay(&mut painter, view, menu_theme, rect, pw, ph);
        }

        Ok(Drawn {
            hits: painter.into_hits(),
            stops: stops.into_iter().collect(),
            next: scene.next,
            playing: Some(scene.playing),
        })
    }

    /// Draw the next moment of the page's animations into `target`, which
    /// holds the picture before it, with nothing else changed since. Only the
    /// part of the screen they move in is painted again, and where things can
    /// be pressed stays as it was. `None`: that part is large or near a
    /// control, or a link moves, and [`LoadedPage::draw`] must do it.
    pub fn draw_moving(
        &self,
        look: &mut Look,
        target: &mut Pixmap,
        view: &login::View,
        page: &PageView,
    ) -> Option<Moved> {
        let (vw, vh) = (target.width() as f32, target.height() as f32);
        if view.form.menu().is_some() || !matches!(view.form.shown(view.state), Shown::Page(_)) {
            return None;
        }
        let mut scene = self.scene(look, (vw, vh), view, page).ok()?;
        let z = zoom(vw, vh);
        // Everywhere the animated boxes can be, with their shadows.
        let (mut x0, mut y0, mut x1, mut y1) = (vw, vh, 0.0f32, 0.0f32);
        for (rec, item) in scene
            .records
            .iter()
            .zip(&scene.items)
            .filter(|(_, item)| item.animated)
        {
            // How far a shadow goes is not worked out here.
            if rec.style.get("box-shadow").is_some_and(|s| s != "none") {
                return None;
            }
            // Letters can stand out of their line, and a long word out of
            // its box.
            let mut r = item.reach;
            let mut by = 6.0 * z;
            if rec.kind == BoxKind::Text {
                by += rec
                    .runs
                    .iter()
                    .filter_map(|run| run.style.font_size)
                    .fold(16.0 * z, f32::max);
                let over = (draw::text_width(&mut look.text, rec, item) - item.w).max(0.0);
                r = (r.0 - over, r.1, r.2 + 2.0 * over, r.3);
            }
            let r = (r.0 - by, r.1 - by, r.2 + 2.0 * by, r.3 + 2.0 * by);
            (x0, y0) = (x0.min(r.0), y0.min(r.1));
            (x1, y1) = (x1.max(r.0 + r.2), y1.max(r.1 + r.3));
        }
        let (x0, y0) = (x0.max(0.0).floor(), y0.max(0.0).floor());
        let (x1, y1) = (x1.min(vw).ceil(), y1.min(vh).ceil());
        let part = (x0, y0, x1 - x0, y1 - y0);
        if part.2 < 1.0 || part.3 < 1.0 {
            // All of it is off the screen.
            return Some(Moved {
                next: scene.next,
                playing: scene.playing,
            });
        }
        let touches = |r: Rect| {
            let both = intersect(part, r);
            both.2 > 0.0 && both.3 > 0.0
        };
        let bar = !self.has_layout_slot || !self.has_osk_slot;
        let near_control = scene.records.iter().zip(&scene.items).any(|(rec, item)| {
            rec.kind == BoxKind::Slot
                && (rec.style.get("box-shadow").is_some_and(|s| s != "none")
                    || touches((
                        item.x - 24.0 * z,
                        item.y - 24.0 * z,
                        item.w + 48.0 * z,
                        item.h + 48.0 * z,
                    )))
        });
        if part.2 * part.3 > 0.5 * vw * vh
            || near_control
            || (bar && y1 > vh - (0.1 * vh).max(160.0 * z))
        {
            return None;
        }
        let paint: Vec<usize> = scene
            .order
            .iter()
            .copied()
            .filter(|i| {
                let (rec, item) = (&scene.records[*i], &scene.items[*i]);
                // Text and shadows can reach past their box.
                let reaches = rec.kind == BoxKind::Text
                    || rec.style.get("box-shadow").is_some_and(|s| s != "none");
                rec.kind != BoxKind::Slot
                    && (reaches
                        || touches((item.x - 2.0, item.y - 2.0, item.w + 4.0, item.h + 4.0)))
            })
            .collect();
        for item in &mut scene.items {
            item.x -= x0;
            item.y -= y0;
            item.clip = item.clip.map(|c| (c.0 - x0, c.1 - y0, c.2, c.3));
        }
        let mut patch = Pixmap::new(part.2 as u32, part.3 as u32)?;
        let base = look.brand.palette.surface_sunken;
        patch.fill(tiny_skia::Color::from_rgba8(base.0, base.1, base.2, 255));
        {
            let mut painter = look.begin_raw(&mut patch);
            let mut ring = Vec::new();
            for i in paint {
                for (uid, r) in
                    paint_page_item(self, &mut painter, &scene, i, draw::Screen { vw, vh })
                {
                    if scene.items[i].animated {
                        return None;
                    }
                    let seen = intersect(r, (-x0, -y0, vw, vh));
                    let seen = scene.items[i].clip.map_or(seen, |c| intersect(c, seen));
                    if seen.2 > 0.5 && seen.3 > 0.5 && page.focus == Some(uid) {
                        ring.push(seen);
                    }
                }
            }
            painter.set_scale(z);
            for r in ring {
                draw_focus_ring(&mut painter, in_page(r, z));
            }
        }
        let (left, wide) = (x0 as usize * 4, part.2 as usize * 4);
        let across = target.width() as usize * 4;
        for (n, row) in patch.data().chunks_exact(wide).enumerate() {
            let at = (y0 as usize + n) * across + left;
            target.data_mut()[at..at + wide].copy_from_slice(row);
        }
        Some(Moved {
            next: scene.next,
            playing: scene.playing,
        })
    }

    /// Render the secondary-monitor ambient screen with `[data-screen="second"]`
    /// styling, zero interactive slots, and zero hit areas. Nothing moves there.
    pub fn draw_second(&self, look: &mut Look, target: &mut Pixmap, state: &State) -> Result<()> {
        let (vw, vh) = (target.width() as f32, target.height() as f32);
        let on = draw::Screen { vw, vh };
        let base_bg = look.brand.palette.surface_sunken;
        target.fill(tiny_skia::Color::from_rgba8(
            base_bg.0, base_bg.1, base_bg.2, 255,
        ));

        let mut state_attrs = BTreeMap::new();
        state_attrs.insert("data-screen".to_string(), "second".to_string());
        if guest_running(state) {
            state_attrs.insert("data-guest-running".to_string(), "true".to_string());
        }
        let page = PageView::first(&self.doc, state.reduced_motion);
        let zoom = zoom(vw, vh);
        let build = Build {
            doc: &self.doc,
            sheet: &self.sheet_at(zoom),
            vw,
            vh,
            zoom,
            root: &state_attrs,
            view: &page,
        };
        let scene = scene(&build, &mut |rec, known, available| {
            if rec.kind == BoxKind::Slot {
                measure_approx(rec, known, available)
            } else {
                measure_real(rec, known, available, look, self, zoom)
            }
        })?;
        let root_theme = root_theme(&scene, look, vw, vh);
        let has_second_rule = stylesheet_mentions_screen(&self.sheet, "second");
        {
            let mut painter = look.begin_raw(target);
            for i in &scene.order {
                let rec = &scene.records[*i];
                if rec.kind == BoxKind::Slot
                    || (!has_second_rule && (rec.kind != BoxKind::Element || rec.parent.is_some()))
                {
                    continue;
                }
                paint_page_item(self, &mut painter, &scene, *i, on);
            }
            if !has_second_rule {
                fill_scrim(painter.pixmap_mut(), root_theme.surface_sunken, 125);
            }
        }
        let mut painter = look.begin_overlay(target, root_theme.to_palette(), root_theme.radius);
        screens::second::draw(&mut painter);
        Ok(())
    }
}

fn root_theme(scene: &Scene, look: &Look, vw: f32, vh: f32) -> SlotTheme {
    let palette = look.brand.palette;
    let root = scene.records.iter().find(|r| r.kind == BoxKind::Element);
    root.map_or_else(
        || SlotTheme::from_palette(palette),
        |r| SlotTheme::from_style(&r.style, palette, r.style.font_size.unwrap_or(16.0), vw, vh),
    )
}

/// Paint one box of the page itself; gives back where its summaries and
/// links are.
fn paint_page_item(
    page: &LoadedPage,
    p: &mut Painter,
    scene: &Scene,
    i: usize,
    on: draw::Screen,
) -> Vec<(usize, Rect)> {
    let (rec, item) = (&scene.records[i], &scene.items[i]);
    let mut out = Vec::new();
    if item.w <= 0.0 || item.h <= 0.0 {
        return out;
    }
    let drawn = rec.visible() && item.opacity > 0.01;
    match rec.kind {
        BoxKind::Element => {
            if drawn {
                draw::paint_box(page, p.pixmap_mut(), rec, item, on);
            }
            if rec.visible() && matches!(rec.tag.as_str(), "summary" | "a") {
                out.push((rec.uid, (item.x, item.y, item.w, item.h)));
            }
        }
        BoxKind::Image | BoxKind::Svg if drawn => {
            draw::paint_picture(page, p.pixmap_mut(), rec, item, on);
        }
        BoxKind::Marker(open) if drawn => draw::paint_marker(p, rec, item, open),
        BoxKind::Text if rec.visible() => {
            let (block, x) = draw::paint_text(p, rec, item);
            let links: BTreeSet<usize> = rec.runs.iter().filter_map(|r| r.link).collect();
            // A link with a box of its own has that as its place.
            for uid in links
                .into_iter()
                .filter(|uid| scene.element(*uid).is_none())
            {
                for (lx, ly, w, h) in Text::places(&block, |n| {
                    rec.runs.get(n).is_some_and(|r| r.link == Some(uid))
                }) {
                    out.push((uid, (x + lx, item.y + ly, w, h)));
                }
            }
        }
        _ => {}
    }
    out
}

/// The focus on a summary or link: a light and a dark line in the colours of
/// the system, so it shows on every page.
fn draw_focus_ring(p: &mut Painter, (x, y, w, h): Rect) {
    let palette = p.palette();
    stroke_rrect(
        p,
        x - 5.0,
        y - 3.0,
        w + 10.0,
        h + 6.0,
        0.0,
        1.0,
        palette.surface_sunken,
    );
    stroke_rrect(
        p,
        x - 4.0,
        y - 2.0,
        w + 8.0,
        h + 4.0,
        0.0,
        2.0,
        palette.accent,
    );
    stroke_rrect(p, x - 2.0, y, w + 4.0, h, 0.0, 1.0, palette.surface_sunken);
}

fn fill_scrim(pixmap: &mut Pixmap, color: Rgb, alpha: u8) {
    let mut paint = Paint::default();
    paint.set_color_rgba8(color.0, color.1, color.2, alpha);
    if let Some(rect) = SkiaRect::from_xywh(0.0, 0.0, pixmap.width() as f32, pixmap.height() as f32)
    {
        pixmap.fill_rect(rect, &paint, Transform::identity(), None);
    }
}

fn stylesheet_mentions_screen(sheet: &Stylesheet, screen_name: &str) -> bool {
    sheet.rules.iter().any(|r| {
        r.selectors.iter().any(|sel| {
            sel.parts.iter().any(|(_, comp)| {
                comp.attrs
                    .iter()
                    .any(|a| a.name == "data-screen" && a.value.as_deref() == Some(screen_name))
            })
        })
    })
}

pub(super) fn build_state_attrs(
    view: &login::View,
    second_screen: bool,
) -> BTreeMap<String, String> {
    let mut attrs = BTreeMap::new();
    let screen = if second_screen {
        "second"
    } else {
        match view.form.shown(view.state) {
            Shown::PowerQuestion(_) => "shutdown",
            Shown::Keyboard => "keyboard",
            Shown::Conversation => "conversation",
            Shown::Page(Screen::Login) => "login",
            Shown::Page(Screen::Return) => "return",
            Shown::Page(Screen::Guest) => "guest",
            Shown::Page(Screen::Other) => "other",
            Shown::Page(Screen::NoUsers) => "no-users",
        }
    };
    if !second_screen {
        attrs.insert("data-state".to_string(), view.form.stage.name().to_string());
    }
    attrs.insert("data-screen".to_string(), screen.to_string());
    if let Row::User(name) = &view.form.row {
        attrs.insert("data-user".to_string(), name.clone());
    }
    if matches!(view.form.notice, Some((MessageKind::Error, _)))
        || view
            .form
            .messages()
            .iter()
            .any(|(kind, _)| *kind == MessageKind::Error)
    {
        attrs.insert("data-error".to_string(), "true".to_string());
    }
    if !view.form.stage.listens() {
        attrs.insert("data-busy".to_string(), "true".to_string());
    }
    if view.form.caps_lock {
        attrs.insert("data-caps-lock".to_string(), "true".to_string());
    }
    if view.form.menu().is_some() {
        attrs.insert("data-menu-open".to_string(), "true".to_string());
    }
    if guest_running(view.state) {
        attrs.insert("data-guest-running".to_string(), "true".to_string());
    }
    if let Some(action) = view.form.question() {
        let val = match action {
            PowerAction::Restart => "restart",
            PowerAction::ShutDown => "shut-down",
            PowerAction::Sleep => "sleep",
        };
        attrs.insert("data-power-action".to_string(), val.to_string());
    }
    attrs
}

// ---------------------------------------------------------------------------
// Asset loading

fn collect_assets(
    el: &Element,
    brand_dir: &Path,
    assets_dir: Option<&Path>,
    images: &mut BTreeMap<String, Pixmap>,
    svg_assets: &mut BTreeMap<String, resvg::usvg::Tree>,
    inline_svgs: &mut BTreeMap<(usize, usize), resvg::usvg::Tree>,
) {
    if el.tag == "img" {
        if let Some(src) = el.attr("src") {
            load_asset_url(src, brand_dir, assets_dir, images, svg_assets);
        }
    }
    if el.tag == "svg" {
        if let Some(markup) = &el.svg_markup {
            let opt = resvg::usvg::Options::default();
            let resolvers = resvg::usvg::Resolvers::default();
            if let Ok(tree) = resvg::usvg::Tree::from_str(markup, &opt, &resolvers) {
                inline_svgs.insert((el.line, el.column), tree);
            }
        }
        return;
    }
    for child in &el.children {
        if let Node::Element(c) = child {
            collect_assets(c, brand_dir, assets_dir, images, svg_assets, inline_svgs);
        }
    }
}

fn load_asset_url(
    raw: &str,
    brand_dir: &Path,
    assets_dir: Option<&Path>,
    images: &mut BTreeMap<String, Pixmap>,
    svg_assets: &mut BTreeMap<String, resvg::usvg::Tree>,
) {
    if images.contains_key(raw) || svg_assets.contains_key(raw) {
        return;
    }
    let Ok((prefix, file)) = is_safe_local_asset_url(raw) else {
        return;
    };
    let path = match prefix {
        "brand" => {
            let bg = brand_dir.join("backgrounds").join(file);
            if bg.is_file() {
                bg
            } else {
                brand_dir.join(file)
            }
        }
        "assets" => {
            let Some(dir) = assets_dir else {
                return;
            };
            dir.join(file)
        }
        _ => return,
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return;
    };
    if raw.to_ascii_lowercase().ends_with(".svg") {
        let opt = resvg::usvg::Options::default();
        let resolvers = resvg::usvg::Resolvers::default();
        if let Ok(tree) = resvg::usvg::Tree::from_data(&bytes, &opt, &resolvers) {
            svg_assets.insert(raw.to_string(), tree);
        }
    } else if let Ok(pixmap) = Pixmap::decode_png(&bytes) {
        images.insert(raw.to_string(), pixmap);
    }
}

// ---------------------------------------------------------------------------
// Sizes

fn measure_real(
    rec: &BoxRecord,
    known: TaffySize<Option<f32>>,
    available: TaffySize<AvailableSpace>,
    look: &mut Look,
    page: &LoadedPage,
    zoom: f32,
) -> Measured {
    match rec.kind {
        BoxKind::Text => {
            let spans = draw::spans(rec, look.brand.palette.text, 1.0);
            let block = draw::lay(&mut look.text, rec, &spans, rec.room(known, available));
            let size = TaffySize {
                width: known.width.unwrap_or(block.width.ceil()),
                height: known.height.unwrap_or(block.height.ceil()),
            };
            (size, Text::baseline(&block))
        }
        BoxKind::Image => {
            let (w, h) = rec
                .img_src
                .as_deref()
                .and_then(|s| page.picture_size(s, zoom))
                .unwrap_or((120.0 * zoom, 80.0 * zoom));
            (fit_intrinsic(known, w, h), None)
        }
        BoxKind::Svg => {
            let (w, h) = rec
                .svg_key
                .and_then(|k| page.inline_svgs.get(&k))
                .map_or((48.0, 48.0), |t| (t.size().width(), t.size().height()));
            (fit_intrinsic(known, w * zoom, h * zoom), None)
        }
        BoxKind::Marker(_) => {
            let line = look
                .text
                .line_height(&draw::text_style(&rec.style, Rgb(0, 0, 0)));
            let size = TaffySize {
                width: known.width.unwrap_or(0.0),
                height: known.height.unwrap_or(line),
            };
            (size, None)
        }
        BoxKind::Element | BoxKind::Slot => measure_approx(rec, known, available),
    }
}

/// A place on the screen in the page's pixels.
fn in_page((x, y, w, h): Rect, zoom: f32) -> Rect {
    (x / zoom, y / zoom, w / zoom, h / zoom)
}

/// Small screens have smaller controls; [`zoom`] does the large ones.
fn slot_scale(vw: f32, vh: f32) -> f32 {
    (vw / 1600.0).min(vh / 900.0).clamp(0.75, 1.0)
}

fn measure_slot(slot: &str, view: &login::View, page: &LoadedPage, vw: f32, vh: f32) -> (f32, f32) {
    let s = slot_scale(vw, vh);
    match slot {
        "users" => {
            let screen = view.form.screen(view.state);
            if screen == Screen::NoUsers {
                return (420.0 * s, 230.0 * s);
            }
            let rows = view.state.users.len() + usize::from(view.state.guest_offered) + 1;
            let row_h = 68.0 * s;
            let h = 30.0 * s + (rows.clamp(2, 6) as f32) * row_h;
            (420.0 * s, h)
        }
        "auth" => {
            let screen = view.form.screen(view.state);
            let mut h = match screen {
                Screen::Other | Screen::NoUsers => 408.0 * s,
                Screen::Guest => {
                    if guest_running(view.state) {
                        354.0 * s
                    } else {
                        334.0 * s
                    }
                }
                Screen::Return => 314.0 * s,
                Screen::Login => 312.0 * s,
            };
            // One line under the field (or above the button) is always
            // there, so words that come and go move nothing.
            let lines = auth_lines(view, screen).len();
            h += lines.saturating_sub(1) as f32 * 26.0 * s;
            if !page.has_session_slot && view.form.picker_place(view.state) {
                h += 48.0 * s;
            }
            (560.0 * s, h)
        }
        "power" => {
            let count = usize::from(view.state.power.sleep)
                + usize::from(view.state.power.restart)
                + usize::from(view.state.power.shut_down);
            ((count.max(1) as f32) * 116.0 * s, 44.0 * s)
        }
        "session" => (260.0 * s, 40.0 * s),
        "clock" => (240.0 * s, 94.0 * s),
        "brand" => (240.0 * s, 44.0 * s),
        "layout" => {
            let extra = view.state.layouts.len().saturating_sub(1) as f32 * 88.0 * s;
            (180.0 * s + extra, 44.0 * s)
        }
        "osk" => (210.0 * s, 44.0 * s),
        _ => (120.0 * s, 40.0 * s),
    }
}

// ---------------------------------------------------------------------------
// Host-drawn protected `<ap-slot>` widgets themed via CSS custom properties

struct SlotTheme {
    surface: Rgb,
    surface_sunken: Rgb,
    surface_raised: Rgb,
    text: Rgb,
    text_secondary: Rgb,
    text_muted: Rgb,
    accent: Rgb,
    accent_ink: Rgb,
    action: Rgb,
    on_action: Rgb,
    rule: Rgb,
    bad: Rgb,
    ok: Rgb,
    warn: Rgb,
    radius: f32,
}

impl SlotTheme {
    fn from_palette(pal: Palette) -> Self {
        Self {
            surface: pal.surface,
            surface_sunken: pal.surface_sunken,
            surface_raised: pal.surface_raised,
            text: pal.text,
            text_secondary: pal.text_secondary,
            text_muted: pal.text_muted,
            accent: pal.accent,
            accent_ink: pal.accent_ink,
            action: pal.action,
            on_action: pal.on_action,
            rule: pal.rule,
            bad: pal.bad,
            ok: pal.ok,
            warn: pal.warn,
            radius: 0.0,
        }
    }

    fn to_palette(&self) -> Palette {
        Palette {
            surface: self.surface,
            surface_raised: self.surface_raised,
            surface_sunken: self.surface_sunken,
            text: self.text,
            text_secondary: self.text_secondary,
            text_muted: self.text_muted,
            rule: self.rule,
            accent: self.accent,
            accent_ink: self.accent_ink,
            action: self.action,
            on_action: self.on_action,
            bad: self.bad,
            warn: self.warn,
            ok: self.ok,
        }
    }

    fn from_style(cs: &ComputedStyle, pal: Palette, fs: f32, vw: f32, vh: f32) -> Self {
        let hook = |name: &str, fallback: Rgb| -> Rgb {
            cs.var(name)
                .and_then(|v| parse_color(&v))
                .map(Rgba::to_rgb)
                .unwrap_or(fallback)
        };
        let text = cs
            .var("--reclogin-text")
            .and_then(|v| parse_color(&v))
            .or(cs.color)
            .map(Rgba::to_rgb)
            .unwrap_or(pal.text);
        let radius = cs
            .var("--reclogin-radius")
            .and_then(|v| parse_length_px(&v, fs, vw, vh))
            .map_or(0.0, |r| r / zoom(vw, vh))
            .clamp(0.0, 24.0);
        Self {
            surface: hook("--reclogin-surface", pal.surface),
            surface_sunken: hook("--reclogin-surface-sunken", pal.surface_sunken),
            surface_raised: hook("--reclogin-surface-raised", pal.surface_raised),
            text,
            text_secondary: hook("--reclogin-text-secondary", pal.text_secondary),
            text_muted: hook("--reclogin-text-muted", pal.text_muted),
            accent: hook("--reclogin-accent", pal.accent),
            accent_ink: hook("--reclogin-accent-ink", pal.accent_ink),
            action: hook("--reclogin-action", pal.action),
            on_action: hook("--reclogin-on-action", pal.on_action),
            rule: hook("--reclogin-rule", pal.rule),
            bad: hook("--reclogin-bad", pal.bad),
            ok: hook("--reclogin-ok", pal.ok),
            warn: hook("--reclogin-warn", pal.warn),
            radius,
        }
    }
}

fn fill_rrect(p: &mut Painter, x: f32, y: f32, w: f32, h: f32, r: f32, color: Rgb) {
    let k = p.scale();
    let (x, y, w, h) = p.to_device_rect(x, y, w, h);
    if let Some(path) = rounded_rect_path(x, y, w, h, r * k) {
        let mut paint = Paint::default();
        paint.set_color_rgba8(color.0, color.1, color.2, 255);
        paint.anti_alias = true;
        p.pixmap_mut().fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn stroke_rrect(p: &mut Painter, x: f32, y: f32, w: f32, h: f32, r: f32, bw: f32, color: Rgb) {
    let k = p.scale();
    let (x, y, w, h) = p.to_device_rect(x, y, w, h);
    let (r, bw) = (r * k, bw * k);
    let half = bw / 2.0;
    if let Some(path) = rounded_rect_path(
        x + half,
        y + half,
        (w - bw).max(0.0),
        (h - bw).max(0.0),
        (r - half).max(0.0),
    ) {
        let mut paint = Paint::default();
        paint.set_color_rgba8(color.0, color.1, color.2, 255);
        paint.anti_alias = true;
        let stroke = Stroke {
            width: bw,
            ..Default::default()
        };
        p.pixmap_mut()
            .stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

#[allow(clippy::too_many_arguments)]
fn stroke_dashed_rrect(p: &mut Painter, x: f32, y: f32, w: f32, h: f32, r: f32, color: Rgb) {
    let k = p.scale();
    let (x, y, w, h) = p.to_device_rect(x, y, w, h);
    let (r, bw) = (r * k, k);
    let half = bw / 2.0;
    if let Some(path) = rounded_rect_path(
        x + half,
        y + half,
        (w - bw).max(0.0),
        (h - bw).max(0.0),
        (r - half).max(0.0),
    ) {
        let mut paint = Paint::default();
        paint.set_color_rgba8(color.0, color.1, color.2, 255);
        paint.anti_alias = false;
        let stroke = Stroke {
            width: bw,
            dash: StrokeDash::new(vec![3.0 * k, 3.0 * k], 0.0),
            ..Default::default()
        };
        p.pixmap_mut()
            .stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_slot(
    p: &mut Painter,
    slot: &str,
    v: &login::View,
    page: &LoadedPage,
    t: &SlotTheme,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    s: f32,
) {
    match slot {
        "brand" => draw_brand_slot(p, t, x, y, w, h, s),
        "clock" => draw_clock_slot(p, v, t, x, y, w, h, s),
        "users" => draw_users_slot(p, v, t, x, y, w, h, s),
        "auth" => draw_auth_slot(p, v, page, t, x, y, w, h, s),
        "session" => draw_session_slot(p, v, t, x, y, w, h, s),
        "power" => draw_power_slot(p, v, t, x, y, w, h, s),
        "layout" => draw_layout_slot(p, v, t, x, y, w, h, s),
        "osk" => draw_osk_slot(p, t, x, y, w, h, s),
        _ => {}
    }
}

fn draw_brand_slot(p: &mut Painter, t: &SlotTheme, x: f32, y: f32, _w: f32, h: f32, s: f32) {
    let name = p.brand().name.clone();
    let style = TextStyle::new(Face::Serif, 30.0 * s, t.text).tracking(-0.02);
    let mark_size = (34.0 * s).min(h);
    let cy = y + h / 2.0;
    p.mark(x, cy - mark_size / 2.0, mark_size, t.accent);
    let laid = p.lay(&[(&name, style)], None, false);
    p.put(&laid, x + mark_size + 14.0 * s, cy - laid.height / 2.0);
}

#[allow(clippy::too_many_arguments)]
fn draw_clock_slot(
    p: &mut Painter,
    v: &login::View,
    t: &SlotTheme,
    x: f32,
    y: f32,
    w: f32,
    _h: f32,
    s: f32,
) {
    let clock = p.lay(
        &[(
            &v.clock.time,
            TextStyle::new(Face::SerifDisplay, 52.0 * s, t.text)
                .tracking(-0.03)
                .line_height(1.0),
        )],
        Some(w),
        true,
    );
    p.put(&clock, x + (w - clock.width).max(0.0), y);
    let mut cy = y + clock.height + 4.0 * s;
    let date = p.lay(
        &[(
            &v.clock.date,
            TextStyle::new(Face::Sans, 14.0 * s, t.text_secondary),
        )],
        Some(w),
        true,
    );
    p.put(&date, x + (w - date.width).max(0.0), cy);
    cy += date.height + 4.0 * s;
    let mut host = v.state.hostname.to_uppercase();
    if let Some(root) = &v.state.root {
        if !host.is_empty() {
            host.push_str(" · ");
        }
        host.push_str("ROOT ");
        host.push_str(root);
    }
    let host_l = p.lay(
        &[(
            &host,
            TextStyle::new(Face::Sans, 11.0 * s, t.text_muted).tracking(0.14),
        )],
        Some(w),
        true,
    );
    p.put(&host_l, x + (w - host_l.width).max(0.0), cy);
}

#[allow(clippy::too_many_arguments)]
fn draw_users_slot(
    p: &mut Painter,
    v: &login::View,
    t: &SlotTheme,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    s: f32,
) {
    let label_style = TextStyle::new(Face::Sans, 11.0 * s, t.text_muted).tracking(0.14);
    let label_h = p.line_height(&label_style);
    p.text("WHO IS LOGGING IN", label_style, x, y);
    let list_top = y + label_h + 18.0 * s;
    p.rule_h(x, list_top, w, 1.0, t.rule);

    if v.form.screen(v.state) == Screen::NoUsers {
        let mut ny = list_top + 1.0 + 22.0 * s;
        let title = p.lay(
            &[(
                "No account on this computer is listed here.",
                TextStyle::new(Face::Serif, 27.0 * s, t.text)
                    .tracking(-0.01)
                    .line_height(1.15),
            )],
            Some(w),
            false,
        );
        p.put(&title, x, ny);
        ny += title.height + 14.0 * s;
        let body = p.lay(
            &[(
                "Accounts are made during installation. An administrator can add one from a text console.",
                TextStyle::new(Face::Sans, 15.0 * s, t.text_secondary).line_height(1.5),
            )],
            Some(w),
            false,
        );
        p.put(&body, x, ny);
        ny += body.height + 14.0 * s;
        let key_style = TextStyle::new(Face::Sans, 13.0 * s, t.text_secondary);
        let mut kx = x;
        let key_h = p.line_height(&key_style) + 8.0 * s;
        for k in ["Ctrl", "Alt", "F2"] {
            let kl = p.lay(&[(k, key_style)], None, false);
            let kw = kl.width + 16.0 * s;
            stroke_rrect(p, kx, ny, kw, key_h, t.radius.min(4.0), 1.0, t.rule);
            p.put(&kl, kx + 8.0 * s, ny + (key_h - kl.height) / 2.0);
            kx += kw + 8.0 * s;
        }
        let after = p.lay(
            &[(
                "opens one.",
                TextStyle::new(Face::Sans, 15.0 * s, t.text_muted),
            )],
            None,
            false,
        );
        p.put(&after, kx, ny + (key_h - after.height) / 2.0);
        p.rule_h(x, ny + key_h + 22.0 * s, w, 1.0, t.rule);
        return;
    }

    let mut ry = list_top + 1.0;
    let total_rows = (v.state.users.len() + usize::from(v.state.guest_offered) + 1).max(1);
    let room = (y + h - ry).max(40.0);
    let row_h = (68.0 * s).min(room / total_rows.min(6) as f32).max(40.0);
    let avatar = (40.0 * s).min(row_h - 14.0).max(28.0);
    let num_w = 24.0 * s;
    let gap1 = 16.0 * s;
    let gap2 = 18.0 * s;
    let av_x = x + num_w + gap1;
    let name_x = av_x + avatar + gap2;
    let max_fit = (room / row_h).floor().max(1.0) as usize;
    let above_other = v.state.users.len() + usize::from(v.state.guest_offered);
    let at = match &v.form.row {
        Row::User(_) => v.form.chosen(v.state).map_or(0, |(i, _)| i),
        Row::Guest => v.state.users.len(),
        Row::Other => v.state.users.len() + 1,
    };
    let shown = login::window(above_other, max_fit.saturating_sub(1), at);

    for (i, user) in v.state.users.iter().enumerate() {
        if !shown.contains(&i) {
            continue;
        }
        let chosen = v.form.row == Row::User(user.name.clone());
        let cy = ry + (row_h - 1.0) / 2.0;
        let num = format!("{:02}", i + 1);
        let nl = p.lay(
            &[(
                &num,
                TextStyle::new(
                    Face::Sans,
                    12.0 * s,
                    if chosen { t.accent } else { t.text_muted },
                )
                .tabular(),
            )],
            None,
            false,
        );
        p.put(&nl, x, cy - nl.height / 2.0);
        if chosen {
            fill_rrect(
                p,
                av_x,
                cy - avatar / 2.0,
                avatar,
                avatar,
                t.radius.min(10.0),
                t.accent,
            );
        } else {
            stroke_rrect(
                p,
                av_x,
                cy - avatar / 2.0,
                avatar,
                avatar,
                t.radius.min(10.0),
                1.0,
                t.rule,
            );
        }
        let init: String = user
            .real_name
            .chars()
            .next()
            .map(|c| c.to_uppercase().collect())
            .unwrap_or_default();
        let il = p.lay(
            &[(
                &init,
                TextStyle::new(
                    Face::Serif,
                    22.0 * s,
                    if chosen {
                        t.accent_ink
                    } else {
                        t.text_secondary
                    },
                ),
            )],
            None,
            false,
        );
        p.put(&il, av_x + (avatar - il.width) / 2.0, cy - il.height / 2.0);
        let mut name_room = (x + w - name_x).max(40.0);
        if user.logged_in {
            let tag = p.lay(
                &[(
                    "LOGGED IN",
                    TextStyle::new(Face::Sans, 11.0 * s, t.accent).tracking(0.14),
                )],
                None,
                false,
            );
            let tx = x + w - tag.width;
            p.put(&tag, tx, cy - tag.height / 2.0);
            let dot = 7.0 * s;
            fill_rrect(
                p,
                tx - 8.0 * s - dot,
                cy - dot / 2.0,
                dot,
                dot,
                t.radius.min(dot / 2.0),
                t.accent,
            );
            name_room -= tag.width + dot + 20.0 * s;
        }
        let ulabel = p.lay(
            &[(
                &user.real_name,
                TextStyle::new(
                    Face::Serif,
                    27.0 * s,
                    if chosen { t.text } else { t.text_secondary },
                )
                .tracking(-0.01),
            )],
            Some(name_room.max(40.0)),
            true,
        );
        p.put(&ulabel, name_x, cy - ulabel.height / 2.0);
        if chosen && v.form.focus == Focus::Users {
            stroke_rrect(
                p,
                x - 2.0,
                ry,
                w + 4.0,
                row_h - 1.0,
                t.radius.min(6.0),
                1.0,
                t.accent,
            );
        }
        p.rule_h(x, ry + row_h - 1.0, w, 1.0, t.rule);
        p.hit(x, ry, w, row_h, Target::User(i));
        ry += row_h;
    }

    if v.state.guest_offered && shown.contains(&v.state.users.len()) && ry + row_h <= y + h + 1.0 {
        let chosen = v.form.row == Row::Guest;
        let cy = ry + (row_h - 1.0) / 2.0;
        let ic = (20.0 * s).min(avatar - 8.0);
        if chosen {
            fill_rrect(
                p,
                av_x,
                cy - avatar / 2.0,
                avatar,
                avatar,
                t.radius.min(10.0),
                t.accent,
            );
            p.icon(
                &icons::USER_BOLD,
                av_x + (avatar - ic) / 2.0,
                cy - ic / 2.0,
                ic,
                t.accent_ink,
            );
        } else {
            stroke_rrect(
                p,
                av_x,
                cy - avatar / 2.0,
                avatar,
                avatar,
                t.radius.min(10.0),
                1.0,
                t.rule,
            );
            p.icon(
                &icons::USER,
                av_x + (avatar - ic) / 2.0,
                cy - ic / 2.0,
                ic,
                t.text_secondary,
            );
        }
        let gl = p.lay(
            &[(
                "Guest",
                TextStyle::new(
                    Face::Serif,
                    27.0 * s,
                    if chosen { t.text } else { t.text_secondary },
                )
                .tracking(-0.01),
            )],
            None,
            false,
        );
        p.put(&gl, name_x, cy - gl.height / 2.0);
        if guest_running(v.state) {
            let tag = p.lay(
                &[(
                    "LOGGED IN",
                    TextStyle::new(Face::Sans, 11.0 * s, t.accent).tracking(0.14),
                )],
                None,
                false,
            );
            let tx = x + w - tag.width;
            p.put(&tag, tx, cy - tag.height / 2.0);
            let dot = 7.0 * s;
            fill_rrect(
                p,
                tx - 8.0 * s - dot,
                cy - dot / 2.0,
                dot,
                dot,
                t.radius.min(dot / 2.0),
                t.accent,
            );
        } else if !chosen && w >= 330.0 * s {
            let note = p.lay(
                &[(
                    "Nothing is kept after logout",
                    TextStyle::new(Face::Sans, 13.0 * s, t.text_muted),
                )],
                Some((x + w - (name_x + gl.width + 12.0 * s)).max(40.0)),
                true,
            );
            p.put(&note, x + w - note.width, cy - note.height / 2.0);
        }
        if chosen && v.form.focus == Focus::Users {
            stroke_rrect(
                p,
                x - 2.0,
                ry,
                w + 4.0,
                row_h - 1.0,
                t.radius.min(6.0),
                1.0,
                t.accent,
            );
        }
        p.rule_h(x, ry + row_h - 1.0, w, 1.0, t.rule);
        p.hit(x, ry, w, row_h, Target::Guest);
        ry += row_h;
    }

    if ry + 32.0 <= y + h + 1.0 {
        let chosen = v.form.row == Row::Other;
        let rh = row_h.min(y + h - ry);
        let cy = ry + (rh - 1.0) / 2.0;
        let ic = (18.0 * s).min(avatar - 8.0);
        if chosen {
            fill_rrect(
                p,
                av_x,
                cy - avatar / 2.0,
                avatar,
                avatar,
                t.radius.min(10.0),
                t.accent,
            );
            p.icon(
                &icons::PLUS_BOLD,
                av_x + (avatar - ic) / 2.0,
                cy - ic / 2.0,
                ic,
                t.accent_ink,
            );
        } else {
            stroke_dashed_rrect(
                p,
                av_x,
                cy - avatar / 2.0,
                avatar,
                avatar,
                t.radius.min(10.0),
                t.rule,
            );
            p.icon(
                &icons::PLUS,
                av_x + (avatar - ic) / 2.0,
                cy - ic / 2.0,
                ic,
                t.text_muted,
            );
        }
        let ol = p.lay(
            &[(
                "Other user…",
                TextStyle::new(
                    Face::Sans,
                    16.0 * s,
                    if chosen { t.text } else { t.text_secondary },
                ),
            )],
            None,
            false,
        );
        p.put(&ol, name_x, cy - ol.height / 2.0);
        if chosen && v.form.focus == Focus::Users {
            stroke_rrect(
                p,
                x - 2.0,
                ry,
                w + 4.0,
                rh - 1.0,
                t.radius.min(6.0),
                1.0,
                t.accent,
            );
        }
        p.rule_h(x, ry + rh - 1.0, w, 1.0, t.rule);
        p.hit(x, ry, w, rh, Target::OtherUser);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_auth_slot(
    p: &mut Painter,
    v: &login::View,
    page: &LoadedPage,
    t: &SlotTheme,
    x: f32,
    y: f32,
    w: f32,
    _h: f32,
    s: f32,
) {
    let screen = v.form.screen(v.state);
    let first_name = v.form.chosen(v.state).map(|(_, u)| {
        u.real_name
            .split_whitespace()
            .next()
            .unwrap_or(&u.name)
            .to_string()
    });
    let guest_back = screen == Screen::Guest && guest_running(v.state);
    let g_size = match screen {
        Screen::Other | Screen::NoUsers => 76.0 * s,
        _ => 84.0 * s,
    };
    let g_style = TextStyle::new(Face::SerifDisplay, g_size, t.text)
        .tracking(-0.035)
        .line_height(0.98);
    let (title, name_part): (String, Option<String>) = match screen {
        Screen::Guest if guest_back => ("Back to ".into(), Some("the guest session.".into())),
        Screen::Guest => ("Log in as ".into(), Some("a guest.".into())),
        Screen::Other => ("Log in as ".into(), Some("someone else.".into())),
        Screen::NoUsers => ("Log in with ".into(), Some("a user name.".into())),
        Screen::Return => {
            let n = first_name.clone().unwrap_or_default();
            ("Back to ".into(), Some(format!("{n}'s desktop.")))
        }
        Screen::Login => match &first_name {
            Some(n) => (format!("{}, ", v.clock.greeting), Some(format!("{n}."))),
            None => (format!("{}.", v.clock.greeting), None),
        },
    };
    let mut spans: Vec<(&str, TextStyle)> = vec![(&title, g_style)];
    if let Some(n) = &name_part {
        spans.push((n, g_style.italic().with_color(t.accent)));
    }
    let greeting = p.lay(&spans, Some(w), false);
    p.put(&greeting, x, y);
    let mut cy = y + greeting.height + 30.0 * s;

    let field_w = w.min(560.0 * s);
    let field_h = 60.0 * s;

    if screen.has_user_name() {
        let (_, lh) = p.text(
            "User name",
            TextStyle::new(Face::Sans, 12.0 * s, t.text_secondary),
            x,
            cy,
        );
        cy += lh + 10.0 * s;
        fill_rrect(p, x, cy, field_w, field_h, t.radius, t.surface_sunken);
        let border_c = if v.form.focus == Focus::UserName {
            t.accent
        } else {
            t.rule
        };
        stroke_rrect(p, x, cy, field_w, field_h, t.radius, 1.0, border_c);
        let ul = p.lay(
            &[(
                &v.form.user_name,
                TextStyle::new(Face::Sans, 20.0 * s, t.text),
            )],
            None,
            false,
        );
        p.put_clipped(
            &ul,
            x + 20.0 * s,
            cy + (field_h - ul.height) / 2.0,
            (x + 2.0, cy + 2.0, field_w - 4.0, field_h - 4.0),
        );
        if v.form.focus == Focus::UserName {
            p.fill_rect(
                x + 20.0 * s + ul.width,
                cy + (field_h - 28.0 * s) / 2.0,
                2.0,
                28.0 * s,
                t.text,
            );
        }
        p.hit(x, cy, field_w, field_h, Target::UserName);
        cy += field_h + 18.0 * s;
    }

    if screen.has_password() {
        let (_, lh) = p.text(
            "Password",
            TextStyle::new(Face::Sans, 12.0 * s, t.text_secondary),
            x,
            cy,
        );
        cy += lh + 10.0 * s;
        let failed = login::failed(v.form);
        fill_rrect(p, x, cy, field_w, field_h, t.radius, t.surface_sunken);
        let (bw, bc) = if failed {
            (2.0, t.bad)
        } else if v.form.focus == Focus::Password {
            (1.0, t.accent)
        } else {
            (1.0, t.rule)
        };
        stroke_rrect(p, x, cy, field_w, field_h, t.radius, bw, bc);
        let text_room = field_w - field_h;
        let count = v.form.password.chars().count();
        let pstyle = TextStyle::new(Face::Sans, 22.0 * s, t.text).tracking(0.2);
        let dots = if v.form.show_password {
            v.form.password.as_str().to_string()
        } else {
            "•".repeat(count)
        };
        let laid = p.lay(&[(&dots, pstyle)], None, false);
        let pad_x = 20.0 * s;
        let shift = (laid.width - (text_room - 2.0 * pad_x)).max(0.0);
        p.put_clipped(
            &laid,
            x + pad_x - shift,
            cy + (field_h - laid.height) / 2.0,
            (x + 2.0, cy + 2.0, text_room - 4.0, field_h - 4.0),
        );
        if v.form.focus == Focus::Password {
            p.fill_rect(
                x + pad_x - shift + if count == 0 { 0.0 } else { laid.width },
                cy + (field_h - 28.0 * s) / 2.0,
                2.0,
                28.0 * s,
                t.text,
            );
        }
        p.hit(x, cy, text_room, field_h, Target::Password);
        let eye_x = x + text_room;
        p.rule_v(eye_x, cy + bw, field_h - 2.0 * bw, 1.0, t.rule);
        let eye: &Icon = if v.form.show_password {
            &icons::EYE_OFF
        } else {
            &icons::EYE
        };
        let eye_sz = 22.0 * s;
        p.icon(
            eye,
            eye_x + (field_h - eye_sz) / 2.0,
            cy + (field_h - eye_sz) / 2.0,
            eye_sz,
            t.text_secondary,
        );
        p.hit(eye_x, cy, field_h, field_h, Target::ShowPassword);
        cy += field_h + 10.0 * s;
    } else {
        // Descriptive lines for Guest / Return screens.
        let copy: Vec<(String, bool)> = match screen {
            Screen::Guest if guest_back => vec![
                (
                    "A guest session is already running on this computer.".into(),
                    false,
                ),
                ("Nothing in it is kept after it ends.".into(), true),
            ],
            Screen::Guest => vec![
                (
                    "A guest gets an empty desktop and needs no password.".into(),
                    false,
                ),
                (
                    "Nothing is kept after logout. Files, settings and browsing are removed."
                        .into(),
                    true,
                ),
                (
                    "A guest cannot change the system or see other people's files.".into(),
                    false,
                ),
            ],
            _ => {
                let first = first_name.clone().unwrap_or_default();
                vec![
                    (
                        format!("{first} is already logged in on this computer."),
                        false,
                    ),
                    (
                        format!("{first}'s desktop asks for the password, not this screen."),
                        true,
                    ),
                ]
            }
        };
        for (text, bright) in copy {
            let col = if bright { t.text } else { t.text_secondary };
            let laid = p.lay(
                &[(
                    &text,
                    TextStyle::new(Face::Sans, 18.0 * s, col).line_height(1.5),
                )],
                Some(w.min(620.0 * s)),
                false,
            );
            p.put(&laid, x, cy);
            cy += laid.height + 10.0 * s;
        }
        let target_user = if guest_back {
            Some("guest".to_string())
        } else {
            v.form.chosen(v.state).map(|(_, u)| u.name.clone())
        };
        if let Some(running) = target_user.as_deref().and_then(|u| running_summary(v, u)) {
            let lbl = p.lay(
                &[(
                    "Session",
                    TextStyle::new(Face::Sans, 15.0 * s, t.text_muted),
                )],
                None,
                false,
            );
            let val = p.lay(
                &[(
                    &running,
                    TextStyle::new(Face::Sans, 15.0 * s, t.text_secondary),
                )],
                None,
                false,
            );
            p.put(&lbl, x, cy);
            p.put(&val, x + lbl.width + 10.0 * s, cy);
            cy += lbl.height.max(val.height) + 10.0 * s;
        }
    }

    if !screen.has_password() {
        cy += 8.0 * s;
    }

    // The same lines as on the built-in screens: PAM's messages, the error,
    // Caps Lock, what the screen waits for, or the layout hint.
    let line_h = p
        .line_height(&TextStyle::new(Face::Sans, 15.0 * s, t.text))
        .max(18.0 * s);
    for line in auth_lines(v, screen) {
        let (text, size, col, icon): (&str, f32, Rgb, Option<&Icon>) = match &line {
            Line::Hint(text) => (text, 13.0, t.text_muted, None),
            Line::Words(text) => (text, 15.0, t.text, None),
            Line::Caps => ("Caps Lock is on.", 15.0, t.warn, Some(&icons::CAPS)),
            Line::Notice(MessageKind::Error, text) => (text, 15.0, t.bad, Some(&icons::ALERT)),
            Line::Notice(MessageKind::Success, text) => (text, 15.0, t.ok, Some(&icons::CHECK)),
            Line::Notice(MessageKind::Info, text) => (text, 15.0, t.text_secondary, None),
            Line::Room => ("", 15.0, t.text, None),
        };
        let indent = if icon.is_some() { 26.0 * s } else { 0.0 };
        let laid = p.lay(
            &[(text, TextStyle::new(Face::Sans, size * s, col))],
            Some((field_w - indent).max(60.0)),
            false,
        );
        let h = laid.height.max(line_h);
        if let Some(icon) = icon {
            p.icon(icon, x, cy + (line_h - 18.0 * s) / 2.0, 18.0 * s, col);
        }
        if !text.is_empty() {
            p.put(&laid, x + indent, cy + (h - laid.height) / 2.0);
        }
        cy += h + 8.0 * s;
    }

    // Action button
    cy += 22.0 * s;
    let btn_label = match screen {
        Screen::Return => format!(
            "RETURN TO {}'S DESKTOP",
            first_name.unwrap_or_default().to_uppercase()
        ),
        Screen::Guest if guest_back => "RETURN TO THE GUEST SESSION".to_string(),
        Screen::Guest => "START GUEST SESSION".to_string(),
        Screen::Login | Screen::Other | Screen::NoUsers => "LOG IN".to_string(),
    };
    let btn_h = 52.0 * s;
    let next_x = draw_auth_buttons(p, v, t, &btn_label, x, cy, btn_h, s);

    if guest_back && v.form.stage.can_choose() {
        let end_y = cy + btn_h + 22.0 * s;
        let end_l = p.lay(
            &[(
                "End the guest session",
                TextStyle::new(Face::Sans, 15.0 * s, t.text_secondary),
            )],
            None,
            false,
        );
        p.put(&end_l, x, end_y);
        p.rule_h(x, end_y + end_l.height + 2.0, end_l.width, 1.0, t.rule);
        if v.form.focus == Focus::EndGuest {
            stroke_rrect(
                p,
                x - 8.0,
                end_y - 6.0,
                end_l.width + 16.0,
                end_l.height + 14.0,
                t.radius.min(6.0),
                1.0,
                t.accent,
            );
        }
        p.hit(
            x,
            end_y - 6.0,
            end_l.width,
            end_l.height + 14.0,
            Target::EndGuest,
        );
    }

    // Inline fallback session picker if the page omitted `<ap-slot name="session">`.
    if !page.has_session_slot && v.form.picker(v.state) {
        draw_session_slot(
            p,
            v,
            t,
            next_x,
            cy + (btn_h - 40.0 * s) / 2.0,
            (x + w - next_x).max(120.0),
            40.0 * s,
            s,
        );
    }
}

/// The lines of the `auth` slot, the layout hint only on the plain login.
fn auth_lines(v: &login::View, screen: Screen) -> Vec<Line> {
    let mut lines = login::form_lines(v, screen == Screen::Login);
    if !screen.has_password() {
        lines.retain(|l| !matches!(l, Line::Caps));
        if lines.is_empty() {
            lines.push(Line::Room);
        }
    }
    lines
}

/// The buttons of the `auth` slot for what the screen is doing, as the
/// built-in screens have them (`login::buttons`). Returns where the next thing
/// in the row may start.
#[allow(clippy::too_many_arguments)]
fn draw_auth_buttons(
    p: &mut Painter,
    v: &login::View,
    t: &SlotTheme,
    label: &str,
    x: f32,
    y: f32,
    h: f32,
    s: f32,
) -> f32 {
    let style = TextStyle::new(Face::Sans, 13.0 * s, t.text)
        .weight(600)
        .tracking(0.1);
    let gap = 24.0 * s;
    let (waits, beside) = match &v.form.stage {
        Stage::Ready => (false, false),
        Stage::Asked { .. } => (false, true),
        Stage::Auto { .. } => (true, true),
        Stage::Checking { .. } | Stage::Starting { .. } => {
            let cancel = p.lay(&[("CANCEL", style)], None, false);
            let w = cancel.width + 58.0 * s;
            stroke_rrect(p, x, y, w, h, t.radius, 1.0, t.accent);
            p.put(&cancel, x + 29.0 * s, y + (h - cancel.height) / 2.0);
            if v.form.focus == Focus::Cancel {
                stroke_rrect(
                    p,
                    x - 4.0,
                    y - 4.0,
                    w + 8.0,
                    h + 8.0,
                    t.radius + 2.0,
                    1.0,
                    t.text,
                );
            }
            p.hit(x, y, w, h, Target::Cancel);
            return x + w + gap;
        }
        Stage::Cancelling { .. }
        | Stage::Returning { .. }
        | Stage::EndingGuest { .. }
        | Stage::GoingDown { .. } => return x,
    };
    let color = if waits { t.text_muted } else { t.on_action };
    let text = p.lay(&[(label, style.with_color(color))], None, false);
    let pad = 34.0 * s;
    let w = text.width + 2.0 * pad;
    if waits {
        stroke_rrect(p, x, y, w, h, t.radius, 1.0, t.rule);
    } else {
        fill_rrect(p, x, y, w, h, t.radius, t.action);
    }
    p.put(&text, x + pad, y + (h - text.height) / 2.0);
    if v.form.focus == Focus::LogIn {
        stroke_rrect(
            p,
            x - 4.0,
            y - 4.0,
            w + 8.0,
            h + 8.0,
            t.radius + 2.0,
            1.0,
            t.text,
        );
    }
    p.hit(x, y, w, h, Target::LogIn);
    let next = x + w + gap;
    if !beside {
        return next;
    }
    let cancel = p.lay(
        &[(
            "Cancel",
            TextStyle::new(Face::Sans, 15.0 * s, t.text_secondary),
        )],
        None,
        false,
    );
    p.put(&cancel, next, y + (h - cancel.height) / 2.0);
    if v.form.focus == Focus::Cancel {
        stroke_rrect(
            p,
            next - 8.0,
            y,
            cancel.width + 16.0,
            h,
            t.radius.min(8.0),
            1.0,
            t.accent,
        );
    }
    p.hit(next, y, cancel.width, h, Target::Cancel);
    next + cancel.width + gap
}

fn running_summary(v: &login::View, user: &str) -> Option<String> {
    let session: &RunningSession = v
        .state
        .running
        .iter()
        .filter(|s| s.user == user)
        .max_by_key(|s| s.since.unwrap_or(0))?;
    let since = session
        .since
        .and_then(|ts| Local.timestamp_opt(ts, 0).single())
        .map(|at| {
            let time = if v.state.clock_24h {
                at.format("%H:%M").to_string()
            } else {
                at.format("%-I:%M %p").to_string()
            };
            let today = v.clock.now.date_naive();
            let day = at.date_naive();
            if day == today {
                time
            } else if today.pred_opt() == Some(day) {
                format!("yesterday {time}")
            } else {
                format!("{} {} {time}", day.day(), at.format("%b"))
            }
        });
    match (session.name.trim(), since) {
        ("", None) => None,
        ("", Some(s)) => Some(format!("Running since {s}")),
        (n, None) => Some(n.to_string()),
        (n, Some(s)) => Some(format!("{n}, running since {s}")),
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_session_slot(
    p: &mut Painter,
    v: &login::View,
    t: &SlotTheme,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    s: f32,
) {
    if !v.form.picker(v.state) {
        return;
    }
    let Some(session) = v
        .form
        .session
        .as_ref()
        .and_then(|id| v.state.sessions.iter().find(|ses| &ses.id == id))
        .or_else(|| v.state.sessions.first())
    else {
        return;
    };
    let cy = y + h / 2.0;
    let label = p.lay(
        &[(
            "Session",
            TextStyle::new(Face::Sans, 15.0 * s, t.text_muted),
        )],
        None,
        false,
    );
    p.put(&label, x, cy - label.height / 2.0);
    let name_x = x + label.width + 10.0 * s;
    let name = p.lay(
        &[(&session.name, TextStyle::new(Face::Sans, 15.0 * s, t.text))],
        Some((w - label.width - 34.0 * s).max(40.0)),
        true,
    );
    p.put(&name, name_x, cy - name.height / 2.0);
    p.rule_h(
        name_x,
        cy + name.height / 2.0 + 2.0,
        name.width,
        1.0,
        if v.form.menu().is_some() {
            t.accent
        } else {
            t.rule
        },
    );
    let chev = if v.form.menu().is_some() {
        &icons::CHEVRON_UP
    } else {
        &icons::CHEVRON_DOWN
    };
    let csz = 14.0 * s;
    p.icon(
        chev,
        name_x + name.width + 10.0 * s,
        cy - csz / 2.0,
        csz,
        t.text_secondary,
    );
    let hit_w = (name_x + name.width + 10.0 * s + csz - x).min(w);
    if v.form.focus == Focus::Session {
        stroke_rrect(
            p,
            x - 6.0,
            y + 2.0,
            hit_w + 12.0,
            h - 4.0,
            t.radius.min(8.0),
            1.0,
            t.accent,
        );
    }
    p.hit(x, y, hit_w, h, Target::Session);
}

#[allow(clippy::too_many_arguments)]
fn draw_power_slot(
    p: &mut Painter,
    v: &login::View,
    t: &SlotTheme,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    s: f32,
) {
    let mut actions: Vec<(&Icon, &str, PowerAction)> = Vec::new();
    if v.state.power.sleep {
        actions.push((&icons::MOON, "Sleep", PowerAction::Sleep));
    }
    if v.state.power.restart {
        actions.push((&icons::RESTART, "Restart", PowerAction::Restart));
    }
    if v.state.power.shut_down {
        actions.push((&icons::POWER, "Shut down", PowerAction::ShutDown));
    }
    // Not while a login is checked or something ends: drawn quieter then.
    let listens = v.form.stage.listens();
    let color = if listens {
        t.text_secondary
    } else {
        t.text_muted
    };
    let style = TextStyle::new(Face::Sans, 14.0 * s, color);
    let ic = 20.0 * s;
    let gap = 34.0 * s;
    let widths: Vec<f32> = actions
        .iter()
        .map(|(_, label, _)| ic + 10.0 * s + p.lay(&[(label, style)], None, false).width)
        .collect();
    let total: f32 = widths.iter().sum::<f32>() + gap * widths.len().saturating_sub(1) as f32;
    let mut ax = x + (w - total).max(0.0);
    let cy = y + h / 2.0;
    for ((icon, label, action), bw) in actions.into_iter().zip(widths) {
        p.icon(icon, ax, cy - ic / 2.0, ic, style.color);
        let laid = p.lay(&[(label, style)], None, false);
        p.put(&laid, ax + ic + 10.0 * s, cy - laid.height / 2.0);
        if v.form.focus == Focus::Power(action) {
            stroke_rrect(
                p,
                ax - 8.0,
                cy - 20.0 * s,
                bw + 16.0,
                40.0 * s,
                t.radius.min(8.0),
                1.0,
                t.accent,
            );
        }
        if listens {
            p.hit(ax - 4.0, y, bw + 8.0, h, Target::Power(action));
        }
        ax += bw + gap;
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_layout_slot(
    p: &mut Painter,
    v: &login::View,
    t: &SlotTheme,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    s: f32,
) {
    let style = TextStyle::new(Face::Sans, 14.0 * s, t.text_secondary);
    let ic = 20.0 * s;
    let cy = y + h / 2.0;
    p.icon(&icons::KEYBOARD, x, cy - ic / 2.0, ic, t.text_secondary);
    let mut at = x + ic + 10.0 * s;
    if v.state.layouts.len() < 2 {
        let label = v
            .state
            .layouts
            .iter()
            .find(|l| l.name == v.state.current_layout)
            .map(|l| l.label.as_str())
            .unwrap_or(&v.state.current_layout);
        let laid = p.lay(&[(label, style)], Some((x + w - at).max(40.0)), true);
        p.put(&laid, at, cy - laid.height / 2.0);
        at += laid.width;
    } else {
        for (i, layout) in v.state.layouts.iter().enumerate() {
            let current = layout.name == v.state.current_layout;
            let color = if current { t.text } else { t.text_muted };
            let laid = p.lay(&[(&layout.label, style.with_color(color))], None, false);
            if current {
                let top = cy - (laid.height + 3.0) / 2.0;
                p.put(&laid, at, top);
                p.rule_h(at, top + laid.height + 2.0, laid.width, 1.0, t.accent);
            } else {
                p.put(&laid, at, cy - laid.height / 2.0);
            }
            at += laid.width;
            if i + 1 < v.state.layouts.len() {
                at += 10.0 * s;
            }
        }
    }
    let hw = (at - x).max(w);
    if v.form.focus == Focus::Layout {
        stroke_rrect(
            p,
            x - 6.0,
            y + 2.0,
            hw + 12.0,
            h - 4.0,
            t.radius.min(8.0),
            1.0,
            t.accent,
        );
    }
    p.hit(x, y, hw, h, Target::Layout);
}

fn draw_osk_slot(p: &mut Painter, t: &SlotTheme, x: f32, y: f32, w: f32, h: f32, s: f32) {
    let ic = 20.0 * s;
    let cy = y + h / 2.0;
    p.icon(&icons::HAND, x, cy - ic / 2.0, ic, t.text_secondary);
    let laid = p.lay(
        &[(
            "On-screen keyboard",
            TextStyle::new(Face::Sans, 14.0 * s, t.text_secondary),
        )],
        Some((w - ic - 10.0 * s).max(60.0)),
        true,
    );
    p.put(&laid, x + ic + 10.0 * s, cy - laid.height / 2.0);
    p.hit(
        x,
        y,
        w.max(ic + 10.0 * s + laid.width),
        h,
        Target::OnScreenKeyboard,
    );
}

fn draw_omitted_safety_bar(
    p: &mut Painter,
    v: &login::View,
    t: &SlotTheme,
    vw: f32,
    vh: f32,
    show_layout: bool,
    show_osk: bool,
) {
    let s = slot_scale(vw, vh);
    let mut x = 16.0;
    let y = vh - 44.0 * s;
    if show_layout {
        draw_layout_slot(p, v, t, x, y, 160.0 * s, 32.0 * s, s);
        x += 172.0 * s;
    }
    if show_osk {
        draw_osk_slot(p, t, x, y, 180.0 * s, 32.0 * s, s);
    }
}

fn draw_session_menu_overlay(
    p: &mut Painter,
    v: &login::View,
    t: &SlotTheme,
    anchor: Option<(f32, f32, f32, f32)>,
    vw: f32,
    vh: f32,
) {
    let Some(highlight) = v.form.menu() else {
        return;
    };
    let s = slot_scale(vw, vh);
    let w = 300.0 * s;
    let row_h = 50.0 * s;
    let head_style = TextStyle::new(Face::Sans, 11.0 * s, t.text_muted).tracking(0.14);
    let head_h = 12.0 * s + p.line_height(&head_style) + 10.0 * s + 1.0;
    let h = 1.0 + head_h + v.state.sessions.len() as f32 * row_h + 1.0;

    let (mut x, mut y) = match anchor {
        Some((ax, ay, aw, ah)) => {
            let right = ax + aw + 16.0;
            let x = if right + w <= vw - 16.0 {
                right
            } else {
                ax.min(vw - w - 16.0)
            };
            let y = if ay + ah + 8.0 + h <= vh - 16.0 {
                ay + ah + 8.0
            } else {
                ay - h - 8.0
            };
            (x, y)
        }
        None => ((vw - w) / 2.0, (vh - h) / 2.0),
    };
    x = x.clamp(16.0, (vw - w - 16.0).max(16.0));
    y = y.clamp(16.0, (vh - h - 16.0).max(16.0));

    let r = t.radius.min(12.0);
    fill_rrect(p, x, y, w, h, r, t.surface_raised);
    stroke_rrect(p, x, y, w, h, r, 1.0, t.rule);
    p.hit(x, y, w, h, Target::Menu);
    p.text("INSTALLED DESKTOPS", head_style, x + 18.0 * s, y + 12.0 * s);
    p.rule_h(x + 1.0, y + 1.0 + head_h - 1.0, w - 2.0, 1.0, t.rule);
    let mut ry = y + 1.0 + head_h;
    for (i, session) in v.state.sessions.iter().enumerate() {
        let current = v.form.session.as_deref() == Some(session.id.as_str());
        let lifted = i == highlight;
        if lifted {
            p.fill_rect(x + 1.0, ry, w - 2.0, row_h, t.accent);
        }
        let col = if lifted {
            t.accent_ink
        } else if current {
            t.text
        } else {
            t.text_secondary
        };
        let laid = p.lay(
            &[(&session.name, TextStyle::new(Face::Sans, 16.0 * s, col))],
            Some((w - 58.0 * s).max(40.0)),
            true,
        );
        p.put(&laid, x + 18.0 * s, ry + (row_h - laid.height) / 2.0);
        if current {
            let ic = 18.0 * s;
            let check_col = if lifted { t.accent_ink } else { t.accent };
            p.icon(
                &icons::CHECK,
                x + w - 18.0 * s - ic,
                ry + (row_h - ic) / 2.0,
                ic,
                check_col,
            );
        }
        p.hit(x + 1.0, ry, w - 2.0, row_h, Target::SessionOption(i));
        ry += row_h;
    }
}
