//! Pure-Rust, line/column-tracking HTML tokenizer, tree builder, allowlist
//! validator, and canonical serializer for Agent Page Standard 0.1.
//!
//! Enforces H3 (size/element/depth limits), H4/H5/H6 (refuse don't repair,
//! report every error with code/line/column), H9 (allow don't block + canonical
//! re-serialization), H10 (no scripts/handlers/hx-*), H11 (no author forms),
//! H13 (local assets only), H16 (protected `<ap-slot>` presence & invariants),
//! P2/P6 (accessibility & heading warnings), and 7.2 (`ai-disclosure`).

use std::collections::{BTreeMap, BTreeSet};

use super::diagnostics::{line_col, Disclosure, Problem, ProblemBag};
use super::spec::{
    allowed_element_attrs, find_slot, ALLOWED_SVG_ATTRS, ALLOWED_SVG_ELEMENTS, GLOBAL_ATTRS,
    MAX_DEPTH, MAX_ELEMENTS, MAX_HTML_BYTES, MAX_IMAGES, MAX_SVG_BYTES, SLOTS, VOID_ELEMENTS,
};

#[derive(Debug, Clone)]
pub struct HtmlDoc {
    pub roots: Vec<Node>,
    pub slots: BTreeMap<String, SlotLocation>,
    pub disclosure: Option<Disclosure>,
}

#[derive(Debug, Clone)]
pub struct SlotLocation {
    pub line: usize,
    pub column: usize,
}

#[derive(Debug, Clone)]
pub enum Node {
    Element(Element),
    Text(String),
}

#[derive(Debug, Clone)]
pub struct Element {
    pub tag: String,
    pub attrs: BTreeMap<String, String>,
    pub children: Vec<Node>,
    /// Raw sanitized inline SVG markup (populated only for `<svg>` elements).
    pub svg_markup: Option<String>,
    pub line: usize,
    pub column: usize,
}

impl Element {
    pub fn id(&self) -> Option<&str> {
        self.attrs.get("id").map(String::as_str)
    }

    pub fn has_class(&self, cls: &str) -> bool {
        self.attrs
            .get("class")
            .is_some_and(|classes| classes.split_whitespace().any(|c| c == cls))
    }

    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.get(name).map(String::as_str)
    }
}

