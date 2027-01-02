//! Single source of truth for `reclogin` Agent Pages (Standard 0.1, H1 & H2).
//!
//! Every validator (`html.rs`, `css.rs`, `render.rs`) and the generated design
//! guide (`generate_guide`) read from these exact tables so documented === allowed.

use super::preview::PreviewPreset;
use super::{css, motion, values};

/// Agent Page Standard version implemented here.
pub const STANDARD_VERSION: &str = "0.1";

// ---------------------------------------------------------------------------
// Limits (H3)

pub const MAX_HTML_BYTES: usize = 131_072;
pub const MAX_CSS_BYTES: usize = 131_072;
pub const MAX_ELEMENTS: usize = 400;
pub const MAX_DEPTH: usize = 24;
/// Elements times parts of selectors: what a page asks of the computer for a picture.
pub const MAX_SELECTOR_WORK: usize = 300_000;
pub const MAX_SVG_BYTES: usize = 65_536;
pub const MAX_IMAGES: usize = 16;
pub const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
/// Links to websites: drawn, never opened.
pub const MAX_EXTERNAL_LINKS: usize = 10;
pub const MAX_LINK_BYTES: usize = 2048;
/// Links to a place on the page itself.
pub const MAX_PAGE_LINKS: usize = 20;
/// What every link to a website says about itself (H12).
pub const EXTERNAL_REL: &str = "noopener nofollow ugc";
pub const MAX_DETAILS: usize = 12;
pub const MAX_TABLE_ROWS: usize = 100;
pub const MAX_TABLE_COLUMNS: usize = 20;
pub const MAX_SPAN: usize = 20;
pub const MAX_EDITS: usize = 50;
pub const MAX_VERSIONS_KEPT: usize = 10;
pub const PREVIEW_TTL_SECS: i64 = 24 * 60 * 60;

// ---------------------------------------------------------------------------
// Allowed HTML elements & attributes (H9)

pub const GLOBAL_ATTRS: &[&str] = &[
    "id",
    "class",
    "role",
    "lang",
    "dir",
    "title",
    "aria-label",
    "aria-hidden",
];

/// The values of `dir` and `scope`.
pub const DIRS: &[&str] = &["ltr", "rtl", "auto"];
pub const SCOPES: &[&str] = &["row", "col", "rowgroup", "colgroup"];

pub const VOID_ELEMENTS: &[&str] = &["br", "hr", "img"];

pub const ALLOWED_ELEMENTS: &[(&str, &[&str])] = &[
    ("div", &[]),
    ("section", &[]),
    ("header", &[]),
    ("footer", &[]),
    ("main", &[]),
    ("aside", &[]),
    ("article", &[]),
    ("nav", &[]),
    ("h1", &[]),
    ("h2", &[]),
    ("h3", &[]),
    ("h4", &[]),
    ("h5", &[]),
    ("h6", &[]),
    ("p", &[]),
    ("span", &[]),
    ("strong", &[]),
    ("em", &[]),
    ("b", &[]),
    ("i", &[]),
    ("small", &[]),
    ("code", &[]),
    ("pre", &[]),
    ("blockquote", &[]),
    ("ul", &[]),
    ("ol", &[]),
    ("li", &[]),
    ("figure", &[]),
    ("figcaption", &[]),
    ("img", &["src", "alt", "width", "height"]),
    ("br", &[]),
    ("hr", &[]),
    ("table", &[]),
    ("caption", &[]),
    ("thead", &[]),
    ("tbody", &[]),
    ("tfoot", &[]),
    ("tr", &[]),
    ("th", &["scope", "colspan", "rowspan"]),
    ("td", &["colspan", "rowspan"]),
    ("details", &["open"]),
    ("summary", &[]),
    ("a", &["href", "rel"]),
    ("ap-slot", &["name"]),
    (
        "svg",
        &[
            "viewbox",
            "width",
            "height",
            "fill",
            "stroke",
            "stroke-width",
            "preserveaspectratio",
            "xmlns",
        ],
    ),
];

