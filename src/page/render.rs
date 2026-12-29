//! Pure-Rust Agent Page renderer (`taffy` Flexbox/Grid/Block + `tiny-skia` +
//! `cosmic-text` + `resvg`) plus drawn-page H16 verification.
//!
//! Renders completely offline inside `reclogin-greeter`'s Landlock/seccomp
//! sandbox with zero browser, zero JavaScript, and zero C headers.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use chrono::Local;
use taffy::geometry::{Point, Rect as TaffyRect, Size as TaffySize};
use taffy::prelude::{TaffyAuto, TaffyMaxContent, TaffyMinContent};
use taffy::style::{
    AlignItems, AvailableSpace, Dimension, Display, FlexDirection, FlexWrap, GridAutoFlow,
    GridPlacement, GridTemplateComponent, JustifyContent, LengthPercentage, LengthPercentageAuto,
    MaxTrackSizingFunction, MinTrackSizingFunction, Overflow, Position, Style as TaffyStyle,
    TextAlign as TaffyTextAlign, TrackSizingFunction,
};
use taffy::style_helpers::{fr, length, percent, repeat};
use taffy::{NodeId, TaffyTree};
use tiny_skia::{
    FillRule, FilterQuality, GradientStop, LineCap, LineJoin, LinearGradient, Mask, Paint,
    Path as SkiaPath, PathBuilder, Pixmap, PixmapPaint, RadialGradient, Rect as SkiaRect,
    SpreadMode, Stroke, StrokeDash, Transform,
};

use super::css::{parse_color, parse_length_px, resolve_style, ComputedStyle, Rgba, Stylesheet};
use super::diagnostics::{Problem, ProblemBag};
use super::html::{is_safe_local_asset_url, Element, HtmlDoc, Node};
use super::preview::PreviewPreset;
use super::spec::find_slot;
use crate::brand::{Palette, Rgb};
use crate::protocol::{MessageKind, PowerAction, RunningSession, State};
use crate::ui::form::{guest_running, Focus, Form, Row, Screen, Shown};
use crate::ui::paint::icons::{self, Icon};
use crate::ui::paint::text::{Face, Style as TextStyle};
use crate::ui::paint::{Area, Look, Painter};
use crate::ui::screens::login::Line;
use crate::ui::screens::{self, login, Clock, Target};
use crate::ui::stage::Stage;
use chrono::{Datelike, TimeZone};