/// Validate and parse `source` into a canonical [`HtmlDoc`].
pub fn parse_and_validate(
    source: &str,
    disclosure: Option<Disclosure>,
    errors: &mut ProblemBag,
    warnings: &mut ProblemBag,
) -> Option<HtmlDoc> {
    if source.len() > MAX_HTML_BYTES {
        errors.push(
            Problem::new(
                "html-too-large",
                format!(
                    "HTML is {} bytes; the maximum allowed is {MAX_HTML_BYTES} bytes.",
                    source.len()
                ),
                0,
                0,
            )
            .with_param("bytes", source.len())
            .with_param("max", MAX_HTML_BYTES),
        );
    }

    let mut parser = Parser {
        src: source,
        pos: 0,
        errors,
        warnings,
        element_count: 0,
        image_count: 0,
        slots: BTreeMap::new(),
        seen_slots: BTreeSet::new(),
        h1_count: 0,
        last_heading: None,
    };

    let mut roots = Vec::new();
    let mut stack: Vec<OpenFrame> = Vec::new();

    while parser.pos < parser.src.len() {
        if parser.src[parser.pos..].starts_with("<!--") {
            let start = parser.pos;
            if let Some(end) = parser.src[start + 4..].find("-->") {
                parser.pos = start + 4 + end + 3;
            } else {
                let (line, col) = line_col(parser.src, start);
                parser.errors.push(Problem::new(
                    "unclosed-comment",
                    "HTML comment `<!--` is missing its closing `-->`.",
                    line,
                    col,
                ));
                parser.pos = parser.src.len();
            }
            continue;
        }
        if parser.src[parser.pos..].starts_with("<!") || parser.src[parser.pos..].starts_with("<?") {
            let start = parser.pos;
            let (line, col) = line_col(parser.src, start);
            parser.errors.push(Problem::new(
                "markup-declaration-not-allowed",
                "DOCTYPE and processing instructions are not allowed in an Agent Page fragment. Start directly with your root element (e.g. `<main class=\"ap-page\">`).",
                line,
                col,
            ));
            if let Some(gt) = parser.src[start..].find('>') {
                parser.pos = start + gt + 1;
            } else {
                parser.pos = parser.src.len();
            }
            continue;
        }
        if parser.src.as_bytes()[parser.pos] == b'<' {
            let start = parser.pos;
            let in_svg = stack.iter().any(|f| f.is_svg);
            let inside_slot = stack.iter().any(|f| f.el.tag == "ap-slot");

            if parser.src[start..].starts_with("</") {
                let (name, end_pos) = parser.read_end_tag(start);
                parser.pos = end_pos;
                if name.is_empty() {
                    continue;
                }
                let lower = name.to_ascii_lowercase();
                if let Some(idx) = stack.iter().rposition(|f| f.el.tag == lower) {
                    if idx + 1 != stack.len() {
                        let (line, col) = line_col(parser.src, start);
                        parser.errors.push(Problem::new(
                            "mismatched-closing-tag",
                            format!(
                                "Closing tag `</{lower}>` does not match open element `<{}>`.",
                                stack.last().unwrap().el.tag
                            ),
                            line,
                            col,
                        ));
                    }
                    let closed_frames: Vec<OpenFrame> = stack.drain(idx..).collect();
                    // Rebuild closed frames from inner to outer.
                    let mut current: Option<Element> = None;
                    for mut frame in closed_frames.into_iter().rev() {
                        if let Some(child) = current {
                            frame.el.children.push(Node::Element(child));
                        }
                        if frame.el.tag == "svg" && !frame.svg_bad {
                            let raw_svg = &parser.src[frame.start_offset..parser.pos];
                            if raw_svg.len() > MAX_SVG_BYTES {
                                parser.errors.push(Problem::new(
                                    "svg-too-large",
                                    format!(
                                        "Inline `<svg>` is {} bytes; the maximum allowed is {MAX_SVG_BYTES} bytes.",
                                        raw_svg.len()
                                    ),
                                    frame.el.line,
                                    frame.el.column,
                                ));
                            } else {
                                frame.el.svg_markup = Some(serialize_svg_element(&frame.el));
                            }
                        }
                        current = Some(frame.el);
                    }
                    if let Some(el) = current {
                        if let Some(parent) = stack.last_mut() {
                            parent.el.children.push(Node::Element(el));
                        } else {
                            roots.push(Node::Element(el));
                        }
                    }
                } else {
                    let (line, col) = line_col(parser.src, start);
                    parser.errors.push(Problem::new(
                        "unexpected-closing-tag",
                        format!("Unexpected closing tag `</{lower}>` with no matching open element."),
                        line,
                        col,
                    ));
                }
                continue;
            }

            let Some(parsed_tag) = parser.read_start_tag(start) else {
                parser.pos = start + 1;
                continue;
            };
            parser.pos = parsed_tag.end_pos;
            let (line, col) = line_col(parser.src, start);
            let tag_lower = parsed_tag.name.to_ascii_lowercase();
            let depth = stack.len() + 1;
            parser.element_count += 1;

            if parser.element_count > MAX_ELEMENTS {
                parser.errors.push(
                    Problem::new(
                        "too-many-elements",
                        format!(
                            "Page has more than {MAX_ELEMENTS} elements; simplify the markup."
                        ),
                        line,
                        col,
                    )
                    .with_param("max", MAX_ELEMENTS),
                );
            }
            if depth > MAX_DEPTH {
                parser.errors.push(
                    Problem::new(
                        "too-deep",
                        format!(
                            "Element `<{tag_lower}>` is nested {depth} levels deep; maximum allowed is {MAX_DEPTH}."
                        ),
                        line,
                        col,
                    )
                    .with_param("depth", depth)
                    .with_param("max", MAX_DEPTH),
                );
            }

            let svg_bad = if in_svg || tag_lower == "svg" {
                !parser.validate_svg_tag(&tag_lower, &parsed_tag.attrs, line, col)
            } else {
                parser.validate_html_tag(&tag_lower, &parsed_tag.attrs, inside_slot, line, col);
                false
            };

            let mut attrs = BTreeMap::new();
            for (k, v, _, _) in parsed_tag.attrs {
                let kl = k.to_ascii_lowercase();
                if kl == "ai-disclosure" {
                    continue;
                }
                attrs.insert(kl, v);
            }

            let mut el = Element {
                tag: tag_lower.clone(),
                attrs,
                children: Vec::new(),
                svg_markup: None,
                line,
                column: col,
            };

            let is_void = !in_svg && VOID_ELEMENTS.contains(&tag_lower.as_str());
            if parsed_tag.self_closing || is_void {
                if tag_lower == "svg" && !svg_bad {
                    el.svg_markup = Some(serialize_svg_element(&el));
                }
                if let Some(parent) = stack.last_mut() {
                    if svg_bad {
                        parent.svg_bad = true;
                    }
                    parent.el.children.push(Node::Element(el));
                } else {
                    roots.push(Node::Element(el));
                }
            } else {
                let is_svg = in_svg || tag_lower == "svg";
                stack.push(OpenFrame {
                    el,
                    is_svg,
                    svg_bad,
                    start_offset: start,
                });
            }
        } else {
            let start = parser.pos;
            let next_lt = parser.src[start..]
                .find('<')
                .map_or(parser.src.len(), |i| start + i);
            let raw_text = &parser.src[start..next_lt];
            parser.pos = next_lt;
            let decoded = decode_entities(raw_text);
            if !decoded.is_empty() {
                if let Some(parent) = stack.last_mut() {
                    parent.el.children.push(Node::Text(decoded));
                } else if !decoded.trim().is_empty() {
                    roots.push(Node::Text(decoded));
                }
            }
        }
    }

    // Close any unclosed tags and report them.
    while let Some(frame) = stack.pop() {
        parser.errors.push(Problem::new(
            "unclosed-element",
            format!("Element `<{}>` was never closed.", frame.el.tag),
            frame.el.line,
            frame.el.column,
        ));
        if let Some(parent) = stack.last_mut() {
            parent.el.children.push(Node::Element(frame.el));
        } else {
            roots.push(Node::Element(frame.el));
        }
    }

    // Verify all required slots are present (H16).
    for slot in SLOTS.iter().filter(|s| s.required) {
        if !parser.seen_slots.contains(slot.name) {
            parser.errors.push(
                Problem::new(
                    "missing-required-slot",
                    format!(
                        "Required login slot `<ap-slot name=\"{}\"></ap-slot>` is missing.",
                        slot.name
                    ),
                    0,
                    0,
                )
                .with_param("slot", slot.name),
            );
        }
    }

    // Root check & heading warnings (P6).
    if roots.iter().filter(|n| matches!(n, Node::Element(_))).count() == 0 {
        parser.errors.push(Problem::new(
            "empty-page",
            "The Agent Page HTML contains no elements.",
            0,
            0,
        ));
    }
    if parser.h1_count > 1 {
        parser.warnings.push(Problem::new(
            "multiple-h1",
            format!(
                "Page contains {} `<h1>` elements; Standard P6 recommends exactly one `<h1>`.",
                parser.h1_count
            ),
            0,
            0,
        ));
    }

    if !parser.errors.is_empty() {
        return None;
    }

    Some(HtmlDoc {
        roots,
        slots: parser.slots,
        disclosure,
    })
}