pub fn allowed_element_attrs(tag: &str) -> Option<&'static [&'static str]> {
    ALLOWED_ELEMENTS
        .iter()
        .find(|(name, _)| *name == tag)
        .map(|(_, attrs)| *attrs)
}

// ---------------------------------------------------------------------------
// Allowed inline SVG elements & attributes (H9, H10, H13)

pub const ALLOWED_SVG_ELEMENTS: &[&str] = &[
    "svg",
    "g",
    "path",
    "circle",
    "ellipse",
    "rect",
    "line",
    "polyline",
    "polygon",
    "defs",
    "lineargradient",
    "radialgradient",
    "stop",
    "clippath",
    "mask",
    "title",
    "desc",
];

pub const ALLOWED_SVG_ATTRS: &[&str] = &[
    "id",
    "class",
    "xmlns",
    "viewbox",
    "width",
    "height",
    "x",
    "y",
    "x1",
    "y1",
    "x2",
    "y2",
    "cx",
    "cy",
    "r",
    "rx",
    "ry",
    "dx",
    "dy",
    "d",
    "points",
    "fill",
    "fill-opacity",
    "fill-rule",
    "stroke",
    "stroke-width",
    "stroke-opacity",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-dasharray",
    "stroke-dashoffset",
    "stroke-miterlimit",
    "opacity",
    "transform",
    "offset",
    "stop-color",
    "stop-opacity",
    "gradientunits",
    "gradienttransform",
    "clip-path",
    "clip-rule",
    "mask",
    "preserveaspectratio",
    "spreadmethod",
    "aria-label",
    "aria-hidden",
    "role",
];

// ---------------------------------------------------------------------------
// Granular protected login slots (H16)

#[derive(Debug, Clone, Copy)]
pub struct SlotDef {
    pub name: &'static str,
    pub required: bool,
    pub protected: bool,
    /// Minimum drawn width in pixels at verification viewports.
    pub min_w: f32,
    /// Minimum drawn height in pixels at verification viewports.
    pub min_h: f32,
    pub description: &'static str,
}

pub const SLOTS: &[SlotDef] = &[
    SlotDef {
        name: "users",
        required: true,
        protected: true,
        min_w: 180.0,
        min_h: 96.0,
        description: "Account list (system users, Guest when enabled, and Other user).",
    },
    SlotDef {
        name: "auth",
        required: true,
        protected: true,
        min_w: 260.0,
        min_h: 120.0,
        description: "Greeting, password / username input, error & Caps Lock notices, what the login waits for (`Checking the password…`), and the LOG IN / Cancel buttons.",
    },
    SlotDef {
        name: "power",
        required: true,
        protected: true,
        min_w: 160.0,
        min_h: 36.0,
        description: "Allowed power actions (Sleep, Restart, Shut down).",
    },
    SlotDef {
        name: "session",
        required: false,
        protected: true,
        min_w: 120.0,
        min_h: 32.0,
        description: "Desktop session selector (Wayland/X11). If omitted, shown inside `auth` when multiple sessions exist.",
    },
    SlotDef {
        name: "clock",
        required: false,
        protected: true,
        min_w: 100.0,
        min_h: 36.0,
        description: "Current time, date, hostname, and active A/B root indicator.",
    },
    SlotDef {
        name: "brand",
        required: false,
        protected: true,
        min_w: 80.0,
        min_h: 28.0,
        description: "OS brand mark and name.",
    },
    SlotDef {
        name: "layout",
        required: false,
        protected: true,
        min_w: 96.0,
        min_h: 28.0,
        description: "Keyboard layout switcher. If omitted, shown in the host safety bar when multiple layouts exist.",
    },
    SlotDef {
        name: "osk",
        required: false,
        protected: true,
        min_w: 96.0,
        min_h: 28.0,
        description: "On-screen keyboard toggle button. If omitted, shown in the host safety bar.",
    },
];

pub fn find_slot(name: &str) -> Option<&'static SlotDef> {
    SLOTS.iter().find(|s| s.name == name)
}