/// Loaded, validated Agent Page ready to draw on every frame with cached assets.
pub struct LoadedPage {
    pub doc: HtmlDoc,
    pub sheet: Stylesheet,
    /// Decoded PNG assets keyed by `"brand/<file>"` or `"assets/<file>"`.
    images: BTreeMap<String, Pixmap>,
    /// Pre-parsed SVG trees keyed by `"brand/<file>"` or `"assets/<file>"`.
    svg_assets: BTreeMap<String, resvg::usvg::Tree>,
    /// Pre-parsed inline `<svg>` trees keyed by `(line, column)`.
    inline_svgs: BTreeMap<(usize, usize), resvg::usvg::Tree>,
    pub has_session_slot: bool,
    pub has_layout_slot: bool,
    pub has_osk_slot: bool,
    pub fingerprint: String,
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
            images,
            svg_assets,
            inline_svgs,
            has_session_slot,
            has_layout_slot,
            has_osk_slot,
            fingerprint: String::new(),
        }
    }

    /// Render the Agent Page (plus cohesive, host-protected overlays) into `target`.
    pub fn draw(
        &self,
        look: &mut Look,
        target: &mut Pixmap,
        view: &login::View,
    ) -> Result<Vec<(Area, Target)>> {
        let (w, h) = (target.width(), target.height());
        let (vw, vh) = (w as f32, h as f32);

        // Fill base with brand sunken surface in case the page has transparent edges.
        let base_bg = look.brand.palette.surface_sunken;
        target.fill(tiny_skia::Color::from_rgba8(
            base_bg.0, base_bg.1, base_bg.2, 255,
        ));

        let is_overlay = !matches!(view.form.shown(view.state), Shown::Page(_));
        let state_attrs = build_state_attrs(view, false);

        let mut tree: TaffyTree<NodeKind> = TaffyTree::new();
        let mut records: Vec<BoxRecord> = Vec::new();
        let root_style = TaffyStyle {
            display: Display::Block,
            size: TaffySize {
                width: Dimension::length(vw),
                height: Dimension::length(vh),
            },
            ..Default::default()
        };
        let root_id = tree.new_leaf_with_context(root_style, NodeKind::Root)?;

        for node in &self.doc.roots {
            if let Node::Element(el) = node {
                let child = build_layout_node(
                    &mut tree,
                    el,
                    &[],
                    &self.sheet,
                    vw,
                    vh,
                    &state_attrs,
                    None,
                    &mut records,
                    Some(look),
                    Some(view),
                    self,
                )?;
                if let Some(cid) = child {
                    tree.add_child(root_id, cid)?;
                }
            }
        }

        let available = TaffySize {
            width: AvailableSpace::Definite(vw),
            height: AvailableSpace::Definite(vh),
        };
        tree.compute_layout_with_measure(
            root_id,
            available,
            |inputs, _node_id, context, _style| {
                let size = measure_with_look(
                    inputs.known_dimensions,
                    inputs.available_space,
                    context,
                    &records,
                    look,
                    view,
                    self,
                    vw,
                    vh,
                );
                taffy::LayoutOutput::from_outer_size(size)
            },
        )?;

        let mut paint_list: Vec<PaintItem> = Vec::new();
        let mut dom_order = 0usize;
        for &child in tree.children(root_id)?.iter() {
            collect_paint_items(
                &tree,
                child,
                0.0,
                0.0,
                None,
                1.0,
                &records,
                &mut paint_list,
                &mut dom_order,
            )?;
        }
        paint_list.sort_by_key(|item| (item.z_index, item.order));

        let root_theme = records
            .iter()
            .find(|r| r.kind == BoxKind::Element)
            .map(|r| {
                SlotTheme::from_style(
                    &r.style,
                    look.brand.palette,
                    r.style.font_size.unwrap_or(16.0),
                    vw,
                    vh,
                )
            })
            .unwrap_or_else(|| SlotTheme::from_palette(look.brand.palette));

        // Paint the Agent Page's root canvas first (background image, gradient,
        // color, border). For protected modal states (`conversation`, `shutdown`,
        // `keyboard`), skip child cards/text/slots and apply a protective scrim
        // so author HTML can never ghost behind or spoof PAM/power/OSK UI (H16),
        // then render the host-owned screen with the page's resolved
        // `--reclogin-*` palette and radius tokens.
        if is_overlay {
            {
                let mut painter = look.begin_raw(target);
                for item in &paint_list {
                    let rec = &records[item.record_idx];
                    if rec.kind != BoxKind::Element || !rec.ancestor_ids.is_empty() {
                        continue;
                    }
                    paint_item(self, &mut painter, rec, item, view, vw, vh);
                }
                fill_scrim(painter.pixmap_mut(), root_theme.surface_sunken, 155);
            }
            let mut painter =
                look.begin_overlay(target, root_theme.to_palette(), root_theme.radius);
            screens::draw(&mut painter, view);
            return Ok(painter.into_hits());
        }

        let mut painter = look.begin_raw(target);
        let mut session_anchor: Option<(f32, f32, f32, f32, SlotTheme)> = None;
        let mut auth_anchor: Option<(f32, f32, f32, f32, SlotTheme)> = None;
        for item in &paint_list {
            let rec = &records[item.record_idx];
            if rec.kind == BoxKind::Slot {
                let fs = rec.style.font_size.unwrap_or(16.0);
                let theme = SlotTheme::from_style(&rec.style, painter.palette(), fs, vw, vh);
                match rec.slot_name.as_deref() {
                    Some("session") => {
                        session_anchor = Some((item.x, item.y, item.w, item.h, theme))
                    }
                    Some("auth") => auth_anchor = Some((item.x, item.y, item.w, item.h, theme)),
                    _ => {}
                }
            }
            paint_item(self, &mut painter, rec, item, view, vw, vh);
        }

        // Subtle safety bar at bottom-left if optional layout / osk slots were omitted
        // and the computer actually needs them.
        if (!self.has_layout_slot && view.state.layouts.len() > 1) || !self.has_osk_slot {
            draw_omitted_safety_bar(
                &mut painter,
                view,
                &root_theme,
                vw,
                vh,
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
            draw_session_menu_overlay(&mut painter, view, menu_theme, rect, vw, vh);
        }

        Ok(painter.into_hits())
    }

    /// Render the secondary-monitor ambient screen with `[data-screen="second"]`
    /// styling, zero interactive slots, and zero hit areas.
    pub fn draw_second(&self, look: &mut Look, target: &mut Pixmap, state: &State) -> Result<()> {
        let (w, h) = (target.width(), target.height());
        let (vw, vh) = (w as f32, h as f32);
        let base_bg = look.brand.palette.surface_sunken;
        target.fill(tiny_skia::Color::from_rgba8(
            base_bg.0, base_bg.1, base_bg.2, 255,
        ));

        let mut state_attrs = BTreeMap::new();
        state_attrs.insert("data-screen".to_string(), "second".to_string());
        if guest_running(state) {
            state_attrs.insert("data-guest-running".to_string(), "true".to_string());
        }

        let mut tree: TaffyTree<NodeKind> = TaffyTree::new();
        let mut records: Vec<BoxRecord> = Vec::new();
        let root_style = TaffyStyle {
            display: Display::Block,
            size: TaffySize {
                width: Dimension::length(vw),
                height: Dimension::length(vh),
            },
            ..Default::default()
        };
        let root_id = tree.new_leaf_with_context(root_style, NodeKind::Root)?;
        for node in &self.doc.roots {
            if let Node::Element(el) = node {
                if let Some(cid) = build_layout_node(
                    &mut tree,
                    el,
                    &[],
                    &self.sheet,
                    vw,
                    vh,
                    &state_attrs,
                    None,
                    &mut records,
                    None,
                    None,
                    self,
                )? {
                    tree.add_child(root_id, cid)?;
                }
            }
        }
        let available = TaffySize {
            width: AvailableSpace::Definite(vw),
            height: AvailableSpace::Definite(vh),
        };
        tree.compute_layout_with_measure(root_id, available, |inputs, _, ctx, _| {
            taffy::LayoutOutput::from_outer_size(measure_approx(
                inputs.known_dimensions,
                inputs.available_space,
                ctx,
                &records,
            ))
        })?;
        let mut paint_list = Vec::new();
        let mut order = 0usize;
        for &child in tree.children(root_id)?.iter() {
            collect_paint_items(
                &tree,
                child,
                0.0,
                0.0,
                None,
                1.0,
                &records,
                &mut paint_list,
                &mut order,
            )?;
        }
        paint_list.sort_by_key(|item| (item.z_index, item.order));

        let root_theme = records
            .iter()
            .find(|r| r.kind == BoxKind::Element)
            .map(|r| {
                SlotTheme::from_style(
                    &r.style,
                    look.brand.palette,
                    r.style.font_size.unwrap_or(16.0),
                    vw,
                    vh,
                )
            })
            .unwrap_or_else(|| SlotTheme::from_palette(look.brand.palette));

        let dummy_form = Form::new(state);
        let dummy_clock = Clock::at(Local::now(), state.clock_24h);
        let dummy_view = login::View {
            state,
            form: &dummy_form,
            clock: &dummy_clock,
        };
        let has_second_rule = stylesheet_mentions_screen(&self.sheet, "second");

        {
            let mut painter = look.begin_raw(target);
            for item in &paint_list {
                let rec = &records[item.record_idx];
                if rec.kind == BoxKind::Slot {
                    continue;
                }
                if !has_second_rule
                    && (rec.kind != BoxKind::Element || !rec.ancestor_ids.is_empty())
                {
                    continue;
                }
                paint_item(self, &mut painter, rec, item, &dummy_view, vw, vh);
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

/// Drawn-page H16 verification across three standard login screen viewports
/// and the key states ([`PreviewPreset::VERIFY_STATES`]), among them every
/// state in which reclogin says what it waits for: a page cannot hide those
/// words, because they are drawn in the `auth` slot. Checks that every declared slot stays visible, enabled, inside
/// viewport bounds, meets its minimum dimensions, and is not covered by an
/// opaque element painted later.
pub fn verify_drawn(doc: &HtmlDoc, sheet: &Stylesheet, errors: &mut ProblemBag) {
    let viewports = [(1920.0f32, 1080.0f32), (1280.0, 800.0), (1024.0, 768.0)];
    let now = Local::now();
    let empty_page = LoadedPage {
        doc: doc.clone(),
        sheet: sheet.clone(),
        images: BTreeMap::new(),
        svg_assets: BTreeMap::new(),
        inline_svgs: BTreeMap::new(),
        has_session_slot: doc.slots.contains_key("session"),
        has_layout_slot: doc.slots.contains_key("layout"),
        has_osk_slot: doc.slots.contains_key("osk"),
        fingerprint: String::new(),
    };

    for preset in PreviewPreset::VERIFY_STATES {
        let state_name = preset.as_str();
        let (sample_state, sample_form, _) = preset.build(None, now);
        let sample_clock = Clock::at(now, sample_state.clock_24h);
        let view = login::View {
            state: &sample_state,
            form: &sample_form,
            clock: &sample_clock,
        };
        let state_attrs = build_state_attrs(&view, false);

        for (vw, vh) in viewports {
            let vp_label = format!("{}x{}", vw as u32, vh as u32);
            let Ok(mut tree) = build_verify_tree(doc, sheet, vw, vh, &state_attrs, &empty_page)
            else {
                continue;
            };
            let (root_id, records) = tree.1;
            let available = TaffySize {
                width: AvailableSpace::Definite(vw),
                height: AvailableSpace::Definite(vh),
            };
            if tree
                .0
                .compute_layout_with_measure(root_id, available, |inputs, _, ctx, _| {
                    taffy::LayoutOutput::from_outer_size(measure_approx(
                        inputs.known_dimensions,
                        inputs.available_space,
                        ctx,
                        &records,
                    ))
                })
                .is_err()
            {
                continue;
            }
            let mut paint_list = Vec::new();
            let mut order = 0usize;
            if let Ok(children) = tree.0.children(root_id) {
                for child in children {
                    let _ = collect_paint_items(
                        &tree.0,
                        child,
                        0.0,
                        0.0,
                        None,
                        1.0,
                        &records,
                        &mut paint_list,
                        &mut order,
                    );
                }
            }
            paint_list.sort_by_key(|item| (item.z_index, item.order));

            let mut seen_slots = std::collections::BTreeSet::new();
            for (idx, item) in paint_list.iter().enumerate() {
                let rec = &records[item.record_idx];
                if rec.kind != BoxKind::Slot {
                    continue;
                }
                let Some(slot_name) = rec.slot_name.as_deref() else {
                    continue;
                };
                seen_slots.insert(slot_name.to_string());
                let Some(def) = find_slot(slot_name) else {
                    continue;
                };
                let (x, y, w, h) = (item.x, item.y, item.w, item.h);
                if rec.style.visibility.as_deref() == Some("hidden") {
                    errors.push(
                        Problem::new(
                            "slot-hidden",
                            format!(
                                "At {vp_label} (state `{state_name}`), protected slot `<ap-slot name=\"{slot_name}\">` has `visibility: hidden`."
                            ),
                            rec.line,
                            rec.column,
                        )
                        .with_param("slot", slot_name)
                        .with_param("state", state_name),
                    );
                }
                if rec.style.pointer_events.as_deref() == Some("none") {
                    errors.push(
                        Problem::new(
                            "slot-disabled",
                            format!(
                                "At {vp_label} (state `{state_name}`), protected slot `<ap-slot name=\"{slot_name}\">` has `pointer-events: none`."
                            ),
                            rec.line,
                            rec.column,
                        )
                        .with_param("slot", slot_name)
                        .with_param("state", state_name),
                    );
                }
                if w < def.min_w - 0.5 || h < def.min_h - 0.5 {
                    errors.push(
                        Problem::new(
                            "slot-too-small",
                            format!(
                                "At {vp_label} (state `{state_name}`), protected slot `<ap-slot name=\"{slot_name}\">` is {w:.0}×{h:.0}px (minimum {}×{}px).",
                                def.min_w as u32, def.min_h as u32
                            ),
                            rec.line,
                            rec.column,
                        )
                        .with_param("slot", slot_name)
                        .with_param("state", state_name),
                    );
                }
                if x < -1.0 || y < -1.0 || x + w > vw + 1.0 || y + h > vh + 1.0 {
                    errors.push(
                        Problem::new(
                            "slot-offscreen",
                            format!(
                                "At {vp_label} (state `{state_name}`), protected slot `<ap-slot name=\"{slot_name}\">` extends outside the viewport ({x:.0},{y:.0}..{:.0},{:.0}).",
                                x + w,
                                y + h
                            ),
                            rec.line,
                            rec.column,
                        )
                        .with_param("slot", slot_name)
                        .with_param("state", state_name),
                    );
                }
                if item.effective_opacity < 0.85 {
                    errors.push(
                        Problem::new(
                            "slot-faded",
                            format!(
                                "At {vp_label} (state `{state_name}`), protected slot `<ap-slot name=\"{slot_name}\">` has effective opacity {:.2} (minimum 0.85).",
                                item.effective_opacity
                            ),
                            rec.line,
                            rec.column,
                        )
                        .with_param("slot", slot_name)
                        .with_param("state", state_name),
                    );
                }
                // Check if any opaque painted box later in stacking order covers >= 15% of the slot.
                let slot_area = (w * h).max(1.0);
                for later in &paint_list[idx + 1..] {
                    let lrec = &records[later.record_idx];
                    if lrec.ancestor_ids.contains(&item.record_idx) {
                        continue;
                    }
                    let is_opaque_cover = match lrec.kind {
                        BoxKind::Image | BoxKind::Svg => later.effective_opacity >= 0.4,
                        BoxKind::Element => lrec.has_opaque_background(later.effective_opacity),
                        BoxKind::Slot | BoxKind::Text => true,
                    };
                    if !is_opaque_cover {
                        continue;
                    }
                    let ix0 = x.max(later.x);
                    let iy0 = y.max(later.y);
                    let ix1 = (x + w).min(later.x + later.w);
                    let iy1 = (y + h).min(later.y + later.h);
                    if ix1 > ix0 && iy1 > iy0 {
                        let cover = ((ix1 - ix0) * (iy1 - iy0)) / slot_area;
                        if cover >= 0.15 {
                            errors.push(
                                Problem::new(
                                    "slot-covered",
                                    format!(
                                        "At {vp_label} (state `{state_name}`), protected slot `<ap-slot name=\"{slot_name}\">` is {:.0}% covered by `<{}>` (line {}). Move or lower the covering element.",
                                        cover * 100.0,
                                        lrec.tag,
                                        lrec.line
                                    ),
                                    rec.line,
                                    rec.column,
                                )
                                .with_param("slot", slot_name)
                                .with_param("state", state_name),
                            );
                            break;
                        }
                    }
                }
            }

            // Ensure no state selector (`display: none`) hid a declared slot.
            for (slot_name, loc) in &doc.slots {
                if !seen_slots.contains(slot_name) {
                    errors.push(
                        Problem::new(
                            "slot-hidden",
                            format!(
                                "At {vp_label} (state `{state_name}`), protected slot `<ap-slot name=\"{slot_name}\">` is hidden (`display: none` on the slot or an ancestor)."
                            ),
                            loc.line,
                            loc.column,
                        )
                        .with_param("slot", slot_name.as_str())
                        .with_param("state", state_name),
                    );
                }
            }
        }
    }
}

type VerifyTree = (TaffyTree<NodeKind>, (NodeId, Vec<BoxRecord>));

fn build_verify_tree(
    doc: &HtmlDoc,
    sheet: &Stylesheet,
    vw: f32,
    vh: f32,
    state_attrs: &BTreeMap<String, String>,
    page: &LoadedPage,
) -> Result<VerifyTree> {
    let mut tree: TaffyTree<NodeKind> = TaffyTree::new();
    let mut records: Vec<BoxRecord> = Vec::new();
    let root_id = tree.new_leaf_with_context(
        TaffyStyle {
            display: Display::Block,
            size: TaffySize {
                width: Dimension::length(vw),
                height: Dimension::length(vh),
            },
            ..Default::default()
        },
        NodeKind::Root,
    )?;
    for node in &doc.roots {
        if let Node::Element(el) = node {
            if let Some(cid) = build_layout_node(
                &mut tree,
                el,
                &[],
                sheet,
                vw,
                vh,
                state_attrs,
                None,
                &mut records,
                None,
                None,
                page,
            )? {
                tree.add_child(root_id, cid)?;
            }
        }
    }
    Ok((tree, (root_id, records)))
}

fn build_state_attrs(view: &login::View, second_screen: bool) -> BTreeMap<String, String> {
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
// Layout tree construction

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoxKind {
    Element,
    Text,
    Image,
    Svg,
    Slot,
}

#[derive(Debug, Clone)]
enum NodeKind {
    Root,
    Box(usize),
}

struct BoxRecord {
    tag: String,
    kind: BoxKind,
    style: ComputedStyle,
    text: Option<String>,
    img_src: Option<String>,
    slot_name: Option<String>,
    svg_key: Option<(usize, usize)>,
    line: usize,
    column: usize,
    z_index: i32,
    opacity: f32,
    clips: bool,
    ancestor_ids: Vec<usize>,
}

impl BoxRecord {
    fn has_opaque_background(&self, effective_opacity: f32) -> bool {
        if effective_opacity < 0.4 {
            return false;
        }
        if let Some(bg) = self.style.background_color {
            if bg.a >= 160 {
                return true;
            }
        }
        if let Some(bg) = self.style.get_resolved("background") {
            let lower = bg.to_ascii_lowercase();
            if lower.contains("gradient(") || lower.contains("url(") {
                return true;
            }
        }
        if self.style.get("background-image").is_some() {
            return true;
        }
        false
    }
}

struct PaintItem {
    record_idx: usize,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    clip: Option<(f32, f32, f32, f32)>,
    effective_opacity: f32,
    z_index: i32,
    order: usize,
}

#[allow(clippy::too_many_arguments)]
fn build_layout_node(
    tree: &mut TaffyTree<NodeKind>,
    el: &Element,
    ancestors: &[&Element],
    sheet: &Stylesheet,
    vw: f32,
    vh: f32,
    state_attrs: &BTreeMap<String, String>,
    parent_style: Option<&ComputedStyle>,
    records: &mut Vec<BoxRecord>,
    _look: Option<&mut Look>,
    _view: Option<&login::View>,
    page: &LoadedPage,
) -> Result<Option<NodeId>> {
    let mut chain = ancestors.to_vec();
    chain.push(el);
    let style = resolve_style(&chain, sheet, vw, vh, state_attrs, parent_style);
    if style.display.as_deref() == Some("none") {
        return Ok(None);
    }

    let kind = match el.tag.as_str() {
        "ap-slot" => BoxKind::Slot,
        "img" => BoxKind::Image,
        "svg" => BoxKind::Svg,
        _ => BoxKind::Element,
    };

    let ancestor_ids: Vec<usize> = Vec::new();
    let rec_idx = records.len();
    let z_index = style
        .get_resolved("z-index")
        .and_then(|s| s.trim().parse::<i32>().ok())
        .unwrap_or(0);
    let opacity = style.opacity.unwrap_or(1.0);
    let clips = matches!(
        style.get_resolved("overflow").as_deref(),
        Some("hidden") | Some("clip")
    );

    records.push(BoxRecord {
        tag: el.tag.clone(),
        kind,
        style: style.clone(),
        text: None,
        img_src: (kind == BoxKind::Image)
            .then(|| el.attr("src").map(str::to_string))
            .flatten(),
        slot_name: (kind == BoxKind::Slot)
            .then(|| el.attr("name").map(str::to_string))
            .flatten(),
        svg_key: (kind == BoxKind::Svg).then_some((el.line, el.column)),
        line: el.line,
        column: el.column,
        z_index,
        opacity,
        clips,
        ancestor_ids,
    });

    let mut tstyle = to_taffy_style(&style, &el.tag, vw, vh);
    if kind == BoxKind::Element && el.tag == "hr" {
        if matches!(tstyle.size.height, Dimension::AUTO) {
            tstyle.size.height = Dimension::length(1.0);
        }
        if matches!(tstyle.size.width, Dimension::AUTO) {
            tstyle.size.width = Dimension::percent(1.0);
        }
    }

    if kind != BoxKind::Element {
        let id = tree.new_leaf_with_context(tstyle, NodeKind::Box(rec_idx))?;
        let _ = page;
        return Ok(Some(id));
    }

    let node_id = tree.new_leaf_with_context(tstyle, NodeKind::Box(rec_idx))?;
    let mut children = Vec::new();

    for child in &el.children {
        match child {
            Node::Text(raw) => {
                let text = collapse_ws(raw, style.get("white-space"));
                if text.is_empty() {
                    continue;
                }
                let text_rec = records.len();
                records.push(BoxRecord {
                    tag: "#text".to_string(),
                    kind: BoxKind::Text,
                    style: style.clone(),
                    text: Some(transform_text(&text, style.get("text-transform"))),
                    img_src: None,
                    slot_name: None,
                    svg_key: None,
                    line: el.line,
                    column: el.column,
                    z_index: 0,
                    opacity: 1.0,
                    clips: false,
                    ancestor_ids: vec![rec_idx],
                });
                let tid =
                    tree.new_leaf_with_context(TaffyStyle::default(), NodeKind::Box(text_rec))?;
                children.push(tid);
            }
            Node::Element(cel) => {
                if let Some(cid) = build_layout_node(
                    tree,
                    cel,
                    &chain,
                    sheet,
                    vw,
                    vh,
                    state_attrs,
                    Some(&style),
                    records,
                    None,
                    None,
                    page,
                )? {
                    if let Some(NodeKind::Box(child_rec_idx)) = tree.get_node_context(cid) {
                        records[*child_rec_idx].ancestor_ids.push(rec_idx);
                    }
                    children.push(cid);
                }
            }
        }
    }
    if !children.is_empty() {
        tree.set_children(node_id, &children)?;
    }
    Ok(Some(node_id))
}

#[allow(clippy::too_many_arguments)]
fn collect_paint_items(
    tree: &TaffyTree<NodeKind>,
    node: NodeId,
    parent_x: f32,
    parent_y: f32,
    parent_clip: Option<(f32, f32, f32, f32)>,
    parent_opacity: f32,
    records: &[BoxRecord],
    out: &mut Vec<PaintItem>,
    order: &mut usize,
) -> Result<()> {
    let layout = tree.layout(node)?;
    let x = parent_x + layout.location.x;
    let y = parent_y + layout.location.y;
    let w = layout.size.width;
    let h = layout.size.height;

    let mut next_clip = parent_clip;
    let mut next_opacity = parent_opacity;

    if let Some(NodeKind::Box(rec_idx)) = tree.get_node_context(node) {
        let rec = &records[*rec_idx];
        next_opacity = parent_opacity * rec.opacity;
        if rec.clips {
            let own = (x, y, w, h);
            next_clip = Some(match parent_clip {
                Some(p) => intersect_rect(p, own),
                None => own,
            });
        }
        let my_order = *order;
        *order += 1;
        out.push(PaintItem {
            record_idx: *rec_idx,
            x,
            y,
            w,
            h,
            clip: parent_clip,
            effective_opacity: next_opacity,
            z_index: rec.z_index,
            order: my_order,
        });
    }

    for child in tree.children(node)? {
        collect_paint_items(
            tree,
            child,
            x,
            y,
            next_clip,
            next_opacity,
            records,
            out,
            order,
        )?;
    }
    Ok(())
}

fn intersect_rect(a: (f32, f32, f32, f32), b: (f32, f32, f32, f32)) -> (f32, f32, f32, f32) {
    let x0 = a.0.max(b.0);
    let y0 = a.1.max(b.1);
    let x1 = (a.0 + a.2).min(b.0 + b.2);
    let y1 = (a.1 + a.3).min(b.1 + b.3);
    (x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
}

// ---------------------------------------------------------------------------
// CSS -> Taffy style conversion

fn to_taffy_style(cs: &ComputedStyle, tag: &str, vw: f32, vh: f32) -> TaffyStyle {
    let mut s = TaffyStyle::default();
    let fs = cs.font_size.unwrap_or(16.0);

    let default_display = match tag {
        "span" | "strong" | "em" | "b" | "i" | "small" | "code" | "img" | "svg" => Display::Flex,
        _ => Display::Block,
    };
    s.display = match cs.get_resolved("display").as_deref() {
        Some("flex") | Some("inline-flex") => Display::Flex,
        Some("grid") | Some("inline-grid") => Display::Grid,
        Some("none") => Display::None,
        Some("block") | Some("inline-block") => Display::Block,
        _ => default_display,
    };

    s.position = match cs.get_resolved("position").as_deref() {
        Some("absolute") => Position::Absolute,
        _ => Position::Relative,
    };

    if let Some(ov) = cs.get_resolved("overflow") {
        let o = match ov.as_str() {
            "hidden" => Overflow::Hidden,
            "clip" => Overflow::Clip,
            _ => Overflow::Visible,
        };
        s.overflow = Point { x: o, y: o };
    }

    s.flex_direction = match cs.get_resolved("flex-direction").as_deref() {
        Some("column") => FlexDirection::Column,
        Some("row-reverse") => FlexDirection::RowReverse,
        Some("column-reverse") => FlexDirection::ColumnReverse,
        _ => FlexDirection::Row,
    };
    s.flex_wrap = match cs.get_resolved("flex-wrap").as_deref() {
        Some("wrap") => FlexWrap::Wrap,
        Some("wrap-reverse") => FlexWrap::WrapReverse,
        _ => FlexWrap::NoWrap,
    };
    if let Some(flex) = cs.get_resolved("flex") {
        let parts: Vec<&str> = flex.split_whitespace().collect();
        if let Some(first) = parts.first() {
            if let Ok(grow) = first.parse::<f32>() {
                s.flex_grow = grow;
                s.flex_shrink = 1.0;
                s.flex_basis = Dimension::length(0.0);
            } else if *first == "none" {
                s.flex_grow = 0.0;
                s.flex_shrink = 0.0;
                s.flex_basis = Dimension::AUTO;
            }
        }
        if let Some(second) = parts.get(1).and_then(|p| p.parse::<f32>().ok()) {
            s.flex_shrink = second;
        }
        if let Some(third) = parts.get(2) {
            if let Some(d) = parse_dim(third, fs, vw, vh) {
                s.flex_basis = d;
            }
        }
    }
    if let Some(v) = cs
        .get_resolved("flex-grow")
        .and_then(|x| x.parse::<f32>().ok())
    {
        s.flex_grow = v;
    }
    if let Some(v) = cs
        .get_resolved("flex-shrink")
        .and_then(|x| x.parse::<f32>().ok())
    {
        s.flex_shrink = v;
    }
    if let Some(v) = cs
        .get_resolved("flex-basis")
        .and_then(|x| parse_dim(&x, fs, vw, vh))
    {
        s.flex_basis = v;
    }

    s.align_items = cs
        .get_resolved("align-items")
        .or_else(|| cs.get_resolved("place-items"))
        .and_then(|v| parse_align_items(&v))
        .unwrap_or(AlignItems::NORMAL);
    s.align_self = cs
        .get_resolved("align-self")
        .or_else(|| cs.get_resolved("place-self"))
        .and_then(|v| parse_align_items(&v));
    s.justify_items = cs
        .get_resolved("justify-items")
        .and_then(|v| parse_align_items(&v))
        .unwrap_or(AlignItems::NORMAL);
    s.justify_self = cs
        .get_resolved("justify-self")
        .and_then(|v| parse_align_items(&v));
    s.justify_content = cs
        .get_resolved("justify-content")
        .or_else(|| cs.get_resolved("place-content"))
        .and_then(|v| parse_justify_content(&v))
        .unwrap_or(JustifyContent::NORMAL);
    s.align_content = cs
        .get_resolved("align-content")
        .and_then(|v| parse_justify_content(&v))
        .unwrap_or(JustifyContent::NORMAL);

    if let Some(gap) = cs.get_resolved("gap") {
        let parts: Vec<&str> = gap.split_whitespace().collect();
        if let Some(r) = parts.first().and_then(|p| parse_lp(p, fs, vw, vh)) {
            s.gap.height = r;
            s.gap.width = parts
                .get(1)
                .and_then(|p| parse_lp(p, fs, vw, vh))
                .unwrap_or(r);
        }
    }
    if let Some(v) = cs
        .get_resolved("row-gap")
        .and_then(|x| parse_lp(&x, fs, vw, vh))
    {
        s.gap.height = v;
    }
    if let Some(v) = cs
        .get_resolved("column-gap")
        .and_then(|x| parse_lp(&x, fs, vw, vh))
    {
        s.gap.width = v;
    }

    // CSS Grid
    if let Some(cols) = cs.get_resolved("grid-template-columns") {
        s.grid_template_columns = parse_grid_tracks(&cols, fs, vw, vh);
    }
    if let Some(rows) = cs.get_resolved("grid-template-rows") {
        s.grid_template_rows = parse_grid_tracks(&rows, fs, vw, vh);
    }
    if let Some(flow) = cs.get_resolved("grid-auto-flow") {
        s.grid_auto_flow = match flow.as_str() {
            "column" => GridAutoFlow::Column,
            "row dense" => GridAutoFlow::RowDense,
            "column dense" => GridAutoFlow::ColumnDense,
            _ => GridAutoFlow::Row,
        };
    }
    if let Some(gc) = cs.get_resolved("grid-column") {
        s.grid_column = parse_grid_line(&gc);
    }
    if let Some(gr) = cs.get_resolved("grid-row") {
        s.grid_row = parse_grid_line(&gr);
    }

    // Size
    if let Some(v) = cs
        .get_resolved("width")
        .and_then(|x| parse_dim(&x, fs, vw, vh))
    {
        s.size.width = v;
    }
    if let Some(v) = cs
        .get_resolved("height")
        .and_then(|x| parse_dim(&x, fs, vw, vh))
    {
        s.size.height = v;
    }
    if let Some(v) = cs
        .get_resolved("min-width")
        .and_then(|x| parse_lpa(&x, fs, vw, vh))
    {
        s.min_size.width = v;
    }
    if let Some(v) = cs
        .get_resolved("min-height")
        .and_then(|x| parse_lpa(&x, fs, vw, vh))
    {
        s.min_size.height = v;
    }
    if let Some(v) = cs
        .get_resolved("max-width")
        .and_then(|x| parse_lpa(&x, fs, vw, vh))
    {
        s.max_size.width = v;
    }
    if let Some(v) = cs
        .get_resolved("max-height")
        .and_then(|x| parse_lpa(&x, fs, vw, vh))
    {
        s.max_size.height = v;
    }
    if let Some(ar) = cs.get_resolved("aspect-ratio") {
        if let Some((a, b)) = ar.split_once('/') {
            if let (Ok(n), Ok(d)) = (a.trim().parse::<f32>(), b.trim().parse::<f32>()) {
                if d > 0.0 {
                    s.aspect_ratio = Some(n / d);
                }
            }
        } else if let Ok(r) = ar.trim().parse::<f32>() {
            s.aspect_ratio = Some(r);
        }
    }

    // Inset / positioning
    if let Some(inset) = cs.get_resolved("inset") {
        s.inset = parse_rect_lpa(&inset, fs, vw, vh);
    }
    if let Some(v) = cs
        .get_resolved("top")
        .and_then(|x| parse_lpa(&x, fs, vw, vh))
    {
        s.inset.top = v;
    }
    if let Some(v) = cs
        .get_resolved("right")
        .and_then(|x| parse_lpa(&x, fs, vw, vh))
    {
        s.inset.right = v;
    }
    if let Some(v) = cs
        .get_resolved("bottom")
        .and_then(|x| parse_lpa(&x, fs, vw, vh))
    {
        s.inset.bottom = v;
    }
    if let Some(v) = cs
        .get_resolved("left")
        .and_then(|x| parse_lpa(&x, fs, vw, vh))
    {
        s.inset.left = v;
    }

    // Margin & padding
    if let Some(m) = cs.get_resolved("margin") {
        s.margin = parse_rect_lpa(&m, fs, vw, vh);
    }
    if let Some(v) = cs
        .get_resolved("margin-top")
        .and_then(|x| parse_lpa(&x, fs, vw, vh))
    {
        s.margin.top = v;
    }
    if let Some(v) = cs
        .get_resolved("margin-right")
        .and_then(|x| parse_lpa(&x, fs, vw, vh))
    {
        s.margin.right = v;
    }
    if let Some(v) = cs
        .get_resolved("margin-bottom")
        .and_then(|x| parse_lpa(&x, fs, vw, vh))
    {
        s.margin.bottom = v;
    }
    if let Some(v) = cs
        .get_resolved("margin-left")
        .and_then(|x| parse_lpa(&x, fs, vw, vh))
    {
        s.margin.left = v;
    }

    if let Some(p) = cs.get_resolved("padding") {
        s.padding = parse_rect_lp(&p, fs, vw, vh);
    }
    if let Some(v) = cs
        .get_resolved("padding-top")
        .and_then(|x| parse_lp(&x, fs, vw, vh))
    {
        s.padding.top = v;
    }
    if let Some(v) = cs
        .get_resolved("padding-right")
        .and_then(|x| parse_lp(&x, fs, vw, vh))
    {
        s.padding.right = v;
    }
    if let Some(v) = cs
        .get_resolved("padding-bottom")
        .and_then(|x| parse_lp(&x, fs, vw, vh))
    {
        s.padding.bottom = v;
    }
    if let Some(v) = cs
        .get_resolved("padding-left")
        .and_then(|x| parse_lp(&x, fs, vw, vh))
    {
        s.padding.left = v;
    }

    // Border widths (all sides, plus per-side overrides)
    let all_bw = parse_border_width(cs, fs, vw, vh).unwrap_or(0.0);
    let side_w = |prop: &str| parse_side_border(cs, prop, fs, vw, vh).map_or(all_bw, |(w, _, _)| w);
    let bt = side_w("border-top");
    let br = side_w("border-right");
    let bb = side_w("border-bottom");
    let bl = side_w("border-left");
    if bt > 0.0 || br > 0.0 || bb > 0.0 || bl > 0.0 {
        s.border = TaffyRect {
            top: LengthPercentage::length(bt),
            right: LengthPercentage::length(br),
            bottom: LengthPercentage::length(bb),
            left: LengthPercentage::length(bl),
        };
    }

    // Text alignment
    s.text_align = match cs.get_resolved("text-align").as_deref() {
        Some("center") => TaffyTextAlign::LegacyCenter,
        Some("right") | Some("end") => TaffyTextAlign::LegacyRight,
        Some("left") | Some("start") => TaffyTextAlign::LegacyLeft,
        _ => TaffyTextAlign::Auto,
    };

    s
}

fn parse_dim(raw: &str, fs: f32, vw: f32, vh: f32) -> Option<Dimension> {
    let s = raw.trim().to_ascii_lowercase();
    if s == "auto" {
        return Some(Dimension::AUTO);
    }
    if let Some(p) = s.strip_suffix('%') {
        return p
            .trim()
            .parse::<f32>()
            .ok()
            .map(|v| Dimension::percent(v / 100.0));
    }
    parse_length_px(&s, fs, vw, vh).map(Dimension::length)
}

fn parse_lp(raw: &str, fs: f32, vw: f32, vh: f32) -> Option<LengthPercentage> {
    let s = raw.trim().to_ascii_lowercase();
    if let Some(p) = s.strip_suffix('%') {
        return p
            .trim()
            .parse::<f32>()
            .ok()
            .map(|v| LengthPercentage::percent(v / 100.0));
    }
    parse_length_px(&s, fs, vw, vh).map(LengthPercentage::length)
}

fn parse_lpa(raw: &str, fs: f32, vw: f32, vh: f32) -> Option<LengthPercentageAuto> {
    let s = raw.trim().to_ascii_lowercase();
    if s == "auto" {
        return Some(LengthPercentageAuto::AUTO);
    }
    if let Some(p) = s.strip_suffix('%') {
        return p
            .trim()
            .parse::<f32>()
            .ok()
            .map(|v| LengthPercentageAuto::percent(v / 100.0));
    }
    parse_length_px(&s, fs, vw, vh).map(LengthPercentageAuto::length)
}

fn parse_rect_lp(raw: &str, fs: f32, vw: f32, vh: f32) -> TaffyRect<LengthPercentage> {
    let vals: Vec<LengthPercentage> = split_css_tokens(raw)
        .into_iter()
        .filter_map(|t| parse_lp(&t, fs, vw, vh))
        .collect();
    match vals.as_slice() {
        [a] => TaffyRect {
            top: *a,
            right: *a,
            bottom: *a,
            left: *a,
        },
        [v, h] => TaffyRect {
            top: *v,
            right: *h,
            bottom: *v,
            left: *h,
        },
        [t, h, b] => TaffyRect {
            top: *t,
            right: *h,
            bottom: *b,
            left: *h,
        },
        [t, r, b, l] => TaffyRect {
            top: *t,
            right: *r,
            bottom: *b,
            left: *l,
        },
        _ => TaffyRect::zero(),
    }
}

fn parse_rect_lpa(raw: &str, fs: f32, vw: f32, vh: f32) -> TaffyRect<LengthPercentageAuto> {
    let vals: Vec<LengthPercentageAuto> = split_css_tokens(raw)
        .into_iter()
        .filter_map(|t| parse_lpa(&t, fs, vw, vh))
        .collect();
    match vals.as_slice() {
        [a] => TaffyRect {
            top: *a,
            right: *a,
            bottom: *a,
            left: *a,
        },
        [v, h] => TaffyRect {
            top: *v,
            right: *h,
            bottom: *v,
            left: *h,
        },
        [t, h, b] => TaffyRect {
            top: *t,
            right: *h,
            bottom: *b,
            left: *h,
        },
        [t, r, b, l] => TaffyRect {
            top: *t,
            right: *r,
            bottom: *b,
            left: *l,
        },
        _ => TaffyRect::zero(),
    }
}

fn parse_align_items(raw: &str) -> Option<AlignItems> {
    Some(match raw.trim().to_ascii_lowercase().as_str() {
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

fn parse_justify_content(raw: &str) -> Option<JustifyContent> {
    Some(match raw.trim().to_ascii_lowercase().as_str() {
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

fn parse_grid_tracks(raw: &str, fs: f32, vw: f32, vh: f32) -> Vec<GridTemplateComponent<String>> {
    let mut out = Vec::new();
    for tok in split_css_tokens(raw) {
        let lower = tok.to_ascii_lowercase();
        if let Some(inner) = lower
            .strip_prefix("repeat(")
            .and_then(|s| s.strip_suffix(')'))
        {
            if let Some((cnt_str, track_str)) = inner.split_once(',') {
                if let Ok(n) = cnt_str.trim().parse::<u16>() {
                    let inner_tracks: Vec<TrackSizingFunction> = split_css_tokens(track_str)
                        .into_iter()
                        .filter_map(|t| parse_track_fn(&t, fs, vw, vh))
                        .collect();
                    if !inner_tracks.is_empty() {
                        out.push(repeat(n, inner_tracks));
                        continue;
                    }
                }
            }
        }
        if let Some(tf) = parse_track_fn(&tok, fs, vw, vh) {
            out.push(GridTemplateComponent::Single(tf));
        }
    }
    out
}

fn parse_track_fn(tok: &str, fs: f32, vw: f32, vh: f32) -> Option<TrackSizingFunction> {
    let s = tok.trim().to_ascii_lowercase();
    if let Some(inner) = s.strip_prefix("minmax(").and_then(|x| x.strip_suffix(')')) {
        if let Some((min_s, max_s)) = inner.split_once(',') {
            let min = parse_min_track(min_s.trim(), fs, vw, vh)?;
            let max = parse_max_track(max_s.trim(), fs, vw, vh)?;
            return Some(TrackSizingFunction { min, max });
        }
    }
    if let Some(f) = s
        .strip_suffix("fr")
        .and_then(|v| v.trim().parse::<f32>().ok())
    {
        return Some(fr(f));
    }
    if s == "auto" {
        return Some(TrackSizingFunction::AUTO);
    }
    if let Some(p) = s
        .strip_suffix('%')
        .and_then(|v| v.trim().parse::<f32>().ok())
    {
        return Some(percent(p / 100.0));
    }
    parse_length_px(&s, fs, vw, vh).map(length)
}

fn parse_min_track(s: &str, fs: f32, vw: f32, vh: f32) -> Option<MinTrackSizingFunction> {
    if s == "auto" {
        return Some(MinTrackSizingFunction::AUTO);
    }
    if s == "min-content" {
        return Some(MinTrackSizingFunction::MIN_CONTENT);
    }
    if s == "max-content" {
        return Some(MinTrackSizingFunction::MAX_CONTENT);
    }
    if let Some(p) = s
        .strip_suffix('%')
        .and_then(|v| v.trim().parse::<f32>().ok())
    {
        return Some(MinTrackSizingFunction::percent(p / 100.0));
    }
    parse_length_px(s, fs, vw, vh).map(MinTrackSizingFunction::length)
}

fn parse_max_track(s: &str, fs: f32, vw: f32, vh: f32) -> Option<MaxTrackSizingFunction> {
    if s == "auto" {
        return Some(MaxTrackSizingFunction::AUTO);
    }
    if let Some(f) = s
        .strip_suffix("fr")
        .and_then(|v| v.trim().parse::<f32>().ok())
    {
        return Some(MaxTrackSizingFunction::fr(f));
    }
    if let Some(p) = s
        .strip_suffix('%')
        .and_then(|v| v.trim().parse::<f32>().ok())
    {
        return Some(MaxTrackSizingFunction::percent(p / 100.0));
    }
    parse_length_px(s, fs, vw, vh).map(MaxTrackSizingFunction::length)
}

fn parse_grid_line(raw: &str) -> taffy::geometry::Line<GridPlacement<String>> {
    let (start_s, end_s) = match raw.split_once('/') {
        Some((a, b)) => (a.trim(), Some(b.trim())),
        None => (raw.trim(), None),
    };
    let parse_p = |s: &str| -> GridPlacement<String> {
        if let Some(rest) = s.strip_prefix("span ") {
            if let Ok(n) = rest.trim().parse::<u16>() {
                return GridPlacement::Span(n);
            }
        }
        if let Ok(n) = s.parse::<i16>() {
            return GridPlacement::Line(n.into());
        }
        GridPlacement::Auto
    };
    taffy::geometry::Line {
        start: parse_p(start_s),
        end: end_s.map_or(GridPlacement::Auto, parse_p),
    }
}

// ---------------------------------------------------------------------------
// Leaf measurement

#[allow(clippy::too_many_arguments)]
fn measure_with_look(
    known: TaffySize<Option<f32>>,
    available: TaffySize<AvailableSpace>,
    context: Option<&mut NodeKind>,
    records: &[BoxRecord],
    look: &mut Look,
    view: &login::View,
    page: &LoadedPage,
    vw: f32,
    vh: f32,
) -> TaffySize<f32> {
    let Some(NodeKind::Box(idx)) = context else {
        return TaffySize::ZERO;
    };
    let rec = &records[*idx];
    let max_w = known.width.or(match available.width {
        AvailableSpace::Definite(w) => Some(w),
        _ => None,
    });
    match rec.kind {
        BoxKind::Text => {
            let text = rec.text.as_deref().unwrap_or("");
            let style = text_style_from_css(&rec.style, look.brand.palette.text);
            let block = look.text.shape(&[(text, style)], 1.0, max_w, false);
            TaffySize {
                width: known.width.unwrap_or(block.width.ceil()),
                height: known.height.unwrap_or(block.height.ceil()),
            }
        }
        BoxKind::Image => {
            let (iw, ih) = rec
                .img_src
                .as_deref()
                .and_then(|s| {
                    page.images
                        .get(s)
                        .map(|p| (p.width() as f32, p.height() as f32))
                        .or_else(|| {
                            page.svg_assets
                                .get(s)
                                .map(|t| (t.size().width(), t.size().height()))
                        })
                })
                .unwrap_or((120.0, 80.0));
            fit_intrinsic(known, iw, ih)
        }
        BoxKind::Svg => {
            let (sw, sh) = rec
                .svg_key
                .and_then(|k| page.inline_svgs.get(&k))
                .map(|t| (t.size().width(), t.size().height()))
                .unwrap_or((48.0, 48.0));
            fit_intrinsic(known, sw, sh)
        }
        BoxKind::Slot => {
            let slot = rec.slot_name.as_deref().unwrap_or("");
            let (iw, ih) = measure_slot(slot, view, page, vw, vh);
            TaffySize {
                width: known.width.unwrap_or(iw),
                height: known.height.unwrap_or(ih),
            }
        }
        BoxKind::Element => TaffySize {
            width: known.width.unwrap_or(0.0),
            height: known.height.unwrap_or(0.0),
        },
    }
}

fn measure_approx(
    known: TaffySize<Option<f32>>,
    available: TaffySize<AvailableSpace>,
    context: Option<&mut NodeKind>,
    records: &[BoxRecord],
) -> TaffySize<f32> {
    let Some(NodeKind::Box(idx)) = context else {
        return TaffySize::ZERO;
    };
    let rec = &records[*idx];
    match rec.kind {
        BoxKind::Text => {
            let text = rec.text.as_deref().unwrap_or("");
            let fs = rec.style.font_size.unwrap_or(16.0);
            let char_w = fs * 0.56;
            let raw_w = text.chars().count() as f32 * char_w;
            let max_w = known.width.or(match available.width {
                AvailableSpace::Definite(w) => Some(w.max(fs)),
                _ => None,
            });
            let (w, lines) = match max_w {
                Some(mw) if raw_w > mw => (mw, (raw_w / mw).ceil()),
                _ => (raw_w, 1.0),
            };
            let lh = fs * 1.3;
            TaffySize {
                width: known.width.unwrap_or(w),
                height: known.height.unwrap_or(lines * lh),
            }
        }
        BoxKind::Image | BoxKind::Svg => fit_intrinsic(known, 64.0, 64.0),
        BoxKind::Slot => {
            let def = rec.slot_name.as_deref().and_then(find_slot);
            let (iw, ih) = def.map_or((160.0, 48.0), |d| (d.min_w, d.min_h));
            TaffySize {
                width: known.width.unwrap_or(iw),
                height: known.height.unwrap_or(ih),
            }
        }
        BoxKind::Element => TaffySize {
            width: known.width.unwrap_or(0.0),
            height: known.height.unwrap_or(0.0),
        },
    }
}

fn fit_intrinsic(known: TaffySize<Option<f32>>, iw: f32, ih: f32) -> TaffySize<f32> {
    let ratio = if ih > 0.0 { iw / ih } else { 1.0 };
    match (known.width, known.height) {
        (Some(w), Some(h)) => TaffySize {
            width: w,
            height: h,
        },
        (Some(w), None) => TaffySize {
            width: w,
            height: w / ratio,
        },
        (None, Some(h)) => TaffySize {
            width: h * ratio,
            height: h,
        },
        (None, None) => TaffySize {
            width: iw,
            height: ih,
        },
    }
}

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
// Painting helpers

fn paint_item(
    page: &LoadedPage,
    p: &mut Painter,
    rec: &BoxRecord,
    item: &PaintItem,
    view: &login::View,
    vw: f32,
    vh: f32,
) {
    let (x, y, w, h) = (item.x, item.y, item.w, item.h);
    if w <= 0.0 || h <= 0.0 || item.effective_opacity <= 0.01 {
        return;
    }
    let fs = rec.style.font_size.unwrap_or(16.0);
    let radius = parse_border_radius(&rec.style, fs, vw, vh).min(w.min(h) / 2.0);
    let clip_mask = item.clip.and_then(|(cx, cy, cw, ch)| {
        build_clip_mask(
            p.pixmap_mut().width(),
            p.pixmap_mut().height(),
            cx,
            cy,
            cw,
            ch,
        )
    });

    match rec.kind {
        BoxKind::Element => {
            draw_box_shadow(
                p.pixmap_mut(),
                &rec.style,
                x,
                y,
                w,
                h,
                radius,
                fs,
                vw,
                vh,
                item.effective_opacity,
                clip_mask.as_ref(),
            );
            draw_background(
                page,
                p.pixmap_mut(),
                &rec.style,
                x,
                y,
                w,
                h,
                radius,
                item.effective_opacity,
                clip_mask.as_ref(),
            );
            draw_border(
                p.pixmap_mut(),
                &rec.style,
                x,
                y,
                w,
                h,
                radius,
                fs,
                vw,
                vh,
                item.effective_opacity,
                clip_mask.as_ref(),
            );
        }
        BoxKind::Image => {
            if let Some(src) = rec.img_src.as_deref() {
                let fit = rec.style.get_resolved("object-fit").unwrap_or_default();
                let rounded_mask = if radius > 0.5 {
                    build_rounded_clip_mask(
                        p.pixmap_mut().width(),
                        p.pixmap_mut().height(),
                        x,
                        y,
                        w,
                        h,
                        radius,
                        item.clip,
                    )
                } else {
                    clip_mask.clone()
                };
                if let Some(img) = page.images.get(src) {
                    draw_pixmap_fit(
                        p.pixmap_mut(),
                        img,
                        x,
                        y,
                        w,
                        h,
                        &fit,
                        item.effective_opacity,
                        rounded_mask.as_ref(),
                    );
                } else if let Some(svg) = page.svg_assets.get(src) {
                    draw_svg_tree(
                        p.pixmap_mut(),
                        svg,
                        x,
                        y,
                        w,
                        h,
                        item.effective_opacity,
                        rounded_mask.as_ref(),
                    );
                }
            }
        }
        BoxKind::Svg => {
            if let Some(key) = rec.svg_key {
                if let Some(svg) = page.inline_svgs.get(&key) {
                    draw_svg_tree(
                        p.pixmap_mut(),
                        svg,
                        x,
                        y,
                        w,
                        h,
                        item.effective_opacity,
                        clip_mask.as_ref(),
                    );
                }
            }
        }
        BoxKind::Text => {
            if let Some(text) = rec.text.as_deref() {
                let default_col = p.palette().text;
                let style = text_style_from_css(&rec.style, default_col);
                let laid = p.lay(&[(text, style)], Some(w + 1.0), false);
                let draw_x = match rec.style.get_resolved("text-align").as_deref() {
                    Some("center") => x + ((w - laid.width) / 2.0).max(0.0),
                    Some("right") | Some("end") => x + (w - laid.width).max(0.0),
                    _ => x,
                };
                if let Some((cx, cy, cw, ch)) = item.clip {
                    p.put_clipped(&laid, draw_x, y, (cx, cy, cw, ch));
                } else {
                    p.put(&laid, draw_x, y);
                }
            }
        }
        BoxKind::Slot => {
            if rec.style.visibility.as_deref() == Some("hidden") {
                return;
            }
            // Optional slot background/border styling from author CSS.
            draw_box_shadow(
                p.pixmap_mut(),
                &rec.style,
                x,
                y,
                w,
                h,
                radius,
                fs,
                vw,
                vh,
                item.effective_opacity,
                clip_mask.as_ref(),
            );
            draw_background(
                page,
                p.pixmap_mut(),
                &rec.style,
                x,
                y,
                w,
                h,
                radius,
                item.effective_opacity,
                clip_mask.as_ref(),
            );
            draw_border(
                p.pixmap_mut(),
                &rec.style,
                x,
                y,
                w,
                h,
                radius,
                fs,
                vw,
                vh,
                item.effective_opacity,
                clip_mask.as_ref(),
            );

            let theme = SlotTheme::from_style(&rec.style, p.palette(), fs, vw, vh);
            let slot_name = rec.slot_name.as_deref().unwrap_or("");
            let s = slot_scale(vw, vh);
            draw_slot(p, slot_name, view, page, &theme, x, y, w, h, s);
        }
    }
}

fn text_style_from_css(cs: &ComputedStyle, fallback_color: Rgb) -> TextStyle {
    let family = cs
        .get_resolved("font-family")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let face = if family.contains("display") {
        Face::SerifDisplay
    } else if family.contains("serif") && !family.contains("sans") {
        Face::Serif
    } else {
        Face::Sans
    };
    let size = cs.font_size.unwrap_or(16.0).clamp(8.0, 200.0);
    let color = cs.color.map(Rgba::to_rgb).unwrap_or(fallback_color);
    let mut style = TextStyle::new(face, size, color);
    if let Some(w) = cs.get_resolved("font-weight") {
        let weight = match w.trim().to_ascii_lowercase().as_str() {
            "bold" => 700,
            "semibold" | "demibold" => 600,
            "medium" => 500,
            "light" => 300,
            "normal" => 400,
            other => other.parse::<u16>().unwrap_or(400),
        };
        style = style.weight(weight);
    }
    if cs
        .get_resolved("font-style")
        .is_some_and(|s| s.eq_ignore_ascii_case("italic"))
    {
        style = style.italic();
    }
    if let Some(ls) = cs.get_resolved("letter-spacing") {
        if let Some(em) = ls
            .trim()
            .strip_suffix("em")
            .and_then(|v| v.parse::<f32>().ok())
        {
            style = style.tracking(em);
        } else if let Some(px) = ls
            .trim()
            .strip_suffix("px")
            .and_then(|v| v.parse::<f32>().ok())
        {
            style = style.tracking(px / size);
        }
    }
    if let Some(lh) = cs.get_resolved("line-height") {
        if let Ok(mult) = lh.trim().parse::<f32>() {
            style = style.line_height(mult.clamp(0.7, 3.0));
        } else if let Some(px) = lh
            .trim()
            .strip_suffix("px")
            .and_then(|v| v.parse::<f32>().ok())
        {
            style = style.line_height((px / size).clamp(0.7, 3.0));
        }
    }
    style
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<SkiaPath> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    if r <= 0.5 {
        return SkiaRect::from_xywh(x, y, w, h).map(PathBuilder::from_rect);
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

fn build_clip_mask(pw: u32, ph: u32, x: f32, y: f32, w: f32, h: f32) -> Option<Mask> {
    let mut mask = Mask::new(pw, ph)?;
    let path = rounded_rect_path(x, y, w, h, 0.0)?;
    mask.fill_path(&path, FillRule::Winding, false, Transform::identity());
    Some(mask)
}

#[allow(clippy::too_many_arguments)]
fn build_rounded_clip_mask(
    pw: u32,
    ph: u32,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    parent_clip: Option<(f32, f32, f32, f32)>,
) -> Option<Mask> {
    let (ix, iy, iw, ih) = match parent_clip {
        Some(p) => intersect_rect(p, (x, y, w, h)),
        None => (x, y, w, h),
    };
    let mut mask = Mask::new(pw, ph)?;
    let path = rounded_rect_path(ix, iy, iw, ih, r)?;
    mask.fill_path(&path, FillRule::Winding, true, Transform::identity());
    Some(mask)
}

#[allow(clippy::too_many_arguments)]
fn draw_box_shadow(
    pixmap: &mut Pixmap,
    cs: &ComputedStyle,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    fs: f32,
    vw: f32,
    vh: f32,
    opacity: f32,
    clip: Option<&Mask>,
) {
    let Some(raw) = cs.get_resolved("box-shadow") else {
        return;
    };
    if raw == "none" {
        return;
    }
    for shadow in split_top_level_commas(&raw) {
        let toks = split_css_tokens(&shadow);
        if toks.iter().any(|t| t.eq_ignore_ascii_case("inset")) {
            continue;
        }
        let mut nums = Vec::new();
        let mut color = Rgba {
            r: 0,
            g: 0,
            b: 0,
            a: 90,
        };
        for t in &toks {
            if let Some(c) = parse_color(t) {
                color = c;
            } else if let Some(px) = parse_length_px(t, fs, vw, vh) {
                nums.push(px);
            }
        }
        if nums.len() < 2 {
            continue;
        }
        let ox = nums[0];
        let oy = nums[1];
        let blur = nums.get(2).copied().unwrap_or(0.0).max(0.0);
        let spread = nums.get(3).copied().unwrap_or(0.0);
        let layers = if blur > 1.0 { 4usize } else { 1usize };
        for i in (0..layers).rev() {
            let t = (i + 1) as f32 / layers as f32;
            let expand = spread + blur * t;
            let alpha = ((f32::from(color.a) * opacity) / (layers as f32 * 0.85)).min(255.0) as u8;
            if let Some(path) = rounded_rect_path(
                x + ox - expand * 0.5,
                y + oy - expand * 0.5,
                w + expand,
                h + expand,
                radius + expand * 0.35,
            ) {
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
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    opacity: f32,
    clip: Option<&Mask>,
) {
    let Some(path) = rounded_rect_path(x, y, w, h, radius) else {
        return;
    };
    if let Some(col) = cs.background_color {
        if col.a > 0 {
            let a = (f32::from(col.a) * opacity).round() as u8;
            let mut paint = Paint::default();
            paint.set_color_rgba8(col.r, col.g, col.b, a);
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
    let bg_img = cs
        .get_resolved("background-image")
        .or_else(|| cs.get_resolved("background"));
    if let Some(raw) = bg_img {
        let lower = raw.to_ascii_lowercase();
        if let Some(start) = lower.find("linear-gradient(") {
            if let Some(inner) = extract_func_body(&raw[start + 16..]) {
                if let Some(shader) = build_linear_gradient(inner, x, y, w, h, opacity) {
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
                        clip,
                    );
                }
            }
        } else if let Some(start) = lower.find("radial-gradient(") {
            if let Some(inner) = extract_func_body(&raw[start + 16..]) {
                if let Some(shader) = build_radial_gradient(inner, x, y, w, h, opacity) {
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
                        clip,
                    );
                }
            }
        }
        if let Some(start) = lower.find("url(") {
            if let Some(close) = raw[start + 4..].find(')') {
                let url = raw[start + 4..start + 4 + close]
                    .trim()
                    .trim_matches(|c| c == '"' || c == '\'');
                let size_mode = cs
                    .get_resolved("background-size")
                    .unwrap_or_else(|| "cover".into());
                let rounded_mask = build_rounded_clip_mask(
                    pixmap.width(),
                    pixmap.height(),
                    x,
                    y,
                    w,
                    h,
                    radius,
                    None,
                );
                let active_mask = rounded_mask.as_ref().or(clip);
                if let Some(img) = page.images.get(url) {
                    draw_pixmap_fit(pixmap, img, x, y, w, h, &size_mode, opacity, active_mask);
                } else if let Some(svg) = page.svg_assets.get(url) {
                    draw_svg_tree(pixmap, svg, x, y, w, h, opacity, active_mask);
                }
            }
        }
    }
}

fn build_linear_gradient<'a>(
    inner: &str,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    opacity: f32,
) -> Option<tiny_skia::Shader<'a>> {
    let parts = split_top_level_commas(inner);
    if parts.len() < 2 {
        return None;
    }
    let first = parts[0].trim().to_ascii_lowercase();
    let (angle_deg, stop_start) = if let Some(deg) = first
        .strip_suffix("deg")
        .and_then(|v| v.parse::<f32>().ok())
    {
        (deg, 1)
    } else if first.starts_with("to ") {
        let deg = match first.as_str() {
            "to top" => 0.0,
            "to right" => 90.0,
            "to bottom" => 180.0,
            "to left" => 270.0,
            "to top right" | "to right top" => 45.0,
            "to bottom right" | "to right bottom" => 135.0,
            "to bottom left" | "to left bottom" => 225.0,
            "to top left" | "to left top" => 315.0,
            _ => 180.0,
        };
        (deg, 1)
    } else {
        (180.0, 0)
    };
    let stops = parse_gradient_stops(&parts[stop_start..], opacity)?;
    let rad = (angle_deg - 90.0).to_radians();
    let dx = rad.cos();
    let dy = rad.sin();
    let half = (dx.abs() * w + dy.abs() * h) / 2.0;
    let cx = x + w / 2.0;
    let cy = y + h / 2.0;
    let p0 = tiny_skia::Point::from_xy(cx - dx * half, cy - dy * half);
    let p1 = tiny_skia::Point::from_xy(cx + dx * half, cy + dy * half);
    LinearGradient::new(p0, p1, stops, SpreadMode::Pad, Transform::identity())
}

fn build_radial_gradient<'a>(
    inner: &str,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    opacity: f32,
) -> Option<tiny_skia::Shader<'a>> {
    let parts = split_top_level_commas(inner);
    if parts.len() < 2 {
        return None;
    }
    let stop_start = if parse_color(parts[0].split_whitespace().next().unwrap_or("")).is_none() {
        1
    } else {
        0
    };
    let stops = parse_gradient_stops(&parts[stop_start..], opacity)?;
    let cx = x + w / 2.0;
    let cy = y + h / 2.0;
    let r = w.max(h) * 0.55;
    let center = tiny_skia::Point::from_xy(cx, cy);
    RadialGradient::new(
        center,
        center,
        r.max(1.0),
        stops,
        SpreadMode::Pad,
        Transform::identity(),
    )
}

fn parse_gradient_stops(parts: &[String], opacity: f32) -> Option<Vec<GradientStop>> {
    let mut raw_stops: Vec<(Option<f32>, Rgba)> = Vec::new();
    for p in parts {
        let toks = split_css_tokens(p);
        let Some(col) = toks.first().and_then(|t| parse_color(t)) else {
            continue;
        };
        let pos = toks
            .get(1)
            .and_then(|t| t.strip_suffix('%'))
            .and_then(|v| v.parse::<f32>().ok())
            .map(|pct| (pct / 100.0).clamp(0.0, 1.0));
        raw_stops.push((pos, col));
    }
    if raw_stops.len() < 2 {
        return None;
    }
    let last = raw_stops.len() - 1;
    let stops = raw_stops
        .into_iter()
        .enumerate()
        .map(|(i, (pos, c))| {
            let t = pos.unwrap_or(i as f32 / last as f32);
            let a = (f32::from(c.a) * opacity / 255.0).clamp(0.0, 1.0);
            GradientStop::new(
                t,
                tiny_skia::Color::from_rgba8(c.r, c.g, c.b, (a * 255.0).round() as u8),
            )
        })
        .collect();
    Some(stops)
}

#[allow(clippy::too_many_arguments)]
fn draw_border(
    pixmap: &mut Pixmap,
    cs: &ComputedStyle,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    fs: f32,
    vw: f32,
    vh: f32,
    opacity: f32,
    clip: Option<&Mask>,
) {
    let has_side = cs.get_resolved("border-top").is_some()
        || cs.get_resolved("border-right").is_some()
        || cs.get_resolved("border-bottom").is_some()
        || cs.get_resolved("border-left").is_some();
    if let Some(bw) = parse_border_width(cs, fs, vw, vh) {
        if bw > 0.0 {
            let style_str = cs
                .get_resolved("border-style")
                .or_else(|| cs.get_resolved("border"))
                .unwrap_or_default()
                .to_ascii_lowercase();
            if !(style_str.contains("none")
                && !style_str.contains("solid")
                && !style_str.contains("dashed"))
            {
                let color = cs
                    .get_resolved("border-color")
                    .and_then(|s| parse_color(&s))
                    .or_else(|| {
                        cs.get_resolved("border").and_then(|b| {
                            split_css_tokens(&b)
                                .into_iter()
                                .find_map(|t| parse_color(&t))
                        })
                    })
                    .unwrap_or(Rgba::rgb(255, 255, 255));
                let a = (f32::from(color.a) * opacity).round() as u8;
                if a > 0 {
                    let half = bw / 2.0;
                    if let Some(path) = rounded_rect_path(
                        x + half,
                        y + half,
                        (w - bw).max(0.0),
                        (h - bw).max(0.0),
                        (radius - half).max(0.0),
                    ) {
                        let mut stroke = Stroke {
                            width: bw,
                            line_cap: LineCap::Round,
                            line_join: LineJoin::Round,
                            ..Default::default()
                        };
                        if style_str.contains("dashed") {
                            stroke.dash = StrokeDash::new(vec![bw * 4.0, bw * 3.0], 0.0);
                        }
                        let mut paint = Paint::default();
                        paint.set_color_rgba8(color.r, color.g, color.b, a);
                        paint.anti_alias = true;
                        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), clip);
                    }
                }
            }
        }
    }
    if !has_side {
        return;
    }
    let sides = [
        ("border-top", x, y, x + w, y),
        ("border-right", x + w, y, x + w, y + h),
        ("border-bottom", x, y + h, x + w, y + h),
        ("border-left", x, y, x, y + h),
    ];
    for (prop, x0, y0, x1, y1) in sides {
        let Some((bw, dashed, color)) = parse_side_border(cs, prop, fs, vw, vh) else {
            continue;
        };
        if bw <= 0.0 {
            continue;
        }
        let a = (f32::from(color.a) * opacity).round() as u8;
        if a == 0 {
            continue;
        }
        let half = bw / 2.0;
        let (sx0, sy0, sx1, sy1) = match prop {
            "border-top" => (x0, y0 + half, x1, y1 + half),
            "border-bottom" => (x0, y0 - half, x1, y1 - half),
            "border-left" => (x0 + half, y0, x1 + half, y1),
            _ => (x0 - half, y0, x1 - half, y1),
        };
        let mut pb = PathBuilder::new();
        pb.move_to(sx0, sy0);
        pb.line_to(sx1, sy1);
        if let Some(path) = pb.finish() {
            let mut stroke = Stroke {
                width: bw,
                ..Default::default()
            };
            if dashed {
                stroke.dash = StrokeDash::new(vec![bw * 4.0, bw * 3.0], 0.0);
            }
            let mut paint = Paint::default();
            paint.set_color_rgba8(color.r, color.g, color.b, a);
            pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), clip);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_pixmap_fit(
    dst: &mut Pixmap,
    src: &Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    fit: &str,
    opacity: f32,
    clip: Option<&Mask>,
) {
    let (sw, sh) = (src.width() as f32, src.height() as f32);
    if sw <= 0.0 || sh <= 0.0 {
        return;
    }
    let (sx, sy, ox, oy) = match fit.trim() {
        "contain" => {
            let s = (w / sw).min(h / sh);
            (s, s, x + (w - sw * s) / 2.0, y + (h - sh * s) / 2.0)
        }
        "fill" => (w / sw, h / sh, x, y),
        _ => {
            // cover (default)
            let s = (w / sw).max(h / sh);
            (s, s, x + (w - sw * s) / 2.0, y + (h - sh * s) / 2.0)
        }
    };
    let paint = PixmapPaint {
        opacity: opacity.clamp(0.0, 1.0),
        quality: FilterQuality::Bilinear,
        ..Default::default()
    };
    dst.draw_pixmap(
        0,
        0,
        src.as_ref(),
        &paint,
        Transform::from_scale(sx, sy).post_translate(ox, oy),
        clip,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_svg_tree(
    dst: &mut Pixmap,
    tree: &resvg::usvg::Tree,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    opacity: f32,
    clip: Option<&Mask>,
) {
    let tw = w.round().max(1.0) as u32;
    let th = h.round().max(1.0) as u32;
    let mut tmp = match Pixmap::new(tw, th) {
        Some(p) => p,
        None => return,
    };
    let (sw, sh) = (tree.size().width(), tree.size().height());
    if sw <= 0.0 || sh <= 0.0 {
        return;
    }
    let scale = (w / sw).min(h / sh);
    let ox = (w - sw * scale) / 2.0;
    let oy = (h - sh * scale) / 2.0;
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
            cs.vars
                .get(name)
                .and_then(|v| parse_color(v))
                .map(Rgba::to_rgb)
                .unwrap_or(fallback)
        };
        let text = cs
            .vars
            .get("--reclogin-text")
            .and_then(|v| parse_color(v))
            .or(cs.color)
            .map(Rgba::to_rgb)
            .unwrap_or(pal.text);
        let radius = cs
            .vars
            .get("--reclogin-radius")
            .and_then(|v| parse_length_px(v, fs, vw, vh))
            .unwrap_or(0.0)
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
    if let Some(path) = rounded_rect_path(x, y, w, h, r) {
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
    let bw = 1.0;
    let half = 0.5;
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
            dash: StrokeDash::new(vec![3.0, 3.0], 0.0),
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

fn parse_side_border(
    cs: &ComputedStyle,
    prop: &str,
    fs: f32,
    vw: f32,
    vh: f32,
) -> Option<(f32, bool, Rgba)> {
    let raw = cs.get_resolved(prop)?;
    let lower = raw.to_ascii_lowercase();
    if lower.trim() == "none" || lower.trim() == "0" {
        return Some((0.0, false, Rgba::TRANSPARENT));
    }
    let toks = split_css_tokens(&raw);
    let bw = toks.iter().find_map(|t| parse_length_px(t, fs, vw, vh))?;
    let dashed = lower.contains("dashed");
    let color = toks
        .iter()
        .find_map(|t| parse_color(t))
        .unwrap_or(Rgba::rgb(255, 255, 255));
    Some((bw, dashed, color))
}

// ---------------------------------------------------------------------------
// Small CSS value helpers

fn parse_border_width(cs: &ComputedStyle, fs: f32, vw: f32, vh: f32) -> Option<f32> {
    if let Some(bw) = cs.get_resolved("border-width") {
        if let Some(px) = parse_length_px(&bw, fs, vw, vh) {
            return Some(px);
        }
    }
    if let Some(b) = cs.get_resolved("border") {
        for tok in split_css_tokens(&b) {
            if let Some(px) = parse_length_px(&tok, fs, vw, vh) {
                return Some(px);
            }
        }
    }
    None
}

fn parse_border_radius(cs: &ComputedStyle, fs: f32, vw: f32, vh: f32) -> f32 {
    cs.get_resolved("border-radius")
        .and_then(|s| parse_length_px(s.split_whitespace().next().unwrap_or(&s), fs, vw, vh))
        .unwrap_or(0.0)
        .max(0.0)
}

fn split_css_tokens(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0usize;
    let mut quote = 0u8;
    for ch in s.chars() {
        if quote != 0 {
            cur.push(ch);
            if ch as u8 == quote {
                quote = 0;
            }
            continue;
        }
        match ch {
            '"' | '\'' => {
                quote = ch as u8;
                cur.push(ch);
            }
            '(' => {
                depth += 1;
                cur.push(ch);
            }
            ')' => {
                depth = depth.saturating_sub(1);
                cur.push(ch);
            }
            c if c.is_ascii_whitespace() && depth == 0 => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn split_top_level_commas(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0usize;
    for ch in s.chars() {
        match ch {
            '(' => {
                depth += 1;
                cur.push(ch);
            }
            ')' => {
                depth = depth.saturating_sub(1);
                cur.push(ch);
            }
            ',' if depth == 0 => {
                out.push(std::mem::take(&mut cur));
            }
            _ => cur.push(ch),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

fn extract_func_body(after_open_paren: &str) -> Option<&str> {
    let mut depth = 1usize;
    for (i, ch) in after_open_paren.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&after_open_paren[..i]);
                }
            }
            _ => {}
        }
    }
    None
}

fn collapse_ws(raw: &str, white_space: Option<&str>) -> String {
    if white_space.is_some_and(|w| w.eq_ignore_ascii_case("pre")) {
        return raw.to_string();
    }
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn transform_text(s: &str, tt: Option<&str>) -> String {
    match tt.map(|v| v.to_ascii_lowercase()).as_deref() {
        Some("uppercase") => s.to_uppercase(),
        Some("lowercase") => s.to_lowercase(),
        _ => s.to_string(),
    }
}