/// Serialize a validated [`HtmlDoc`] into canonical, safe HTML (H9, 7.2).
pub fn serialize_canonical(doc: &HtmlDoc) -> String {
    let mut out = String::new();
    let mut stamped = false;
    for node in &doc.roots {
        if !stamped {
            if let Node::Element(el) = node {
                write_element(&mut out, el, doc.disclosure);
                stamped = true;
                continue;
            }
        }
        write_node(&mut out, node);
    }
    out
}

fn write_node(out: &mut String, node: &Node) {
    match node {
        Node::Text(text) => escape_text(out, text),
        Node::Element(el) => write_element(out, el, None),
    }
}

fn write_element(out: &mut String, el: &Element, disclosure: Option<Disclosure>) {
    out.push('<');
    out.push_str(&el.tag);
    for (k, v) in &el.attrs {
        out.push(' ');
        out.push_str(k);
        out.push_str("=\"");
        escape_attr(out, v);
        out.push('"');
    }
    if let Some(d) = disclosure {
        out.push_str(" ai-disclosure=\"");
        out.push_str(d.as_str());
        out.push('"');
    }
    if VOID_ELEMENTS.contains(&el.tag.as_str()) {
        out.push_str(" />");
        return;
    }
    out.push('>');
    for child in &el.children {
        write_node(out, child);
    }
    out.push_str("</");
    out.push_str(&el.tag);
    out.push('>');
}