// ---------------------------------------------------------------------------
// Style hook CSS custom properties read by host-drawn slots

pub const SLOT_STYLE_HOOKS: &[(&str, &str)] = &[
    (
        "--reclogin-surface",
        "Panel / card surface colour inside slots.",
    ),
    (
        "--reclogin-surface-sunken",
        "Input field background colour.",
    ),
    (
        "--reclogin-surface-raised",
        "Raised dropdown / menu surface colour.",
    ),
    ("--reclogin-text", "Primary text colour inside slots."),
    ("--reclogin-text-secondary", "Secondary label text colour."),
    ("--reclogin-text-muted", "Muted hint text colour."),
    (
        "--reclogin-accent",
        "Selected row, active indicator, and focus ring colour.",
    ),
    (
        "--reclogin-accent-ink",
        "Text/icon colour drawn on top of `--reclogin-accent`.",
    ),
    (
        "--reclogin-action",
        "Primary button fill colour (LOG IN / Return).",
    ),
    ("--reclogin-on-action", "Primary button text colour."),
    (
        "--reclogin-rule",
        "Hairline divider and unfocused border colour.",
    ),
    ("--reclogin-bad", "Error border and error message colour."),
    ("--reclogin-ok", "Success message colour."),
    ("--reclogin-warn", "Caps Lock warning colour."),
    (
        "--reclogin-radius",
        "Corner radius in px applied to inputs, buttons, and avatar boxes (0..24).",
    ),
];

// ---------------------------------------------------------------------------
// Allowed CSS properties (H9, H15, H16, H19): the table is in `values.rs`

pub fn is_allowed_css_property(name: &str) -> bool {
    name.starts_with("--") || values::property(name).is_some()
}

/// Which MCP tool names the generated guide references.
#[derive(Debug, Clone, Copy)]
pub struct ToolNames {
    pub guide: &'static str,
    pub get: &'static str,
    pub preview: &'static str,
    pub publish: &'static str,
    pub remove: &'static str,
}

impl ToolNames {
    pub const STANDARD: ToolNames = ToolNames {
        guide: "get_design_guide",
        get: "get_design",
        preview: "preview_design",
        publish: "publish_design",
        remove: "remove_design",
    };

    pub const RECMCP: ToolNames = ToolNames {
        guide: "login_page_guide",
        get: "login_page_get",
        preview: "login_page_preview",
        publish: "login_page_publish",
        remove: "login_page_remove",
    };
}

