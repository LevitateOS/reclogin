//! Pure-Rust, line/column-tracking CSS parser, allowlist validator, static
//! H16/P2 checker, and cascade + custom-property resolver for Agent Page 0.1.

use std::collections::BTreeMap;

use super::diagnostics::{line_col, Problem, ProblemBag};
use super::html::{is_safe_local_asset_url, Element, HtmlDoc, Node};
use super::spec::{is_allowed_css_property, MAX_CSS_BYTES};

#[derive(Debug, Clone)]
pub struct Stylesheet {
    pub rules: Vec<Rule>,
}

#[derive(Debug, Clone)]
pub struct Rule {
    pub selectors: Vec<Selector>,
    pub declarations: Vec<Declaration>,
    pub media: Option<MediaQuery>,
    pub order: usize,
}

#[derive(Debug, Clone)]
pub struct Declaration {
    pub name: String,
    pub value: String,
    pub line: usize,
    pub column: usize,
}

#[derive(Debug, Clone)]
pub struct MediaQuery {
    pub conditions: Vec<MediaCondition>,
}

#[derive(Debug, Clone)]
pub enum MediaCondition {
    MinWidth(f32),
    MaxWidth(f32),
    MinHeight(f32),
    MaxHeight(f32),
    MinAspectRatio(f32),
    MaxAspectRatio(f32),
}

impl MediaQuery {
    pub fn matches(&self, w: f32, h: f32) -> bool {
        let ar = if h > 0.0 { w / h } else { 1.0 };
        self.conditions.iter().all(|cond| match *cond {
            MediaCondition::MinWidth(v) => w >= v,
            MediaCondition::MaxWidth(v) => w <= v,
            MediaCondition::MinHeight(v) => h >= v,
            MediaCondition::MaxHeight(v) => h <= v,
            MediaCondition::MinAspectRatio(v) => ar + 1e-4 >= v,
            MediaCondition::MaxAspectRatio(v) => ar - 1e-4 <= v,
        })
    }
}