fn serialize_svg_element(el: &Element) -> String {
    let mut out = String::new();
    write_svg_node(&mut out, el, true);
    out
}

fn write_svg_node(out: &mut String, el: &Element, is_root: bool) {
    out.push('<');
    out.push_str(canonical_svg_tag(&el.tag));
    if is_root && !el.attrs.contains_key("xmlns") {
        out.push_str(" xmlns=\"http://www.w3.org/2000/svg\"");
    }
    for (k, v) in &el.attrs {
        if !ALLOWED_SVG_ATTRS.contains(&k.as_str()) {
            continue;
        }
        out.push(' ');
        out.push_str(canonical_svg_attr(k));
        out.push_str("=\"");
        escape_attr(out, v);
        out.push('"');
    }
    out.push('>');
    for child in &el.children {
        match child {
            Node::Text(t) => escape_text(out, t),
            Node::Element(c) => write_svg_node(out, c, false),
        }
    }
    out.push_str("</");
    out.push_str(canonical_svg_tag(&el.tag));
    out.push('>');
}

fn canonical_svg_tag(lower: &str) -> &str {
    match lower {
        "lineargradient" => "linearGradient",
        "radialgradient" => "radialGradient",
        "clippath" => "clipPath",
        other => other,
    }
}

fn canonical_svg_attr(lower: &str) -> &str {
    match lower {
        "viewbox" => "viewBox",
        "preserveaspectratio" => "preserveAspectRatio",
        "gradientunits" => "gradientUnits",
        "gradienttransform" => "gradientTransform",
        "spreadmethod" => "spreadMethod",
        other => other,
    }
}

fn escape_text(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
    }
}

fn escape_attr(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            other => out.push(other),
        }
    }
}

/// Validate a local image path (`brand/<file>` or `assets/<file>`).
pub fn is_safe_local_asset_url(raw: &str) -> Result<(&str, &str), &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty URL");
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("javascript:")
        || lower.starts_with("data:")
        || lower.starts_with("vbscript:")
        || lower.starts_with("http:")
        || lower.starts_with("https:")
        || lower.starts_with("file:")
        || lower.starts_with("//")
        || trimmed.starts_with('/')
    {
        return Err("only local `brand/<file>` or `assets/<file>` paths are allowed (no remote, data:, javascript:, or absolute paths)");
    }
    let Some((prefix, file)) = trimmed.split_once('/') else {
        return Err("asset URL must start with `brand/` or `assets/`");
    };
    if prefix != "brand" && prefix != "assets" {
        return Err("asset URL must start with `brand/` or `assets/`");
    }
    if file.is_empty()
        || file.contains('/')
        || file.contains('\\')
        || file.contains("..")
        || file.contains('\0')
        || file.starts_with('.')
        || !file
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Err("asset file name must be a plain file name with no path traversal");
    }
    let ext_ok = lower.ends_with(".png") || lower.ends_with(".svg");
    if !ext_ok {
        return Err("only `.png` and `.svg` local image assets are supported");
    }
    Ok((prefix, file))
}