/// Generate the complete, machine-readable Agent Page Standard 0.1 design guide
/// directly from the validator tables above (H1, H2).
pub fn generate_guide(tools: ToolNames, brand_images: &[String], page_assets: &[String]) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# reclogin Agent Page Design Guide (Standard {STANDARD_VERSION})\n\n"
    ));
    out.push_str(
        "You are designing a personalized login screen for `reclogin` (LevitateOS / AcornOS).\n\
         It is rendered directly to the KMS framebuffer in pure Rust (`taffy` Flexbox/Grid + `tiny-skia` + `cosmic-text` + `resvg`).\n\
         There is **no browser, no JavaScript, and no network access**. Press `F1` on the login screen at any time to toggle between an Agent Page and the built-in screen.\n\n",
    );

    out.push_str("## Workflow\n\n");
    out.push_str(&format!(
        "1. Read this guide first (`{}`).\n\
         2. Inspect the current page or earlier versions if editing (`{}`).\n\
         3. Call `{}` with `html` + `css` (or atomic `edits`) and optional `disclosure` (`human-only`, `ai-assisted`, or `ai-autonomous`). Inspect any errors and the rendered PNG preview.\n\
         4. Show the preview to the user and get explicit approval before publishing.\n\
         5. Call `{}` with the exact `preview_id` (re-validates everything and snapshots the previous live version for rollback).\n\
         6. Call `{}` with `confirm: true` to restore the built-in login screen (the removed page is kept in version history).\n\n",
        tools.guide, tools.get, tools.preview, tools.publish, tools.remove
    ));

    out.push_str("## Scope & Shipped Default\n\n");
    out.push_str(
        "- `system`: System-wide login page override (`/var/lib/reclogin/page/`).\n\
         - `me`: Your personal login page override (`/var/lib/reclogin/pages/<user>/`), shown whenever your account is selected.\n\
         - Shipped default: When no custom override is published, `reclogin-greeter` loads `/usr/share/reclogin/page/`. Calling `get` returns it with `source: \"default\"` and `live: false`, and calling `preview` with `edits` applies atomic edits directly against that shipped default.\n\
         - Recovery fallback: The compiled Rust built-in screens are strictly the `F1` / validation-error recovery fallback.\n\n",
    );

    out.push_str("## Limits (H3)\n\n");
    out.push_str(&format!(
        "- HTML size: max `{MAX_HTML_BYTES}` bytes\n\
         - CSS size: max `{MAX_CSS_BYTES}` bytes\n\
         - Total elements: max `{MAX_ELEMENTS}`\n\
         - Element nesting depth: max `{MAX_DEPTH}`\n\
         - Elements times parts of CSS selectors (`.a .b` has two parts): max `{MAX_SELECTOR_WORK}`, so 100 elements may have 3000 parts\n\
         - Inline `<svg>` size: max `{MAX_SVG_BYTES}` bytes each\n\
         - Images per page: max `{MAX_IMAGES}` (each max `{MAX_IMAGE_BYTES}` bytes; local PNG/SVG only)\n\
         - Links to websites: max `{MAX_EXTERNAL_LINKS}`; links to parts of the page: max `{MAX_PAGE_LINKS}`\n\
         - Tables: max `{MAX_TABLE_ROWS}` rows and `{MAX_TABLE_COLUMNS}` columns; `colspan` and `rowspan` max `{MAX_SPAN}`\n\
         - `<details>` per page: max `{MAX_DETAILS}`\n\
         - `@keyframes` per page: max `{}`, each max `{}` places; elements that move: max `{}`; duration and delay: max `{}` seconds\n\
         - Atomic edits per call: max `{MAX_EDITS}`\n\
         - Version history kept: `{MAX_VERSIONS_KEPT}`\n\
         - Preview expiry: `24 hours`\n\n",
        motion::MAX_KEYFRAMES,
        motion::MAX_STOPS,
        motion::MAX_ANIMATED,
        motion::MAX_SECONDS,
    ));

    out.push_str("## Protected Login Slots (`<ap-slot name=\"...\">`)\n\n");
    out.push_str(
        "You compose the layout freely; `reclogin` draws the interactive controls inside each `<ap-slot>` and owns all keyboard/pointer handling, PAM prompts, and confirmation modals.\n\
         Do NOT nest `<ap-slot>` tags. Do NOT duplicate a slot name. Do NOT hide (`display: none`, `visibility: hidden`, `opacity < 0.85`, `pointer-events: none`), shrink below its minimum box, move off-screen, or cover a slot with another element.\n\n\
         | Slot | Required | Min Size (px) | What `reclogin` draws |\n\
         | --- | --- | --- | --- |\n",
    );
    for slot in SLOTS {
        out.push_str(&format!(
            "| `{}` | {} | {}×{} | {} |\n",
            slot.name,
            if slot.required { "yes" } else { "no" },
            slot.min_w as u32,
            slot.min_h as u32,
            slot.description
        ));
    }

    out.push_str("\n## Styling Slots via CSS Custom Properties\n\n");
    out.push_str(
        "Set these on `:root`, `.ap-page`, or individual `ap-slot[name=\"...\"]` selectors (unset values fall back to the OS brand palette):\n\n\
         | Custom Property | Purpose |\n\
         | --- | --- |\n",
    );
    for (prop, desc) in SLOT_STYLE_HOOKS {
        out.push_str(&format!("| `{prop}` | {desc} |\n"));
    }

    out.push_str("\n## Dynamic State Selectors\n\n");
    out.push_str(
        "The runtime root element receives these attributes so your CSS can react to every user-noticeable login state:\n\
         - `data-screen`: `\"login\" | \"return\" | \"guest\" | \"other\" | \"no-users\" | \"conversation\" | \"shutdown\" | \"keyboard\" | \"second\"`\n\
         - `data-state`: `\"ready\" | \"auto\" | \"checking\" | \"asked\" | \"starting\" | \"cancelling\" | \"returning\" | \"ending-guest\" | \"going-down\"` (what the login is doing; `ready` waits for the person, `asked` shows a further question of PAM's, `auto` is an automatic login with the page still usable)\n\
         - `data-user=\"<account>\"` (when a listed user is selected)\n\
         - `data-error=\"true\"` (when an authentication error notice or PAM error message is displayed)\n\
         - `data-busy=\"true\"` (while a login, return, or guest-end request is in flight, or the computer goes down: every `data-state` but `ready`, `auto` and `asked`)\n\
         - `data-caps-lock=\"true\"` (when Caps Lock is active)\n\
         - `data-menu-open=\"true\"` (when the session selector menu is open)\n\
         - `data-guest-running=\"true\"` (when a guest session is currently running)\n\
         - `data-power-action=\"restart\" | \"shut-down\"` (when a power confirmation prompt is open; `\"sleep\"` if ever requested)\n\n\
         ### Host-Protected Overlays & Secondary Monitors (H16)\n\n\
         - `conversation` (PAM further questions / expired password), `shutdown` (power confirmation), and `keyboard` (on-screen keyboard) are rendered **cohesively inside your Agent Page canvas** using a protective host scrim and your resolved `--reclogin-*` custom properties (including `--reclogin-radius`). All PAM prompts, power confirmation dialogs, and OSK keys remain 100% host-drawn and protected — they can never be hidden, replaced, or spoofed.\n\
         - `session` menu opens anchored near `<ap-slot name=\"session\">` (or centered if omitted) using the slot's resolved `--reclogin-*` tokens, always on top.\n\
         - `second` (secondary monitors) renders with no interactive slots or hit areas. If your CSS defines `[data-screen=\"second\"]` rules (e.g. hiding `.top`, `.workspace`, `.bar` and adjusting backgrounds or `--reclogin-*` tokens), those apply directly; otherwise a protective scrim dims the primary canvas. The host then draws the ambient brand mark, OS name, and \"Log in on the other screen.\" on top.\n\
         - What the login waits for (`Checking the password…`, `Starting the desktop…`, `Going back to Ada's desktop…` and the like) and its Cancel button are host-drawn in `<ap-slot name=\"auth\">`, in the line under the field that every page has. Style around them with `data-state`; hiding, fading or covering the slot in any of these states is an error.\n\
         - Validation (`verify_drawn`) checks declared `<ap-slot>` visibility, bounds, minimum size, opacity, and occlusion across viewports (`1920×1080`, `1280×800`, `1024×768`) and states (`login`, `other`, `wrong-password`, `expired-password`, `shutdown`, `auto`, `checking`, `starting`, `cancelling`, `returning`, `ending-guest`, `restarting`, `shutting-down`). Screens larger than `1920×1080` (such as `3840×2160`) scale `px`, `rem`, host slots, and pointer uniformly; pass `--size 3840x2160` to `reclogin-page preview` to inspect HiDPI scaling.\n\n\
         ### Preview State Presets\n\n",
    );
    let presets: Vec<String> = PreviewPreset::names()
        .iter()
        .map(|name| format!("`{name}`"))
        .collect();
    out.push_str(&format!(
        "Preview any state before publishing: {}.\n\n",
        presets.join(", ")
    ));

    out.push_str("## Allowed HTML Elements (H9)\n\n");
    out.push_str(&format!(
        "Global attributes on all HTML elements: {}.\n\n",
        GLOBAL_ATTRS
            .iter()
            .map(|a| format!("`{a}`"))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    for (tag, attrs) in ALLOWED_ELEMENTS {
        if attrs.is_empty() {
            out.push_str(&format!("- `<{tag}>`\n"));
        } else {
            let list = attrs
                .iter()
                .map(|a| format!("`{a}`"))
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!("- `<{tag}>` — extra attrs: {list}\n"));
        }
    }
    out.push_str(
        "\nForbidden (always refused with exact `code`, `line`, `column`): `<script>`, `<style>`, `<iframe>`, `<object>`, `<embed>`, `<form>`, `<input>`, `<textarea>`, `<select>`, `<button>`, `<base>`, `<meta>`, `<link>`, `<noscript>`, `<template>`, any `on*` event handler, `style=\"...\"`, `hx-*`, `x-on:*`, and any unknown tag or attribute.\n\n",
    );

    out.push_str("## Allowed Inline SVG (H10, H13)\n\n");
    out.push_str(&format!(
        "Elements: {}.\n\nAttributes: {}.\n\nNo `<script>`, `<foreignObject>`, `<animate*>`, `<set>`, `on*`, or external `href`/`xlink:href`.\n\n",
        ALLOWED_SVG_ELEMENTS
            .iter()
            .map(|t| format!("`{t}`"))
            .collect::<Vec<_>>()
            .join(", "),
        ALLOWED_SVG_ATTRS
            .iter()
            .map(|a| format!("`{a}`"))
            .collect::<Vec<_>>()
            .join(", ")
    ));

    out.push_str(&format!(
        "## Tables, Folds, Links and Direction\n\n\
         - `<table>` holds `<caption>`, `<thead>`, `<tbody>`, `<tfoot>` and `<tr>`; a `<tr>` holds `<th>` and `<td>`. Columns are as wide as their content asks. There is no space, padding or line between cells until you set `gap` on the table, `padding` and `border`. Give headers a `scope`: {}.\n\
         - `<details>` opens and closes with a click, a touch, or Tab and then Enter or Space. Its first element is `<summary>`. `open` makes it start open, and `details[open]` in CSS follows what the person does. A slot in `<details>` is refused, and so is a page whose slots lose their place when one is opened. Folds that are safe by themselves but not together cannot be open together: the press that would cover a slot changes nothing.\n\
         - `<a href=\"#id\">` brings the element with that `id` into view: it opens the `<details>` it is in, and scrolls a box with `overflow: hidden` that has no slot in it. The screen itself never scrolls.\n\
         - `<a href=\"https://…\">` is drawn, and pressing it does nothing: the login screen has no browser, starts no program and uses no network. The check warns about each one. `rel=\"{EXTERNAL_REL}\"` is written for you. Every other address is refused.\n\
         - Summaries and links come after the controls of the login screen in the Tab order, and the host draws a ring around the one that has the focus. Typed letters go to the password field all the time.\n\
         - `dir` is {} on any element: the start and end of text, the order in rows, grids and tables, and the side of the fold's arrow follow it.\n\
         - Text in other scripts and emoji is drawn with the fonts of the installed system. Set `lang` (`ja`, `zh`, `ko`) for the right shapes of shared characters.\n\n",
        SCOPES.iter().map(|s| format!("`{s}`")).collect::<Vec<_>>().join(", "),
        DIRS.iter().map(|s| format!("`{s}`")).collect::<Vec<_>>().join(", "),
    ));

    out.push_str("## Allowed CSS Properties (H9, H15, H16, H19)\n\n");
    out.push_str("Any other property, and any other value, is an error with its line and column. Nothing is passed over in silence.\n\n| Property | Values |\n| --- | --- |\n");
    for p in values::PROPERTIES {
        out.push_str(&format!("| `{}` | {} |\n", p.name, p.takes));
    }
    out.push_str("| `--*` | your own custom properties, for `var()` |\n\n");
    out.push_str(&values::legend());
    out.push_str(&format!(
        "\n- Selectors: tag, `.class`, `#id`, `[attr]`, `[attr=\"val\"]`, `[attr~=\"val\"]`, `[attr^=\"val\"]`, `:root`, `*`, descendant (` `), child (`>`), comma lists (`,`).\n\
         - `@media` conditions, joined with `and`: {}.\n\
         - On a screen larger than 1920×1080 the page and its controls grow with it: `px` and `rem` become larger, and `@media` counts in these larger pixels, so 3840×2160 is laid out as 1920×1080. Do not write rules for 4K screens.\n\
         - `!important` works. A rule inside a rule does not.\n\
         - Refused: `position: fixed`, `@import`, `@font-face`, `content` (all text must live in HTML), addresses other than local images, unknown properties, values, functions and at-rules, also when they are written with CSS escapes.\n\
         - Contrast: protected slots require contrast ≥ 3.0 when both foreground and background colours are known; regular text warns below 4.5 (P2).\n\
         - Hidden text (H20): text that no state of the login screen shows gives a warning: too small, not displayed, invisible, see-through, off the screen, covered, or in the colour of what is behind it.\n\n\
         ### Before Your CSS\n\n\
         Unlike in a browser, elements have no margins, padding or sizes of their own: headings, lists and paragraphs look like plain text until you style them, and lists have no bullets. `box-sizing` starts as `border-box`. Only this is there: `strong`, `b`, `th` bold; `em`, `i` italic; `th`, `caption` centred; `pre` keeps its lines; `a` underlined. Text starts at 16px in the sans font of the system. An inline element with a background, border, padding or margin stays together as one box in its line. `opacity` fades each text and box on its own. The arrow of a `<summary>` is there while its `display` is not `flex` or `grid`.\n\n",
        css::MEDIA_FEATURES.split(", ").map(|f| format!("`{f}`")).collect::<Vec<_>>().join(", "),
    ));

    out.push_str(&format!(
        "## Motion (P3)\n\n\
         - `@keyframes` may change only {}. Nothing else moves, so the page is never laid out again.\n\
         - An animation starts when its element comes on the screen. At most 30 frames a second are drawn, and none while nothing moves, the screen is off or another console is shown.\n\
         - Refused: an animation on a slot or on an element with a slot in it, an animated element that can come over a slot at any moment, and light that changes more than {} times a second.\n\
         - `@media (prefers-reduced-motion: reduce)` matches when the computer is set to it (`reduced_motion = on` in `/etc/reclogin.conf`). Then every animation is shown at its end and nothing moves. An animation without an end is then not shown at all.\n\
         - Movement longer than {} seconds gives a warning: people cannot pause it here (WCAG 2.2.2).\n\n",
        motion::KEYFRAME_PROPERTIES.iter().map(|p| format!("`{p}`")).collect::<Vec<_>>().join(", "),
        motion::MAX_CHANGES_PER_SECOND,
        motion::LONG_SECONDS,
    ));

    out.push_str("## Available Local Images\n\n");
    if brand_images.is_empty() && page_assets.is_empty() {
        out.push_str("No local images were discovered for this brand directory.\n\n");
    } else {
        for name in brand_images {
            out.push_str(&format!("- `brand/{name}`\n"));
        }
        for name in page_assets {
            out.push_str(&format!("- `assets/{name}`\n"));
        }
        out.push('\n');
    }

    out.push_str("## Minimal Valid Example\n\n```html\n");
    out.push_str(
        "<main class=\"ap-page\">\n\
           <header class=\"top\">\n\
             <ap-slot name=\"brand\"></ap-slot>\n\
             <ap-slot name=\"clock\"></ap-slot>\n\
           </header>\n\
           <section class=\"center\">\n\
             <ap-slot name=\"users\"></ap-slot>\n\
             <ap-slot name=\"auth\"></ap-slot>\n\
           </section>\n\
           <footer class=\"bar\">\n\
             <ap-slot name=\"layout\"></ap-slot>\n\
             <ap-slot name=\"osk\"></ap-slot>\n\
             <ap-slot name=\"session\"></ap-slot>\n\
             <ap-slot name=\"power\"></ap-slot>\n\
           </footer>\n\
         </main>\n",
    );
    out.push_str("```\n");
    out
}