#[derive(Debug, Clone)]
pub struct Selector {
    /// From left to right: `(combinator_before, compound)`.
    pub parts: Vec<(Option<Combinator>, CompoundSelector)>,
    pub specificity: (u32, u32, u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Combinator {
    Descendant,
    Child,
}

#[derive(Debug, Clone, Default)]
pub struct CompoundSelector {
    pub tag: Option<String>,
    pub universal: bool,
    pub root: bool,
    pub id: Option<String>,
    pub classes: Vec<String>,
    pub attrs: Vec<AttrMatcher>,
}

#[derive(Debug, Clone)]
pub struct AttrMatcher {
    pub name: String,
    pub op: AttrOp,
    pub value: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttrOp {
    Exists,
    Equals,
    ContainsWord,
    Prefix,
}

/// An RGBA color (0..=255 straight alpha).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const TRANSPARENT: Rgba = Rgba {
        r: 0,
        g: 0,
        b: 0,
        a: 0,
    };

    pub fn rgb(r: u8, g: u8, b: u8) -> Rgba {
        Rgba { r, g, b, a: 255 }
    }

    pub fn to_rgb(self) -> crate::brand::Rgb {
        crate::brand::Rgb(self.r, self.g, self.b)
    }

    pub fn relative_luminance(self) -> f32 {
        fn lin(c: u8) -> f32 {
            let s = f32::from(c) / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * lin(self.r) + 0.7152 * lin(self.g) + 0.0722 * lin(self.b)
    }

    pub fn contrast_ratio(self, other: Rgba) -> f32 {
        let l1 = self.relative_luminance();
        let l2 = other.relative_luminance();
        let (hi, lo) = if l1 > l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }
}

/// Parse and validate CSS source against Standard 0.1 rules.
pub fn parse_and_validate(
    source: &str,
    errors: &mut ProblemBag,
    warnings: &mut ProblemBag,
) -> Option<Stylesheet> {
    if source.len() > MAX_CSS_BYTES {
        errors.push(
            Problem::new(
                "css-too-large",
                format!(
                    "CSS is {} bytes; the maximum allowed is {MAX_CSS_BYTES} bytes.",
                    source.len()
                ),
                0,
                0,
            )
            .with_param("bytes", source.len())
            .with_param("max", MAX_CSS_BYTES),
        );
    }

    let stripped = strip_comments_preserving_newlines(source);
    let mut rules = Vec::new();
    let mut order = 0usize;
    parse_block(
        source,
        &stripped,
        0,
        stripped.len(),
        None,
        &mut rules,
        &mut order,
        errors,
        warnings,
    );

    if !errors.is_empty() {
        return None;
    }
    Some(Stylesheet { rules })
}

/// Run static H16 (protected slot visibility/contrast) and P2 (text contrast)
/// checks on a parsed HTML + CSS pair.
pub fn check_static_rules(
    doc: &HtmlDoc,
    sheet: &Stylesheet,
    errors: &mut ProblemBag,
    warnings: &mut ProblemBag,
) {
    let viewports = [(1920.0, 1080.0), (1280.0, 800.0)];
    for (w, h) in viewports {
        for node in &doc.roots {
            if let Node::Element(el) = node {
                check_node_static(el, &[], sheet, w, h, true, errors, warnings);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn check_node_static(
    el: &Element,
    ancestors: &[&Element],
    sheet: &Stylesheet,
    vw: f32,
    vh: f32,
    report_warnings: bool,
    errors: &mut ProblemBag,
    warnings: &mut ProblemBag,
) {
    let mut chain = ancestors.to_vec();
    chain.push(el);
    let style = resolve_style(&chain, sheet, vw, vh, &BTreeMap::new(), None);
    let is_slot = el.tag == "ap-slot";
    let contains_slot = has_descendant_slot(el);

    if is_slot || contains_slot {
        let what = if is_slot {
            format!(
                "Protected slot `<ap-slot name=\"{}\">`",
                el.attr("name").unwrap_or("?")
            )
        } else {
            format!("Ancestor `<{}>` of a protected `<ap-slot>`", el.tag)
        };
        if style.display.as_deref() == Some("none") {
            errors.push(Problem::new(
                "slot-hidden",
                format!("{what} cannot have `display: none`."),
                el.line,
                el.column,
            ));
        }
        if style.visibility.as_deref() == Some("hidden") {
            errors.push(Problem::new(
                "slot-hidden",
                format!("{what} cannot have `visibility: hidden`."),
                el.line,
                el.column,
            ));
        }
        if let Some(op) = style.opacity {
            if op < 0.85 {
                errors.push(Problem::new(
                    "slot-faded",
                    format!("{what} has `opacity: {op}`; protected slots must have opacity >= 0.85."),
                    el.line,
                    el.column,
                ));
            }
        }
        if style.pointer_events.as_deref() == Some("none") {
            errors.push(Problem::new(
                "slot-disabled",
                format!("{what} cannot have `pointer-events: none`."),
                el.line,
                el.column,
            ));
        }
    }

    if is_slot {
        if let Some(fs) = style.font_size {
            if fs < 10.0 {
                errors.push(Problem::new(
                    "slot-text-too-small",
                    format!(
                        "Protected slot `<ap-slot name=\"{}\">` has `font-size: {fs}px`; minimum is 10px.",
                        el.attr("name").unwrap_or("?")
                    ),
                    el.line,
                    el.column,
                ));
            }
        }
        // Check explicit slot text vs background contrast when both are known (H16).
        let fg = style
            .vars
            .get("--reclogin-text")
            .and_then(|v| parse_color(v))
            .or(style.color);
        let bg = style
            .vars
            .get("--reclogin-surface")
            .and_then(|v| parse_color(v))
            .or(style.background_color)
            .filter(|c| c.a >= 200);
        if let (Some(fg), Some(bg)) = (fg, bg) {
            if fg.a >= 200 && fg.contrast_ratio(bg) < 3.0 {
                errors.push(Problem::new(
                    "slot-low-contrast",
                    format!(
                        "Protected slot `<ap-slot name=\"{}\">` has contrast {:.2}:1 between text and background (minimum 3.0:1).",
                        el.attr("name").unwrap_or("?"),
                        fg.contrast_ratio(bg)
                    ),
                    el.line,
                    el.column,
                ));
            }
        }
    } else if report_warnings && (vw - 1920.0).abs() < 1.0 {
        let has_text = el
            .children
            .iter()
            .any(|c| matches!(c, Node::Text(t) if !t.trim().is_empty()));
        if has_text {
            if let (Some(fg), Some(bg)) = (style.color, style.background_color) {
                if fg.a >= 200 && bg.a >= 200 {
                    let ratio = fg.contrast_ratio(bg);
                    if ratio < 4.5 {
                        warnings.push(Problem::new(
                            "low-contrast",
                            format!(
                                "`<{}>` text contrast is {ratio:.2}:1 (WCAG P2 recommends at least 4.5:1).",
                                el.tag
                            ),
                            el.line,
                            el.column,
                        ));
                    }
                }
            }
        }
    }

    for child in &el.children {
        if let Node::Element(c) = child {
            if c.tag != "svg" {
                check_node_static(
                    c,
                    &chain,
                    sheet,
                    vw,
                    vh,
                    report_warnings,
                    errors,
                    warnings,
                );
            }
        }
    }
}

fn has_descendant_slot(el: &Element) -> bool {
    el.children.iter().any(|c| match c {
        Node::Element(child) => child.tag == "ap-slot" || has_descendant_slot(child),
        Node::Text(_) => false,
    })
}

/// Replace `/* ... */` comments with spaces while preserving `\n` so byte
/// offsets and line/column numbers stay identical to `orig`.
fn strip_comments_preserving_newlines(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            out.push(' ');
            out.push(' ');
            i += 2;
            while i < bytes.len() {
                if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    out.push(' ');
                    out.push(' ');
                    i += 2;
                    break;
                }
                if bytes[i] == b'\n' {
                    out.push('\n');
                } else {
                    out.push(' ');
                }
                i += 1;
            }
            continue;
        }
        let ch = src[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn parse_block(
    orig: &str,
    src: &str,
    start: usize,
    end: usize,
    media: Option<&MediaQuery>,
    rules: &mut Vec<Rule>,
    order: &mut usize,
    errors: &mut ProblemBag,
    warnings: &mut ProblemBag,
) {
    let bytes = src.as_bytes();
    let mut p = start;
    while p < end {
        while p < end && bytes[p].is_ascii_whitespace() {
            p += 1;
        }
        if p >= end {
            break;
        }
        if bytes[p] == b'@' {
            let at_start = p;
            let (line, col) = line_col(orig, at_start);
            let mut name_end = p + 1;
            while name_end < end
                && (bytes[name_end].is_ascii_alphanumeric() || bytes[name_end] == b'-')
            {
                name_end += 1;
            }
            let at_name = src[p + 1..name_end].to_ascii_lowercase();
            let rest_start = name_end;
            // Find either `;` (statement at-rule) or `{` (block at-rule).
            let mut q = rest_start;
            while q < end && bytes[q] != b';' && bytes[q] != b'{' {
                q += 1;
            }
            if q >= end {
                errors.push(Problem::new(
                    "malformed-at-rule",
                    format!("At-rule `@{at_name}` is incomplete."),
                    line,
                    col,
                ));
                break;
            }
            if bytes[q] == b';' {
                let code = if at_name == "import" {
                    "css-import-not-allowed"
                } else {
                    "at-rule-not-allowed"
                };
                errors.push(Problem::new(
                    code,
                    format!("`@{at_name}` is not allowed in an Agent Page stylesheet."),
                    line,
                    col,
                ));
                p = q + 1;
                continue;
            }
            let header = src[rest_start..q].trim();
            let Some(close) = find_matching_brace(src, q, end) else {
                errors.push(Problem::new(
                    "unclosed-block",
                    format!("At-rule `@{at_name}` is missing its closing `}}`."),
                    line,
                    col,
                ));
                break;
            };
            if at_name == "media" {
                match parse_media_query(header) {
                    Ok(mq) => {
                        let combined = match media {
                            Some(parent) => {
                                let mut c = parent.conditions.clone();
                                c.extend(mq.conditions);
                                MediaQuery { conditions: c }
                            }
                            None => mq,
                        };
                        parse_block(
                            orig,
                            src,
                            q + 1,
                            close,
                            Some(&combined),
                            rules,
                            order,
                            errors,
                            warnings,
                        );
                    }
                    Err(msg) => errors.push(Problem::new("unsupported-media-query", msg, line, col)),
                }
            } else if at_name == "font-face" {
                errors.push(Problem::new(
                    "css-font-face-not-allowed",
                    "`@font-face` is not allowed in `page.css`; use the installed OS brand fonts (serif, serif-display, sans, monospace).",
                    line,
                    col,
                ));
            } else if at_name == "keyframes" {
                warnings.push(Problem::new(
                    "css-keyframes-ignored",
                    "`@keyframes` animations are not played on the static KMS login screen and will be ignored.",
                    line,
                    col,
                ));
            } else {
                errors.push(Problem::new(
                    "at-rule-not-allowed",
                    format!("`@{at_name}` is not allowed in an Agent Page stylesheet."),
                    line,
                    col,
                ));
            }
            p = close + 1;
            continue;
        }

        // Regular style rule: `selector { declarations }`
        let sel_start = p;
        let Some(open) = find_next_char(src, p, end, b'{') else {
            let tail = src[p..end].trim();
            if !tail.is_empty() {
                let (line, col) = line_col(orig, p);
                errors.push(Problem::new(
                    "malformed-css-rule",
                    "Expected `{` to open a CSS rule.",
                    line,
                    col,
                ));
            }
            break;
        };
        let Some(close) = find_matching_brace(src, open, end) else {
            let (line, col) = line_col(orig, open);
            errors.push(Problem::new(
                "unclosed-block",
                "CSS rule is missing its closing `}`.",
                line,
                col,
            ));
            break;
        };
        let sel_text = src[sel_start..open].trim();
        let (sline, scol) = line_col(orig, sel_start);
        let selectors = parse_selector_list(sel_text, sline, scol, errors);
        let declarations = parse_declarations(orig, src, open + 1, close, errors, warnings);
        if !selectors.is_empty() {
            rules.push(Rule {
                selectors,
                declarations,
                media: media.cloned(),
                order: *order,
            });
            *order += 1;
        }
        p = close + 1;
    }
}

fn find_next_char(src: &str, start: usize, end: usize, ch: u8) -> Option<usize> {
    let bytes = src.as_bytes();
    let mut quote = 0u8;
    for i in start..end {
        let b = bytes[i];
        if quote != 0 {
            if b == quote && (i == start || bytes[i - 1] != b'\\') {
                quote = 0;
            }
            continue;
        }
        if b == b'"' || b == b'\'' {
            quote = b;
        } else if b == ch {
            return Some(i);
        }
    }
    None
}

fn find_matching_brace(src: &str, open: usize, end: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    let mut depth = 0usize;
    let mut quote = 0u8;
    for i in open..end {
        let b = bytes[i];
        if quote != 0 {
            if b == quote && (i == open || bytes[i - 1] != b'\\') {
                quote = 0;
            }
            continue;
        }
        match b {
            b'"' | b'\'' => quote = b,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn parse_declarations(
    orig: &str,
    src: &str,
    start: usize,
    end: usize,
    errors: &mut ProblemBag,
    warnings: &mut ProblemBag,
) -> Vec<Declaration> {
    let mut decls = Vec::new();
    let bytes = src.as_bytes();
    let mut p = start;
    while p < end {
        while p < end && bytes[p].is_ascii_whitespace() {
            p += 1;
        }
        if p >= end {
            break;
        }
        let d_start = p;
        let mut semi = p;
        let mut quote = 0u8;
        let mut paren = 0usize;
        while semi < end {
            let b = bytes[semi];
            if quote != 0 {
                if b == quote && (semi == d_start || bytes[semi - 1] != b'\\') {
                    quote = 0;
                }
            } else {
                match b {
                    b'"' | b'\'' => quote = b,
                    b'(' => paren += 1,
                    b')' => paren = paren.saturating_sub(1),
                    b';' if paren == 0 => break,
                    _ => {}
                }
            }
            semi += 1;
        }
        let chunk = src[d_start..semi].trim();
        p = if semi < end { semi + 1 } else { end };
        if chunk.is_empty() {
            continue;
        }
        let (line, col) = line_col(orig, d_start);
        let Some((raw_name, raw_val)) = chunk.split_once(':') else {
            errors.push(Problem::new(
                "malformed-declaration",
                format!("CSS declaration `{chunk}` is missing `:`. Use `property: value;`."),
                line,
                col,
            ));
            continue;
        };
        let name = raw_name.trim().to_ascii_lowercase();
        let value = raw_val
            .trim()
            .trim_end_matches("!important")
            .trim()
            .to_string();
        if raw_val.trim().ends_with("!important") {
            warnings.push(Problem::new(
                "important-ignored",
                format!("`!important` on `{name}` is stripped; use selector specificity instead."),
                line,
                col,
            ));
        }

        if name == "content" {
            errors.push(Problem::new(
                "css-content-not-allowed",
                "`content` is not allowed in Agent Pages (Standard H19). Put all visible text in the HTML.",
                line,
                col,
            ));
            continue;
        }
        if !is_allowed_css_property(&name) {
            errors.push(
                Problem::new(
                    "css-property-not-allowed",
                    format!("CSS property `{name}` is not supported by the reclogin Agent Page guide."),
                    line,
                    col,
                )
                .with_param("property", name),
            );
            continue;
        }
        if name == "position" && value.eq_ignore_ascii_case("fixed") {
            errors.push(Problem::new(
                "position-fixed-not-allowed",
                "`position: fixed` is not allowed (Standard H15). Use `position: absolute` inside `.ap-page`, Flexbox, or CSS Grid.",
                line,
                col,
            ));
            continue;
        }
        if !validate_css_value(&name, &value, line, col, errors) {
            continue;
        }
        decls.push(Declaration {
            name,
            value,
            line,
            column: col,
        });
    }
    decls
}

fn validate_css_value(
    prop: &str,
    value: &str,
    line: usize,
    col: usize,
    errors: &mut ProblemBag,
) -> bool {
    let lower = value.to_ascii_lowercase();
    if lower.contains("javascript:") || lower.contains("vbscript:") || lower.contains("expression(")
    {
        errors.push(Problem::new(
            "unsafe-css-value",
            format!("Unsafe CSS value `{value}` on `{prop}`."),
            line,
            col,
        ));
        return false;
    }
    if lower.contains("image-set(") {
        errors.push(Problem::new(
            "css-image-set-not-allowed",
            "`image-set()` is not allowed (Standard H13). Use `url(\"brand/...\")` or `url(\"assets/...\")`.",
            line,
            col,
        ));
        return false;
    }
    // Validate every url(...) call.
    let mut rest = value;
    while let Some(idx) = find_ascii_ci(rest, "url(") {
        let after = &rest[idx + 4..];
        let Some(close) = after.find(')') else {
            errors.push(Problem::new(
                "malformed-url",
                format!("Unclosed `url(` on `{prop}`."),
                line,
                col,
            ));
            return false;
        };
        let raw_url = after[..close]
            .trim()
            .trim_matches(|c| c == '"' || c == '\'');
        if let Err(why) = is_safe_local_asset_url(raw_url) {
            errors.push(Problem::new(
                "css-url-not-allowed",
                format!("CSS `url(\"{raw_url}\")` on `{prop}` refused: {why}."),
                line,
                col,
            ));
            return false;
        }
        rest = &after[close + 1..];
    }
    true
}

fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.to_ascii_lowercase();
    h.find(needle)
}

fn parse_media_query(header: &str) -> Result<MediaQuery, String> {
    let mut conditions = Vec::new();
    for part in header.split("and") {
        let trimmed = part.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("screen") || trimmed.eq_ignore_ascii_case("all") {
            continue;
        }
        let inner = trimmed
            .strip_prefix('(')
            .and_then(|s| s.strip_suffix(')'))
            .ok_or_else(|| format!("Unsupported `@media` condition `{trimmed}`."))?;
        let Some((feature, raw_val)) = inner.split_once(':') else {
            return Err(format!("Unsupported `@media` condition `{trimmed}`."));
        };
        let f = feature.trim().to_ascii_lowercase();
        let v = raw_val.trim();
        match f.as_str() {
            "min-width" => conditions.push(MediaCondition::MinWidth(
                parse_px_plain(v).ok_or_else(|| format!("Invalid min-width `{v}`."))?,
            )),
            "max-width" => conditions.push(MediaCondition::MaxWidth(
                parse_px_plain(v).ok_or_else(|| format!("Invalid max-width `{v}`."))?,
            )),
            "min-height" => conditions.push(MediaCondition::MinHeight(
                parse_px_plain(v).ok_or_else(|| format!("Invalid min-height `{v}`."))?,
            )),
            "max-height" => conditions.push(MediaCondition::MaxHeight(
                parse_px_plain(v).ok_or_else(|| format!("Invalid max-height `{v}`."))?,
            )),
            "min-aspect-ratio" => conditions.push(MediaCondition::MinAspectRatio(
                parse_ratio(v).ok_or_else(|| format!("Invalid min-aspect-ratio `{v}`."))?,
            )),
            "max-aspect-ratio" => conditions.push(MediaCondition::MaxAspectRatio(
                parse_ratio(v).ok_or_else(|| format!("Invalid max-aspect-ratio `{v}`."))?,
            )),
            other => {
                return Err(format!(
                    "Unsupported `@media` feature `{other}`. Allowed: min-width, max-width, min-height, max-height, min-aspect-ratio, max-aspect-ratio."
                ))
            }
        }
    }
    Ok(MediaQuery { conditions })
}

fn parse_px_plain(s: &str) -> Option<f32> {
    let s = s.trim();
    if let Some(n) = s.strip_suffix("px") {
        n.trim().parse::<f32>().ok()
    } else if s == "0" {
        Some(0.0)
    } else {
        None
    }
}

fn parse_ratio(s: &str) -> Option<f32> {
    if let Some((a, b)) = s.split_once('/') {
        let num = a.trim().parse::<f32>().ok()?;
        let den = b.trim().parse::<f32>().ok()?;
        (den > 0.0).then_some(num / den)
    } else {
        s.trim().parse::<f32>().ok()
    }
}

fn parse_selector_list(
    text: &str,
    line: usize,
    col: usize,
    errors: &mut ProblemBag,
) -> Vec<Selector> {
    let mut out = Vec::new();
    for part in split_top_level(text, ',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        match parse_selector(trimmed) {
            Some(sel) => out.push(sel),
            None => errors.push(Problem::new(
                "unsupported-selector",
                format!("Unsupported CSS selector `{trimmed}`. Use tag, `.class`, `#id`, `[attr=\"val\"]`, `:root`, `*`, descendant (` `), or child (`>`)."),
                line,
                col,
            )),
        }
    }
    out
}

fn split_top_level(s: &str, sep: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut bracket = 0usize;
    let mut start = 0usize;
    let mut quote = 0u8;
    let bytes = s.as_bytes();
    for (i, ch) in s.char_indices() {
        let b = bytes[i];
        if quote != 0 {
            if b == quote {
                quote = 0;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = b,
            '[' => bracket += 1,
            ']' => bracket = bracket.saturating_sub(1),
            c if c == sep && bracket == 0 => {
                parts.push(&s[start..i]);
                start = i + ch.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts
}

fn parse_selector(text: &str) -> Option<Selector> {
    // Reject pseudo-elements (`::before`) and unsupported combinators (`+`, `~`).
    if text.contains("::") {
        return None;
    }
    let mut tokens: Vec<(Option<Combinator>, String)> = Vec::new();
    let mut cur = String::new();
    let mut pending = None;
    let mut bracket = 0usize;
    let mut quote = 0u8;
    for ch in text.chars() {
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
            '[' => {
                bracket += 1;
                cur.push(ch);
            }
            ']' => {
                bracket = bracket.saturating_sub(1);
                cur.push(ch);
            }
            '>' if bracket == 0 => {
                if !cur.trim().is_empty() {
                    tokens.push((pending, cur.trim().to_string()));
                    cur.clear();
                }
                pending = Some(Combinator::Child);
            }
            '+' | '~' if bracket == 0 => return None,
            c if c.is_ascii_whitespace() && bracket == 0 => {
                if !cur.trim().is_empty() {
                    tokens.push((pending, cur.trim().to_string()));
                    cur.clear();
                    pending = Some(Combinator::Descendant);
                }
            }
            _ => cur.push(ch),
        }
    }
    if !cur.trim().is_empty() {
        tokens.push((pending, cur.trim().to_string()));
    }
    if tokens.is_empty() {
        return None;
    }

    let mut parts = Vec::new();
    let (mut ids, mut classes, mut tags) = (0u32, 0u32, 0u32);
    for (comb, raw) in tokens {
        let comp = parse_compound(&raw)?;
        if comp.id.is_some() {
            ids += 1;
        }
        classes += comp.classes.len() as u32 + comp.attrs.len() as u32 + u32::from(comp.root);
        if comp.tag.is_some() {
            tags += 1;
        }
        parts.push((comb, comp));
    }
    Some(Selector {
        parts,
        specificity: (ids, classes, tags),
    })
}

fn parse_compound(text: &str) -> Option<CompoundSelector> {
    let mut comp = CompoundSelector::default();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'*' => {
                comp.universal = true;
                i += 1;
            }
            b'.' => {
                i += 1;
                let s = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_'))
                {
                    i += 1;
                }
                if i == s {
                    return None;
                }
                comp.classes.push(text[s..i].to_string());
            }
            b'#' => {
                i += 1;
                let s = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_'))
                {
                    i += 1;
                }
                if i == s {
                    return None;
                }
                comp.id = Some(text[s..i].to_string());
            }
            b'[' => {
                let close = text[i..].find(']')? + i;
                let inner = text[i + 1..close].trim();
                comp.attrs.push(parse_attr_matcher(inner)?);
                i = close + 1;
            }
            b':' => {
                i += 1;
                let s = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_'))
                {
                    i += 1;
                }
                let pseudo = text[s..i].to_ascii_lowercase();
                if pseudo == "root" {
                    comp.root = true;
                } else {
                    return None;
                }
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let s = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_'))
                {
                    i += 1;
                }
                comp.tag = Some(text[s..i].to_ascii_lowercase());
            }
            _ => return None,
        }
    }
    Some(comp)
}

fn parse_attr_matcher(inner: &str) -> Option<AttrMatcher> {
    if let Some((name, val)) = inner.split_once("~=") {
        return Some(AttrMatcher {
            name: name.trim().to_ascii_lowercase(),
            op: AttrOp::ContainsWord,
            value: Some(unquote(val.trim())),
        });
    }
    if let Some((name, val)) = inner.split_once("^=") {
        return Some(AttrMatcher {
            name: name.trim().to_ascii_lowercase(),
            op: AttrOp::Prefix,
            value: Some(unquote(val.trim())),
        });
    }
    if let Some((name, val)) = inner.split_once('=') {
        return Some(AttrMatcher {
            name: name.trim().to_ascii_lowercase(),
            op: AttrOp::Equals,
            value: Some(unquote(val.trim())),
        });
    }
    if inner.is_empty() {
        return None;
    }
    Some(AttrMatcher {
        name: inner.to_ascii_lowercase(),
        op: AttrOp::Exists,
        value: None,
    })
}

fn unquote(s: &str) -> String {
    if ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
        && s.len() >= 2
    {
        return s[1..s.len() - 1].to_string();
    }
    s.to_string()
}

pub fn matches_selector(
    sel: &Selector,
    chain: &[&Element],
    state_attrs: &BTreeMap<String, String>,
) -> bool {
    let Some(last_idx) = chain.len().checked_sub(1) else {
        return false;
    };
    let Some(part_idx) = sel.parts.len().checked_sub(1) else {
        return false;
    };
    matches_part(sel, part_idx, chain, last_idx, state_attrs)
}

fn matches_part(
    sel: &Selector,
    part_idx: usize,
    chain: &[&Element],
    el_idx: usize,
    state_attrs: &BTreeMap<String, String>,
) -> bool {
    let (comb, comp) = &sel.parts[part_idx];
    let is_root = el_idx == 0;
    if !matches_compound(comp, chain[el_idx], is_root, state_attrs) {
        return false;
    }
    if part_idx == 0 {
        return true;
    }
    match comb {
        Some(Combinator::Child) => {
            if el_idx == 0 {
                return false;
            }
            matches_part(sel, part_idx - 1, chain, el_idx - 1, state_attrs)
        }
        Some(Combinator::Descendant) | None => {
            for ancestor_idx in (0..el_idx).rev() {
                if matches_part(sel, part_idx - 1, chain, ancestor_idx, state_attrs) {
                    return true;
                }
            }
            false
        }
    }
}

fn matches_compound(
    comp: &CompoundSelector,
    el: &Element,
    is_root: bool,
    state_attrs: &BTreeMap<String, String>,
) -> bool {
    if comp.root && !is_root {
        return false;
    }
    if let Some(tag) = &comp.tag {
        if &el.tag != tag {
            return false;
        }
    }
    if let Some(id) = &comp.id {
        if el.id() != Some(id.as_str()) {
            return false;
        }
    }
    for cls in &comp.classes {
        if !el.has_class(cls) {
            return false;
        }
    }
    for matcher in &comp.attrs {
        let val = el
            .attr(&matcher.name)
            .or_else(|| if is_root { state_attrs.get(&matcher.name).map(String::as_str) } else { None });
        let Some(val) = val else {
            return false;
        };
        match matcher.op {
            AttrOp::Exists => {}
            AttrOp::Equals => {
                if Some(val) != matcher.value.as_deref() {
                    return false;
                }
            }
            AttrOp::ContainsWord => {
                if !matcher
                    .value
                    .as_deref()
                    .is_some_and(|w| val.split_whitespace().any(|tok| tok == w))
                {
                    return false;
                }
            }
            AttrOp::Prefix => {
                if !matcher.value.as_deref().is_some_and(|p| val.starts_with(p)) {
                    return false;
                }
            }
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Computed style & custom-property resolution

#[derive(Debug, Clone, Default)]
pub struct ComputedStyle {
    pub raw: BTreeMap<String, String>,
    pub vars: BTreeMap<String, String>,
    pub display: Option<String>,
    pub visibility: Option<String>,
    pub opacity: Option<f32>,
    pub pointer_events: Option<String>,
    pub color: Option<Rgba>,
    pub background_color: Option<Rgba>,
    pub font_size: Option<f32>,
}

impl ComputedStyle {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.raw.get(name).map(String::as_str)
    }

    pub fn get_resolved(&self, name: &str) -> Option<String> {
        self.raw
            .get(name)
            .map(|v| resolve_vars(v, &self.vars, 0))
    }
}

const INHERITED_PROPS: &[&str] = &[
    "color",
    "font-family",
    "font-size",
    "font-weight",
    "font-style",
    "line-height",
    "letter-spacing",
    "text-align",
    "text-transform",
    "white-space",
    "visibility",
    "pointer-events",
];

pub fn resolve_style(
    chain: &[&Element],
    sheet: &Stylesheet,
    vw: f32,
    vh: f32,
    state_attrs: &BTreeMap<String, String>,
    parent: Option<&ComputedStyle>,
) -> ComputedStyle {
    let mut vars = parent.map(|p| p.vars.clone()).unwrap_or_default();
    let mut raw: BTreeMap<String, String> = BTreeMap::new();
    if let Some(p) = parent {
        for prop in INHERITED_PROPS {
            if let Some(v) = p.raw.get(*prop) {
                raw.insert((*prop).to_string(), v.clone());
            }
        }
    }

    let mut matched: Vec<((u32, u32, u32), usize, &Declaration)> = Vec::new();
    for rule in &sheet.rules {
        if let Some(mq) = &rule.media {
            if !mq.matches(vw, vh) {
                continue;
            }
        }
        let mut best: Option<(u32, u32, u32)> = None;
        for sel in &rule.selectors {
            if matches_selector(sel, chain, state_attrs) {
                best = Some(best.map_or(sel.specificity, |b| b.max(sel.specificity)));
            }
        }
        if let Some(spec) = best {
            for decl in &rule.declarations {
                matched.push((spec, rule.order, decl));
            }
        }
    }
    matched.sort_by_key(|(spec, ord, _)| (*spec, *ord));

    for (_, _, decl) in &matched {
        if decl.name.starts_with("--") {
            vars.insert(decl.name.clone(), decl.value.clone());
        } else {
            raw.insert(decl.name.clone(), decl.value.clone());
        }
    }

    let resolve = |name: &str| raw.get(name).map(|v| resolve_vars(v, &vars, 0));
    let display = resolve("display").map(|s| s.to_ascii_lowercase());
    let visibility = resolve("visibility").map(|s| s.to_ascii_lowercase());
    let opacity = resolve("opacity").and_then(|s| s.trim().parse::<f32>().ok().map(|o| o.clamp(0.0, 1.0)));
    let pointer_events = resolve("pointer-events").map(|s| s.to_ascii_lowercase());
    let color = resolve("color").and_then(|s| parse_color(&s));
    let background_color = resolve("background-color")
        .or_else(|| resolve("background"))
        .and_then(|s| extract_bg_color(&s));
    let font_size = resolve("font-size").and_then(|s| parse_length_px(&s, parent.and_then(|p| p.font_size).unwrap_or(16.0), vw, vh));

    ComputedStyle {
        raw,
        vars,
        display,
        visibility,
        opacity,
        pointer_events,
        color,
        background_color,
        font_size,
    }
}

pub fn resolve_vars(input: &str, vars: &BTreeMap<String, String>, depth: usize) -> String {
    if depth > 8 || !input.contains("var(") {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = find_ascii_ci(rest, "var(") {
        out.push_str(&rest[..idx]);
        let after = &rest[idx + 4..];
        let Some(close) = find_matching_paren(after) else {
            out.push_str(&rest[idx..]);
            return out;
        };
        let inside = &after[..close];
        let (var_name, fallback) = split_first_top_comma(inside);
        let key = var_name.trim();
        if let Some(val) = vars.get(key) {
            out.push_str(&resolve_vars(val, vars, depth + 1));
        } else if let Some(fb) = fallback {
            out.push_str(&resolve_vars(fb.trim(), vars, depth + 1));
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out
}

fn find_matching_paren(s: &str) -> Option<usize> {
    let mut depth = 1usize;
    for (i, ch) in s.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn split_first_top_comma(s: &str) -> (&str, Option<&str>) {
    let mut depth = 0usize;
    for (i, ch) in s.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => return (&s[..i], Some(&s[i + 1..])),
            _ => {}
        }
    }
    (s, None)
}

fn extract_bg_color(value: &str) -> Option<Rgba> {
    let trimmed = value.trim();
    if let Some(c) = parse_color(trimmed) {
        return Some(c);
    }
    // Check space-separated shorthand tokens (skip gradients / url()).
    if trimmed.contains("gradient(") || trimmed.contains("url(") {
        return None;
    }
    for tok in trimmed.split_whitespace() {
        if let Some(c) = parse_color(tok) {
            return Some(c);
        }
    }
    None
}

pub fn parse_length_px(raw: &str, font_size: f32, vw: f32, vh: f32) -> Option<f32> {
    let s = raw.trim().to_ascii_lowercase();
    if s == "0" || s == "auto" {
        return (s == "0").then_some(0.0);
    }
    if let Some(inner) = s.strip_prefix("min(").and_then(|x| x.strip_suffix(')')) {
        return split_top_level_parens(inner)
            .into_iter()
            .filter_map(|p| parse_length_px(p, font_size, vw, vh))
            .reduce(f32::min);
    }
    if let Some(inner) = s.strip_prefix("max(").and_then(|x| x.strip_suffix(')')) {
        return split_top_level_parens(inner)
            .into_iter()
            .filter_map(|p| parse_length_px(p, font_size, vw, vh))
            .reduce(f32::max);
    }
    if let Some(inner) = s.strip_prefix("clamp(").and_then(|x| x.strip_suffix(')')) {
        let parts = split_top_level_parens(inner);
        if parts.len() == 3 {
            let lo = parse_length_px(parts[0], font_size, vw, vh)?;
            let mid = parse_length_px(parts[1], font_size, vw, vh)?;
            let hi = parse_length_px(parts[2], font_size, vw, vh)?;
            return Some(mid.clamp(lo, hi));
        }
    }
    if let Some(inner) = s.strip_prefix("calc(").and_then(|x| x.strip_suffix(')')) {
        return eval_calc(inner, font_size, vw, vh);
    }
    if let Some(v) = s.strip_suffix("px") {
        return v.trim().parse::<f32>().ok();
    }
    if let Some(v) = s.strip_suffix("rem") {
        return v.trim().parse::<f32>().ok().map(|n| n * 16.0);
    }
    if let Some(v) = s.strip_suffix("em") {
        return v.trim().parse::<f32>().ok().map(|n| n * font_size);
    }
    if let Some(v) = s.strip_suffix("vw").or_else(|| s.strip_suffix("cqw")) {
        return v.trim().parse::<f32>().ok().map(|n| n * vw / 100.0);
    }
    if let Some(v) = s.strip_suffix("vh").or_else(|| s.strip_suffix("cqh")) {
        return v.trim().parse::<f32>().ok().map(|n| n * vh / 100.0);
    }
    if let Some(v) = s.strip_suffix("vmin") {
        return v.trim().parse::<f32>().ok().map(|n| n * vw.min(vh) / 100.0);
    }
    if let Some(v) = s.strip_suffix("vmax") {
        return v.trim().parse::<f32>().ok().map(|n| n * vw.max(vh) / 100.0);
    }
    None
}

fn split_top_level_parens(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, ch) in s.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(s[start..].trim());
    parts
}

fn eval_calc(expr: &str, font_size: f32, vw: f32, vh: f32) -> Option<f32> {
    let expr = expr.trim();
    if let Some((a, b)) = expr.split_once(" + ") {
        return Some(eval_calc(a, font_size, vw, vh)? + eval_calc(b, font_size, vw, vh)?);
    }
    if let Some((a, b)) = expr.split_once(" - ") {
        return Some(eval_calc(a, font_size, vw, vh)? - eval_calc(b, font_size, vw, vh)?);
    }
    if let Some((a, b)) = expr.split_once(" * ") {
        if let Ok(k) = b.trim().parse::<f32>() {
            return Some(eval_calc(a, font_size, vw, vh)? * k);
        }
        if let Ok(k) = a.trim().parse::<f32>() {
            return Some(eval_calc(b, font_size, vw, vh)? * k);
        }
    }
    if let Some((a, b)) = expr.split_once(" / ") {
        let den = b.trim().parse::<f32>().ok()?;
        if den.abs() > 1e-6 {
            return Some(eval_calc(a, font_size, vw, vh)? / den);
        }
    }
    parse_length_px(expr, font_size, vw, vh).or_else(|| expr.parse::<f32>().ok())
}

pub fn parse_color(raw: &str) -> Option<Rgba> {
    let s = raw.trim().to_ascii_lowercase();
    if s == "transparent" {
        return Some(Rgba::TRANSPARENT);
    }
    if let Some(hex) = s.strip_prefix('#') {
        return match hex.len() {
            3 => {
                let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
                let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
                let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
                Some(Rgba { r, g, b, a: 255 })
            }
            4 => {
                let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
                let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
                let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
                let a = u8::from_str_radix(&hex[3..4], 16).ok()? * 17;
                Some(Rgba { r, g, b, a })
            }
            6 => Some(Rgba {
                r: u8::from_str_radix(&hex[0..2], 16).ok()?,
                g: u8::from_str_radix(&hex[2..4], 16).ok()?,
                b: u8::from_str_radix(&hex[4..6], 16).ok()?,
                a: 255,
            }),
            8 => Some(Rgba {
                r: u8::from_str_radix(&hex[0..2], 16).ok()?,
                g: u8::from_str_radix(&hex[2..4], 16).ok()?,
                b: u8::from_str_radix(&hex[4..6], 16).ok()?,
                a: u8::from_str_radix(&hex[6..8], 16).ok()?,
            }),
            _ => None,
        };
    }
    if let Some(inner) = s
        .strip_prefix("rgba(")
        .or_else(|| s.strip_prefix("rgb("))
        .and_then(|x| x.strip_suffix(')'))
    {
        let (rgb_part, alpha_part) = if let Some((l, r)) = inner.split_once('/') {
            (l.trim(), Some(r.trim()))
        } else {
            (inner.trim(), None)
        };
        let vals: Vec<&str> = if rgb_part.contains(',') {
            rgb_part.split(',').map(str::trim).collect()
        } else {
            rgb_part.split_whitespace().collect()
        };
        if vals.len() < 3 {
            return None;
        }
        let chan = |v: &str| -> Option<u8> {
            if let Some(p) = v.strip_suffix('%') {
                Some((p.trim().parse::<f32>().ok()?.clamp(0.0, 100.0) * 2.55).round() as u8)
            } else {
                Some(v.parse::<f32>().ok()?.clamp(0.0, 255.0).round() as u8)
            }
        };
        let a_str = alpha_part.or_else(|| vals.get(3).copied());
        let a = match a_str {
            Some(v) => {
                if let Some(p) = v.strip_suffix('%') {
                    (p.trim().parse::<f32>().ok()?.clamp(0.0, 100.0) * 2.55).round() as u8
                } else {
                    (v.parse::<f32>().ok()?.clamp(0.0, 1.0) * 255.0).round() as u8
                }
            }
            None => 255,
        };
        return Some(Rgba {
            r: chan(vals[0])?,
            g: chan(vals[1])?,
            b: chan(vals[2])?,
            a,
        });
    }
    if let Some(inner) = s
        .strip_prefix("hsla(")
        .or_else(|| s.strip_prefix("hsl("))
        .and_then(|x| x.strip_suffix(')'))
    {
        let (hsl_part, alpha_part) = if let Some((l, r)) = inner.split_once('/') {
            (l.trim(), Some(r.trim()))
        } else {
            (inner.trim(), None)
        };
        let vals: Vec<&str> = if hsl_part.contains(',') {
            hsl_part.split(',').map(str::trim).collect()
        } else {
            hsl_part.split_whitespace().collect()
        };
        if vals.len() < 3 {
            return None;
        }
        let h = vals[0].trim_end_matches("deg").parse::<f32>().ok()?.rem_euclid(360.0);
        let sat = vals[1].trim_end_matches('%').parse::<f32>().ok()?.clamp(0.0, 100.0) / 100.0;
        let lig = vals[2].trim_end_matches('%').parse::<f32>().ok()?.clamp(0.0, 100.0) / 100.0;
        let a = match alpha_part.or_else(|| vals.get(3).copied()) {
            Some(v) => (v.trim_end_matches('%').parse::<f32>().ok()?.clamp(0.0, 1.0) * 255.0).round() as u8,
            None => 255,
        };
        let c = (1.0 - (2.0 * lig - 1.0).abs()) * sat;
        let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
        let m = lig - c / 2.0;
        let (r1, g1, b1) = match h as u32 {
            0..=59 => (c, x, 0.0),
            60..=119 => (x, c, 0.0),
            120..=179 => (0.0, c, x),
            180..=239 => (0.0, x, c),
            240..=299 => (x, 0.0, c),
            _ => (c, 0.0, x),
        };
        return Some(Rgba {
            r: ((r1 + m) * 255.0).round() as u8,
            g: ((g1 + m) * 255.0).round() as u8,
            b: ((b1 + m) * 255.0).round() as u8,
            a,
        });
    }
    named_color(&s)
}

fn named_color(s: &str) -> Option<Rgba> {
    Some(match s {
        "black" => Rgba::rgb(0, 0, 0),
        "white" => Rgba::rgb(255, 255, 255),
        "red" => Rgba::rgb(255, 0, 0),
        "green" => Rgba::rgb(0, 128, 0),
        "blue" => Rgba::rgb(0, 0, 255),
        "gray" | "grey" => Rgba::rgb(128, 128, 128),
        "silver" => Rgba::rgb(192, 192, 192),
        "navy" => Rgba::rgb(0, 0, 128),
        "teal" => Rgba::rgb(0, 128, 128),
        "orange" => Rgba::rgb(255, 165, 0),
        "yellow" => Rgba::rgb(255, 255, 0),
        "purple" => Rgba::rgb(128, 0, 128),
        "cyan" | "aqua" => Rgba::rgb(0, 255, 255),
        "magenta" | "fuchsia" => Rgba::rgb(255, 0, 255),
        "maroon" => Rgba::rgb(128, 0, 0),
        "olive" => Rgba::rgb(128, 128, 0),
        "lime" => Rgba::rgb(0, 255, 0),
        "indigo" => Rgba::rgb(75, 0, 130),
        "coral" => Rgba::rgb(255, 127, 80),
        "salmon" => Rgba::rgb(250, 128, 114),
        "gold" => Rgba::rgb(255, 215, 0),
        "ivory" => Rgba::rgb(255, 255, 240),
        "cream" => Rgba::rgb(255, 253, 208),
        "slate" | "slategray" => Rgba::rgb(112, 128, 144),
        "charcoal" => Rgba::rgb(54, 69, 79),
        _ => return None,
    })
}