struct OpenFrame {
    el: Element,
    is_svg: bool,
    svg_bad: bool,
    start_offset: usize,
}

struct ParsedTag {
    name: String,
    attrs: Vec<(String, String, usize, usize)>,
    self_closing: bool,
    end_pos: usize,
}

struct Parser<'a> {
    src: &'a str,
    pos: usize,
    errors: &'a mut ProblemBag,
    warnings: &'a mut ProblemBag,
    element_count: usize,
    image_count: usize,
    slots: BTreeMap<String, SlotLocation>,
    seen_slots: BTreeSet<String>,
    h1_count: usize,
    last_heading: Option<usize>,
}

impl Parser<'_> {
    fn validate_html_tag(
        &mut self,
        tag: &str,
        attrs: &[(String, String, usize, usize)],
        inside_slot: bool,
        line: usize,
        col: usize,
    ) {
        let Some(extra_allowed) = allowed_element_attrs(tag) else {
            let (code, msg) = match tag {
                "script" => (
                    "script-not-allowed",
                    "`<script>` is never allowed in an Agent Page. Use declarative HTML and CSS only.".to_string(),
                ),
                "form" | "input" | "textarea" | "select" | "button" | "option" | "fieldset" => (
                    "form-not-allowed",
                    format!(
                        "`<{tag}>` is not allowed. Login inputs and buttons come only from `<ap-slot name=\"auth\">` and other host slots."
                    ),
                ),
                "style" => (
                    "style-element-not-allowed",
                    "`<style>` tags are not allowed inside HTML. Put all styles in `page.css`.".to_string(),
                ),
                "iframe" | "object" | "embed" | "frame" => (
                    "embed-not-allowed",
                    format!("`<{tag}>` embeds are not allowed on the login screen."),
                ),
                "base" | "meta" | "link" | "noscript" | "template" | "head" | "html" | "body" => (
                    "element-not-allowed",
                    format!("`<{tag}>` is not allowed in an Agent Page fragment. Start directly with your layout root (e.g. `<main class=\"ap-page\">`)."),
                ),
                _ => (
                    "element-not-allowed",
                    format!("Element `<{tag}>` is not allowed by the reclogin Agent Page guide."),
                ),
            };
            self.errors.push(
                Problem::new(code, msg, line, col).with_param("tag", tag),
            );
            return;
        };

        if inside_slot {
            self.errors.push(Problem::new(
                "content-inside-slot",
                format!(
                    "Element `<{tag}>` cannot be placed inside `<ap-slot>`. Leave `<ap-slot>` empty; reclogin draws the host widget inside it."
                ),
                line,
                col,
            ));
        }

        // Heading tracking (P2 / P6).
        if let Some(level) = heading_level(tag) {
            if level == 1 {
                self.h1_count += 1;
            }
            if let Some(prev) = self.last_heading {
                if level > prev + 1 {
                    self.warnings.push(Problem::new(
                        "heading-order-skipped",
                        format!("Heading `<h{level}>` skips a level after `<h{prev}>`."),
                        line,
                        col,
                    ));
                }
            }
            self.last_heading = Some(level);
        }

        let mut seen_attr = BTreeSet::new();
        for (name, val, aline, acol) in attrs {
            let lower = name.to_ascii_lowercase();
            if !seen_attr.insert(lower.clone()) {
                self.errors.push(Problem::new(
                    "duplicate-attr",
                    format!("Duplicate attribute `{lower}` on `<{tag}>`."),
                    *aline,
                    *acol,
                ));
                continue;
            }
            if lower.starts_with("on") {
                self.errors.push(Problem::new(
                    "event-handler-not-allowed",
                    format!("Event handler attribute `{lower}` is never allowed in an Agent Page."),
                    *aline,
                    *acol,
                ));
                continue;
            }
            if lower.starts_with("hx-")
                || lower.starts_with("data-hx-")
                || lower.starts_with("x-on:")
                || lower.starts_with("x-")
            {
                self.errors.push(Problem::new(
                    "framework-attr-not-allowed",
                    format!("Framework attribute `{lower}` is not allowed in an Agent Page."),
                    *aline,
                    *acol,
                ));
                continue;
            }
            if lower == "style" {
                self.errors.push(Problem::new(
                    "inline-style-not-allowed",
                    "Inline `style=\"...\"` attributes are not allowed. Put all styles in `page.css`.",
                    *aline,
                    *acol,
                ));
                continue;
            }
            if lower == "srcset" {
                self.errors.push(Problem::new(
                    "attr-not-allowed",
                    "`srcset` is not allowed; use `src=\"brand/...\"` or `src=\"assets/...\"`.",
                    *aline,
                    *acol,
                ));
                continue;
            }
            if lower == "ai-disclosure" {
                if Disclosure::parse(val).is_none() {
                    self.errors.push(Problem::new(
                        "invalid-disclosure",
                        "`ai-disclosure` must be `human-only`, `ai-assisted`, or `ai-autonomous`.",
                        *aline,
                        *acol,
                    ));
                }
                continue;
            }
            if !GLOBAL_ATTRS.contains(&lower.as_str())
                && !extra_allowed.contains(&lower.as_str())
            {
                self.errors.push(
                    Problem::new(
                        "attr-not-allowed",
                        format!("Attribute `{lower}` is not allowed on `<{tag}>`."),
                        *aline,
                        *acol,
                    )
                    .with_param("tag", tag)
                    .with_param("attr", lower),
                );
                continue;
            }

            if tag == "img" && lower == "src" {
                if let Err(why) = is_safe_local_asset_url(val) {
                    self.errors.push(Problem::new(
                        "url-not-allowed",
                        format!("Image `src=\"{val}\"` refused: {why}."),
                        *aline,
                        *acol,
                    ));
                }
            }
            if tag == "ap-slot" && lower == "name" {
                let slot_name = val.trim();
                if find_slot(slot_name).is_none() {
                    let valid = SLOTS
                        .iter()
                        .map(|s| s.name)
                        .collect::<Vec<_>>()
                        .join(", ");
                    self.errors.push(
                        Problem::new(
                            "unknown-slot",
                            format!("Unknown `<ap-slot name=\"{slot_name}\">`. Valid slots: {valid}."),
                            *aline,
                            *acol,
                        )
                        .with_param("slot", slot_name),
                    );
                } else if !self.seen_slots.insert(slot_name.to_string()) {
                    self.errors.push(
                        Problem::new(
                            "duplicate-slot",
                            format!("Slot `<ap-slot name=\"{slot_name}\">` may only appear once."),
                            *aline,
                            *acol,
                        )
                        .with_param("slot", slot_name),
                    );
                } else {
                    self.slots.insert(
                        slot_name.to_string(),
                        SlotLocation {
                            line: *aline,
                            column: *acol,
                        },
                    );
                }
            }
        }

        if tag == "ap-slot" && !attrs.iter().any(|(k, ..)| k.eq_ignore_ascii_case("name")) {
            self.errors.push(Problem::new(
                "missing-slot-name",
                "`<ap-slot>` requires a `name` attribute (e.g. `<ap-slot name=\"auth\"></ap-slot>`).",
                line,
                col,
            ));
        }

        if tag == "img" {
            self.image_count += 1;
            if self.image_count > MAX_IMAGES {
                self.errors.push(Problem::new(
                    "too-many-images",
                    format!("Page has more than {MAX_IMAGES} `<img>` elements."),
                    line,
                    col,
                ));
            }
            if !attrs.iter().any(|(k, ..)| k.eq_ignore_ascii_case("alt")) {
                self.warnings.push(Problem::new(
                    "img-missing-alt",
                    "`<img>` is missing an `alt` attribute (use `alt=\"\"` for decorative images) — WCAG P2.",
                    line,
                    col,
                ));
            }
        }
    }

    fn validate_svg_tag(
        &mut self,
        tag: &str,
        attrs: &[(String, String, usize, usize)],
        line: usize,
        col: usize,
    ) -> bool {
        let mut ok = true;
        if !ALLOWED_SVG_ELEMENTS.contains(&tag) {
            let code = match tag {
                "script" => "svg-script-not-allowed",
                "foreignobject" => "svg-foreign-object-not-allowed",
                "animate" | "animatetransform" | "animatemotion" | "set" => {
                    "svg-animation-not-allowed"
                }
                _ => "svg-element-not-allowed",
            };
            self.errors.push(
                Problem::new(
                    code,
                    format!("SVG element `<{tag}>` is not allowed in an Agent Page."),
                    line,
                    col,
                )
                .with_param("tag", tag),
            );
            ok = false;
        }
        for (name, val, aline, acol) in attrs {
            let lower = name.to_ascii_lowercase();
            if lower.starts_with("on") {
                self.errors.push(Problem::new(
                    "svg-event-handler-not-allowed",
                    format!("SVG event handler `{lower}` is never allowed."),
                    *aline,
                    *acol,
                ));
                ok = false;
                continue;
            }
            if lower == "href" || lower == "xlink:href" {
                let vtrim = val.trim();
                let vlow = vtrim.to_ascii_lowercase();
                if vlow.starts_with("javascript:")
                    || vlow.starts_with("data:")
                    || vlow.starts_with("http:")
                    || vlow.starts_with("https:")
                    || vlow.starts_with("//")
                {
                    self.errors.push(Problem::new(
                        "svg-external-ref-not-allowed",
                        format!("SVG `{lower}` URL `{val}` is not allowed."),
                        *aline,
                        *acol,
                    ));
                } else {
                    self.errors.push(Problem::new(
                        "svg-attr-not-allowed",
                        format!("SVG attribute `{lower}` is not allowed."),
                        *aline,
                        *acol,
                    ));
                }
                ok = false;
                continue;
            }
            if !ALLOWED_SVG_ATTRS.contains(&lower.as_str()) {
                self.errors.push(Problem::new(
                    "svg-attr-not-allowed",
                    format!("SVG attribute `{lower}` is not allowed on `<{tag}>`."),
                    *aline,
                    *acol,
                ));
                ok = false;
                continue;
            }
            let vlow = val.to_ascii_lowercase();
            if vlow.contains("javascript:") || (vlow.contains("url(") && !vlow.contains("url(#")) {
                self.errors.push(Problem::new(
                    "svg-url-not-allowed",
                    format!("SVG attribute `{lower}` may only reference local `#id` fragments, not `{val}`."),
                    *aline,
                    *acol,
                ));
                ok = false;
            }
        }
        ok
    }

    fn read_end_tag(&mut self, start: usize) -> (String, usize) {
        let mut p = start + 2;
        let bytes = self.src.as_bytes();
        while p < bytes.len() && bytes[p].is_ascii_whitespace() {
            p += 1;
        }
        let name_start = p;
        while p < bytes.len()
            && !bytes[p].is_ascii_whitespace()
            && bytes[p] != b'>'
            && bytes[p] != b'/'
        {
            p += 1;
        }
        let name = self.src[name_start..p].to_string();
        while p < bytes.len() && bytes[p] != b'>' {
            p += 1;
        }
        if p >= bytes.len() {
            let (line, col) = line_col(self.src, start);
            self.errors.push(Problem::new(
                "unclosed-tag",
                "Closing tag is missing `>`.",
                line,
                col,
            ));
            return (name, bytes.len());
        }
        (name, p + 1)
    }

    fn read_start_tag(&mut self, start: usize) -> Option<ParsedTag> {
        let bytes = self.src.as_bytes();
        let mut p = start + 1;
        let name_start = p;
        while p < bytes.len()
            && (bytes[p].is_ascii_alphanumeric() || matches!(bytes[p], b'-' | b'_' | b':'))
        {
            p += 1;
        }
        if p == name_start {
            let (line, col) = line_col(self.src, start);
            self.errors.push(Problem::new(
                "malformed-tag",
                "Expected an element name after `<` (escape literal `<` as `&lt;`).",
                line,
                col,
            ));
            return None;
        }
        let name = self.src[name_start..p].to_string();
        let mut attrs = Vec::new();
        let mut self_closing = false;

        loop {
            while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                p += 1;
            }
            if p >= bytes.len() {
                let (line, col) = line_col(self.src, start);
                self.errors.push(Problem::new(
                    "unclosed-tag",
                    format!("Start tag `<{name}` is missing `>`."),
                    line,
                    col,
                ));
                return Some(ParsedTag {
                    name,
                    attrs,
                    self_closing: true,
                    end_pos: bytes.len(),
                });
            }
            if bytes[p] == b'>' {
                p += 1;
                break;
            }
            if bytes[p] == b'/' {
                p += 1;
                while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                    p += 1;
                }
                if p < bytes.len() && bytes[p] == b'>' {
                    self_closing = true;
                    p += 1;
                    break;
                }
                // Stranded `/` inside a tag (e.g. `<a/onclick=...>` — parser-confusion H10).
                let (line, col) = line_col(self.src, p - 1);
                self.errors.push(Problem::new(
                    "malformed-tag",
                    "Unexpected `/` inside start tag; separate attributes with spaces.",
                    line,
                    col,
                ));
                continue;
            }
            let attr_start = p;
            let (aline, acol) = line_col(self.src, attr_start);
            while p < bytes.len()
                && !bytes[p].is_ascii_whitespace()
                && !matches!(bytes[p], b'=' | b'>' | b'/')
            {
                p += 1;
            }
            if p == attr_start {
                p += 1;
                continue;
            }
            let attr_name = self.src[attr_start..p].to_string();
            while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                p += 1;
            }
            let attr_val = if p < bytes.len() && bytes[p] == b'=' {
                p += 1;
                while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                    p += 1;
                }
                if p < bytes.len() && (bytes[p] == b'"' || bytes[p] == b'\'') {
                    let quote = bytes[p];
                    p += 1;
                    let vstart = p;
                    while p < bytes.len() && bytes[p] != quote {
                        p += 1;
                    }
                    let val = decode_entities(&self.src[vstart..p]);
                    if p < bytes.len() {
                        p += 1;
                    } else {
                        self.errors.push(Problem::new(
                            "unclosed-attr-quote",
                            format!("Attribute `{attr_name}` is missing its closing quote."),
                            aline,
                            acol,
                        ));
                    }
                    val
                } else {
                    let vstart = p;
                    while p < bytes.len()
                        && !bytes[p].is_ascii_whitespace()
                        && bytes[p] != b'>'
                    {
                        p += 1;
                    }
                    decode_entities(&self.src[vstart..p])
                }
            } else {
                String::new()
            };
            attrs.push((attr_name, attr_val, aline, acol));
        }

        Some(ParsedTag {
            name,
            attrs,
            self_closing,
            end_pos: p,
        })
    }
}

fn heading_level(tag: &str) -> Option<usize> {
    match tag {
        "h1" => Some(1),
        "h2" => Some(2),
        "h3" => Some(3),
        "h4" => Some(4),
        "h5" => Some(5),
        "h6" => Some(6),
        _ => None,
    }
}

fn decode_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';').filter(|i| *i <= 12) {
            let ent = &after[..semi];
            let decoded = match ent {
                "amp" => Some("&".to_string()),
                "lt" => Some("<".to_string()),
                "gt" => Some(">".to_string()),
                "quot" => Some("\"".to_string()),
                "apos" | "#39" => Some("'".to_string()),
                "nbsp" => Some("\u{00a0}".to_string()),
                "middot" => Some("·".to_string()),
                "mdash" => Some("—".to_string()),
                "ndash" => Some("–".to_string()),
                "hellip" => Some("…".to_string()),
                "copy" => Some("©".to_string()),
                s if s.starts_with("#x") || s.starts_with("#X") => u32::from_str_radix(&s[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string()),
                s if s.starts_with('#') => s[1..]
                    .parse::<u32>()
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string()),
                _ => None,
            };
            if let Some(d) = decoded {
                out.push_str(&d);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}
