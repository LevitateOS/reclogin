//! Pure-Rust, line/column-tracking CSS parser, allowlist validator, static
//! H16/P2 checker, and cascade + custom-property resolver for Agent Page 0.1.

use std::collections::{BTreeMap, BTreeSet};

use super::diagnostics::{line_col, Problem, ProblemBag};
use super::html::{is_safe_local_asset_url, Element, HtmlDoc, Node};
use super::motion::{self, Keyframes, Stop};
use super::spec::{is_allowed_css_property, MAX_CSS_BYTES, SLOT_STYLE_HOOKS};
use super::syntax::{call, commas, tokenize, value_text, words, Tok, Token};
use super::values;

#[derive(Debug, Clone)]
pub struct Stylesheet {
    pub rules: Vec<Rule>,
    pub keyframes: Vec<Keyframes>,
}

impl Stylesheet {
    /// The same page with every `px` and `rem` as `by` device pixels. What
    /// `@media` asks stays in the page's own pixels ([`Env::zoom`]).
    pub fn zoomed(&self, by: f32) -> Stylesheet {
        let mut sheet = self.clone();
        for decl in sheet.rules.iter_mut().flat_map(|r| &mut r.declarations) {
            decl.value = zoom_lengths(&decl.value, by);
            for (_, value) in decl.set.iter_mut().flatten() {
                *value = zoom_lengths(value, by);
            }
        }
        for stop in sheet.keyframes.iter_mut().flat_map(|k| &mut k.stops) {
            for value in stop.values.values_mut() {
                *value = zoom_lengths(value, by);
            }
        }
        sheet
    }

    /// Whether the page looks different when less movement is preferred.
    pub fn asks_for_reduced_motion(&self) -> bool {
        self.rules.iter().filter_map(|r| r.media.as_ref()).any(|m| {
            m.conditions
                .iter()
                .any(|c| matches!(c, MediaCondition::ReducedMotion(_)))
        })
    }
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
    /// The longhands it sets; `None` while the value holds `var()`.
    pub set: Option<values::Longhands>,
    pub important: bool,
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
    ReducedMotion(bool),
}

impl MediaQuery {
    pub fn matches(&self, w: f32, h: f32, reduced: bool) -> bool {
        let ar = if h > 0.0 { w / h } else { 1.0 };
        self.conditions.iter().all(|cond| match *cond {
            MediaCondition::MinWidth(v) => w >= v,
            MediaCondition::MaxWidth(v) => w <= v,
            MediaCondition::MinHeight(v) => h >= v,
            MediaCondition::MaxHeight(v) => h <= v,
            MediaCondition::MinAspectRatio(v) => ar + 1e-4 >= v,
            MediaCondition::MaxAspectRatio(v) => ar - 1e-4 <= v,
            MediaCondition::ReducedMotion(v) => reduced == v,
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
    _warnings: &mut ProblemBag,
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
        return None;
    }

    let tokens = tokenize(source, errors);
    let mut parser = Parser {
        source,
        tokens: &tokens,
        rules: Vec::new(),
        keyframes: Vec::new(),
        errors,
    };
    parser.block(0, tokens.len(), None);
    let (rules, keyframes) = (parser.rules, parser.keyframes);
    let sheet = Stylesheet { rules, keyframes };
    check_values(&sheet, errors);

    if !errors.is_empty() {
        return None;
    }
    Some(sheet)
}

struct Parser<'a> {
    source: &'a str,
    tokens: &'a [Token],
    rules: Vec<Rule>,
    keyframes: Vec<Keyframes>,
    errors: &'a mut ProblemBag,
}

impl Parser<'_> {
    fn place(&self, i: usize) -> (usize, usize) {
        line_col(
            self.source,
            self.tokens.get(i).map_or(self.source.len(), |t| t.at),
        )
    }

    fn fail(&mut self, i: usize, code: &str, text: impl Into<String>) {
        let (line, col) = self.place(i);
        self.errors.push(Problem::new(code, text, line, col));
    }

    fn is(&self, i: usize, c: char) -> bool {
        self.tokens.get(i).is_some_and(|t| t.tok == Tok::Delim(c))
    }

    fn white(&self, i: usize) -> bool {
        self.tokens.get(i).is_some_and(|t| t.tok == Tok::White)
    }

    /// The tokens without white space at both ends.
    fn trim(&self, mut a: usize, mut b: usize) -> (usize, usize) {
        while a < b && self.white(a) {
            a += 1;
        }
        while b > a && self.white(b - 1) {
            b -= 1;
        }
        (a, b)
    }

    /// The first of `stops` outside brackets, from `a`.
    fn find(&self, a: usize, end: usize, stops: &[char]) -> Option<usize> {
        let mut depth = 0usize;
        for i in a..end {
            match &self.tokens[i].tok {
                Tok::Delim(c) if depth == 0 && stops.contains(c) => return Some(i),
                Tok::Function(_) | Tok::Delim('(' | '[') => depth += 1,
                Tok::Delim(')' | ']') => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        None
    }

    fn closing(&self, open: usize, end: usize) -> Option<usize> {
        let mut depth = 0usize;
        for i in open..end {
            match self.tokens[i].tok {
                Tok::Delim('{') => depth += 1,
                Tok::Delim('}') => {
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

    fn block(&mut self, start: usize, end: usize, media: Option<&MediaQuery>) {
        let mut p = start;
        while p < end {
            if self.white(p) {
                p += 1;
                continue;
            }
            if let Tok::At(name) = &self.tokens[p].tok {
                let name = name.clone();
                let Some(stop) = self.find(p + 1, end, &[';', '{']) else {
                    self.fail(
                        p,
                        "malformed-at-rule",
                        format!("At-rule `@{name}` is incomplete."),
                    );
                    return;
                };
                let code = match name.as_str() {
                    "import" => "css-import-not-allowed",
                    "font-face" => "css-font-face-not-allowed",
                    _ => "at-rule-not-allowed",
                };
                let refused = format!(
                    "`@{name}` is not allowed in an Agent Page stylesheet.{}",
                    if name == "font-face" {
                        " Use the fonts of the system: serif, serif-display, sans."
                    } else {
                        ""
                    }
                );
                if self.is(stop, ';') {
                    self.fail(p, code, refused);
                    p = stop + 1;
                    continue;
                }
                let Some(close) = self.closing(stop, end) else {
                    self.fail(
                        p,
                        "unclosed-block",
                        format!("At-rule `@{name}` is missing its closing `}}`."),
                    );
                    return;
                };
                match name.as_str() {
                    "media" => match self.media(p + 1, stop) {
                        Ok(mut query) => {
                            if let Some(parent) = media {
                                query.conditions.extend(parent.conditions.iter().cloned());
                            }
                            self.block(stop + 1, close, Some(&query));
                        }
                        Err(text) => self.fail(p, "unsupported-media-query", text),
                    },
                    "keyframes" if media.is_some() => self.fail(
                        p,
                        "keyframes-in-media",
                        "Put `@keyframes` outside `@media`, and switch the `animation` property inside it.",
                    ),
                    "keyframes" => self.keyframes(p, stop, close),
                    _ => self.fail(p, code, refused),
                }
                p = close + 1;
                continue;
            }

            let Some(open) = self
                .find(p, end, &['{', '}', ';'])
                .filter(|i| self.is(*i, '{'))
            else {
                self.fail(p, "malformed-css-rule", "Expected `{` to open a CSS rule.");
                return;
            };
            let Some(close) = self.closing(open, end) else {
                self.fail(
                    open,
                    "unclosed-block",
                    "CSS rule is missing its closing `}`.",
                );
                return;
            };
            let selectors = self.selectors(p, open);
            let declarations = self.declarations(open + 1, close, false);
            if !selectors.is_empty() {
                let order = self.rules.len();
                self.rules.push(Rule {
                    selectors,
                    declarations,
                    media: media.cloned(),
                    order,
                });
            }
            p = close + 1;
        }
    }

    fn keyframes(&mut self, at: usize, open: usize, close: usize) {
        let (a, b) = self.trim(at + 1, open);
        let name = match self.tokens[a..b].first().map(|t| &t.tok) {
            Some(Tok::Ident(name) | Tok::Str(name)) if b == a + 1 => name.to_ascii_lowercase(),
            _ => String::new(),
        };
        if !motion::keyframes_name(&name) {
            self.fail(
                at,
                "keyframes-name",
                "`@keyframes` needs a name of letters, digits, `-` and `_` that is not a word of `animation` itself.",
            );
            return;
        }
        if self.keyframes.iter().any(|k| k.name == name) {
            self.fail(
                at,
                "keyframes-twice",
                format!("`@keyframes {name}` is there twice (upper and lower case are the same)."),
            );
            return;
        }
        if self.keyframes.len() >= motion::MAX_KEYFRAMES {
            self.fail(
                at,
                "too-many-keyframes",
                format!("A page has at most {} `@keyframes`.", motion::MAX_KEYFRAMES),
            );
            return;
        }
        let mut stops: Vec<Stop> = Vec::new();
        let mut p = open + 1;
        while p < close {
            if self.white(p) {
                p += 1;
                continue;
            }
            let Some(brace) = self.find(p, close, &['{']) else {
                self.fail(
                    p,
                    "malformed-css-rule",
                    "Expected `{` after a place in `@keyframes`.",
                );
                return;
            };
            let Some(end) = self.closing(brace, close) else {
                self.fail(
                    brace,
                    "unclosed-block",
                    "A keyframe is missing its closing `}`.",
                );
                return;
            };
            let text = value_text(&self.tokens[p..brace]).unwrap_or_default();
            let mut places = Vec::new();
            for part in commas(&text) {
                match part.as_str() {
                    "from" => places.push(0.0),
                    "to" => places.push(1.0),
                    other => match other.strip_suffix('%').and_then(num).filter(|n| (0.0..=100.0).contains(n)) {
                        Some(n) => places.push(n / 100.0),
                        None => self.fail(
                            p,
                            "keyframe-place",
                            format!("`{other}` is not a place in `@keyframes`: use `from`, `to` or `0%` to `100%`."),
                        ),
                    },
                }
            }
            let mut values = BTreeMap::new();
            for decl in self.declarations(brace + 1, end, true) {
                values.insert(decl.name, decl.value);
            }
            for at in places {
                // The same place twice: the values add up, the last wins.
                match stops.iter_mut().find(|s| s.at == at) {
                    Some(stop) => stop.values.extend(values.clone()),
                    None => stops.push(Stop {
                        at,
                        values: values.clone(),
                    }),
                }
            }
            p = end + 1;
        }
        if stops.len() > motion::MAX_STOPS {
            self.fail(
                at,
                "too-many-keyframes",
                format!(
                    "`@keyframes {name}` has {} places; at most {} are allowed.",
                    stops.len(),
                    motion::MAX_STOPS
                ),
            );
        }
        stops.sort_by(|a, b| a.at.total_cmp(&b.at));
        let (line, column) = self.place(at);
        self.keyframes.push(Keyframes {
            name,
            stops,
            line,
            column,
        });
    }

    fn declarations(&mut self, start: usize, end: usize, in_keyframe: bool) -> Vec<Declaration> {
        let mut out = Vec::new();
        let mut p = start;
        while p < end {
            if self.white(p) || self.is(p, ';') {
                p += 1;
                continue;
            }
            let stop = self.find(p, end, &[';']).unwrap_or(end);
            let at = p;
            p = stop + 1;
            if let Some(brace) = self.find(at, stop, &['{']) {
                self.fail(
                    at,
                    "nested-css-rule",
                    "A rule inside a rule is not supported. Write it on its own.",
                );
                p = self.closing(brace, end).map_or(end, |c| c + 1);
                continue;
            }
            let Some(colon) = self.find(at, stop, &[':']) else {
                self.fail(
                    at,
                    "malformed-declaration",
                    "A CSS declaration is missing `:`. Use `property: value;`.",
                );
                continue;
            };
            let (a, b) = self.trim(at, colon);
            let name = match &self.tokens[a].tok {
                Tok::Ident(name) if b == a + 1 && name.starts_with("--") => name.clone(),
                Tok::Ident(name) if b == a + 1 => name.to_ascii_lowercase(),
                _ => {
                    self.fail(
                        at,
                        "malformed-declaration",
                        "Expected a property name before `:`.",
                    );
                    continue;
                }
            };
            let (from, mut to) = self.trim(colon + 1, stop);
            let mut important = false;
            if to > from {
                if let Tok::Ident(word) = &self.tokens[to - 1].tok {
                    let (_, bang) = self.trim(from, to - 1);
                    if word.eq_ignore_ascii_case("important")
                        && bang > from
                        && self.is(bang - 1, '!')
                    {
                        important = true;
                        to = self.trim(from, bang - 1).1;
                    }
                }
            }
            if name == "content" {
                self.fail(
                    at,
                    "css-content-not-allowed",
                    "`content` is not allowed in Agent Pages (Standard H19). Put all visible text in the HTML.",
                );
                continue;
            }
            if in_keyframe && !motion::KEYFRAME_PROPERTIES.contains(&name.as_str()) {
                self.fail(
                    at,
                    "keyframe-property-not-allowed",
                    format!(
                        "`{name}` cannot be animated. Keyframes change only {}, so nothing on the page is laid out again.",
                        motion::KEYFRAME_PROPERTIES.iter().map(|p| format!("`{p}`")).collect::<Vec<_>>().join(", ")
                    ),
                );
                continue;
            }
            if in_keyframe && important {
                self.fail(
                    at,
                    "malformed-declaration",
                    "`!important` does not work in a keyframe.",
                );
                continue;
            }
            if !is_allowed_css_property(&name) {
                let (line, col) = self.place(at);
                self.errors.push(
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
            if name.starts_with("--reclogin-") && !SLOT_STYLE_HOOKS.iter().any(|(n, _)| *n == name)
            {
                self.fail(
                    at,
                    "css-unknown-style-hook",
                    format!("`{name}` is not a property that slots read. The guide lists them."),
                );
                continue;
            }
            if !self.safe_calls(&name, from, to) {
                continue;
            }
            let value = match value_text(&self.tokens[from..to]) {
                Ok(value) if !value.is_empty() => value,
                Ok(_) => {
                    self.fail(
                        at,
                        "malformed-declaration",
                        format!("`{name}` has no value."),
                    );
                    continue;
                }
                Err(why) => {
                    self.fail(
                        from,
                        "css-value-not-supported",
                        format!("The value of `{name}` cannot be read: {why}."),
                    );
                    continue;
                }
            };
            if name == "position" && value == "fixed" {
                self.fail(
                    at,
                    "position-fixed-not-allowed",
                    "`position: fixed` is not allowed (Standard H15). Use `position: absolute` inside `.ap-page`, Flexbox, or CSS Grid.",
                );
                continue;
            }
            let (line, column) = self.place(from);
            let set = if name.starts_with("--") || value.contains("var(") {
                None
            } else {
                match values::read(&name, &value) {
                    Some(set) => Some(set),
                    None => {
                        self.errors
                            .push(value_problem(&name, &value, &value, line, column));
                        continue;
                    }
                }
            };
            if in_keyframe
                && (words(&value).len() != 1
                    || matches!(value.as_str(), "inherit" | "initial" | "unset"))
            {
                self.errors
                    .push(value_problem(&name, &value, &value, line, column));
                continue;
            }
            out.push(Declaration {
                name,
                value,
                set,
                important,
                line,
                column,
            });
        }
        out
    }

    /// Refuse the calls no value may have, and addresses that are not local.
    fn safe_calls(&mut self, prop: &str, from: usize, to: usize) -> bool {
        const CALLS: &[&str] = &[
            "rgb",
            "rgba",
            "hsl",
            "hsla",
            "var",
            "calc",
            "min",
            "max",
            "clamp",
            "minmax",
            "repeat",
            "linear-gradient",
            "radial-gradient",
            "translate",
            "translatex",
            "translatey",
            "steps",
            "cubic-bezier",
        ];
        for i in from..to {
            match &self.tokens[i].tok {
                Tok::Function(name) if name == "image-set" || name == "-webkit-image-set" => {
                    self.fail(
                        i,
                        "css-image-set-not-allowed",
                        "`image-set()` is not allowed (Standard H13). Use `url(\"brand/...\")` or `url(\"assets/...\")`.",
                    );
                    return false;
                }
                Tok::Function(name) if !CALLS.contains(&name.as_str()) => {
                    let text = format!("`{name}()` on `{prop}` is not a supported function.");
                    self.fail(i, "css-function-not-supported", text);
                    return false;
                }
                Tok::Url(address) => {
                    if let Err(why) = is_safe_local_asset_url(address) {
                        let text = format!("CSS `url(\"{address}\")` on `{prop}` refused: {why}.");
                        self.fail(i, "css-url-not-allowed", text);
                        return false;
                    }
                }
                Tok::Str(text) | Tok::Ident(text) => {
                    let lower = text.to_ascii_lowercase();
                    if ["javascript:", "vbscript:", "data:", "http:", "https:"]
                        .iter()
                        .any(|s| lower.contains(s))
                    {
                        self.fail(
                            i,
                            "unsafe-css-value",
                            format!("Unsafe CSS value on `{prop}`: no address belongs there."),
                        );
                        return false;
                    }
                }
                _ => {}
            }
        }
        true
    }

    fn media(&self, a: usize, b: usize) -> Result<MediaQuery, String> {
        let (a, b) = self.trim(a, b);
        let text = value_text_media(&self.tokens[a..b]);
        let mut conditions = Vec::new();
        for part in text.split(" and ") {
            let part = part.trim();
            if part == "screen" || part == "all" {
                continue;
            }
            let inner = part
                .strip_prefix('(')
                .and_then(|s| s.strip_suffix(')'))
                .ok_or_else(|| {
                    format!("Unsupported `@media` condition `{part}`. Join conditions with `and`.")
                })?;
            let (feature, value) = match inner.split_once(':') {
                Some((f, v)) => (f.trim(), v.trim()),
                None => (inner.trim(), ""),
            };
            let px = || {
                parse_px_plain(value)
                    .ok_or_else(|| format!("Invalid {feature} `{value}`: use `px`."))
            };
            let share =
                || parse_ratio(value).ok_or_else(|| format!("Invalid {feature} `{value}`."));
            conditions.push(match feature {
                "min-width" => MediaCondition::MinWidth(px()?),
                "max-width" => MediaCondition::MaxWidth(px()?),
                "min-height" => MediaCondition::MinHeight(px()?),
                "max-height" => MediaCondition::MaxHeight(px()?),
                "min-aspect-ratio" => MediaCondition::MinAspectRatio(share()?),
                "max-aspect-ratio" => MediaCondition::MaxAspectRatio(share()?),
                "prefers-reduced-motion" => MediaCondition::ReducedMotion(match value {
                    "reduce" | "" => true,
                    "no-preference" => false,
                    _ => return Err(format!("Invalid prefers-reduced-motion `{value}`: use `reduce` or `no-preference`.")),
                }),
                other => {
                    return Err(format!(
                        "Unsupported `@media` feature `{other}`. Allowed: {MEDIA_FEATURES}."
                    ))
                }
            });
        }
        Ok(MediaQuery { conditions })
    }

    fn selectors(&mut self, a: usize, b: usize) -> Vec<Selector> {
        let mut out = Vec::new();
        let mut from = a;
        loop {
            let to = self.find(from, b, &[',']).unwrap_or(b);
            let (x, y) = self.trim(from, to);
            match self.selector(x, y) {
                Some(selector) => out.push(selector),
                None => self.fail(
                    x.min(b),
                    "unsupported-selector",
                    "Unsupported or empty CSS selector. Use tag, `.class`, `#id`, `[attr=\"val\"]`, `:root`, `*`, descendant (` `), or child (`>`).",
                ),
            }
            if to >= b {
                return out;
            }
            from = to + 1;
        }
    }

    fn selector(&self, a: usize, b: usize) -> Option<Selector> {
        let mut parts: Vec<(Option<Combinator>, CompoundSelector)> = Vec::new();
        let mut now: Option<CompoundSelector> = None;
        let mut join: Option<Combinator> = None;
        let mut i = a;
        while i < b {
            let tok = &self.tokens[i].tok;
            i += 1;
            if matches!(tok, Tok::White | Tok::Delim('>')) {
                if let Some(done) = now.take() {
                    parts.push((join.take(), done));
                    join = Some(Combinator::Descendant);
                }
                if *tok == Tok::Delim('>') {
                    if parts.is_empty() || join == Some(Combinator::Child) {
                        return None;
                    }
                    join = Some(Combinator::Child);
                }
                continue;
            }
            let fresh = now.is_none();
            let comp = now.get_or_insert_with(CompoundSelector::default);
            match tok {
                Tok::Ident(name) if fresh => comp.tag = Some(name.to_ascii_lowercase()),
                Tok::Delim('*') if fresh => comp.universal = true,
                Tok::Hash(id) if comp.id.is_none() => comp.id = Some(id.clone()),
                Tok::Delim('.') => {
                    let Tok::Ident(class) = &self.tokens.get(i).filter(|_| i < b)?.tok else {
                        return None;
                    };
                    comp.classes.push(class.clone());
                    i += 1;
                }
                Tok::Delim(':') => {
                    match &self.tokens.get(i).filter(|_| i < b)?.tok {
                        Tok::Ident(name) if name.eq_ignore_ascii_case("root") => comp.root = true,
                        _ => return None,
                    }
                    i += 1;
                }
                Tok::Delim('[') => {
                    let close = (i..b).find(|n| self.is(*n, ']'))?;
                    comp.attrs.push(self.attribute(i, close)?);
                    i = close + 1;
                }
                _ => return None,
            }
        }
        if let Some(done) = now {
            parts.push((join, done));
        } else if join == Some(Combinator::Child) {
            return None;
        }
        if parts.is_empty() {
            return None;
        }
        let (mut ids, mut classes, mut tags) = (0u32, 0u32, 0u32);
        for (_, comp) in &parts {
            ids += u32::from(comp.id.is_some());
            classes += (comp.classes.len() + comp.attrs.len()) as u32 + u32::from(comp.root);
            tags += u32::from(comp.tag.is_some());
        }
        Some(Selector {
            parts,
            specificity: (ids, classes, tags),
        })
    }

    /// `name`, `name="value"`, `name~="value"` or `name^="value"`.
    fn attribute(&self, a: usize, b: usize) -> Option<AttrMatcher> {
        let toks: Vec<&Tok> = self.tokens[a..b]
            .iter()
            .map(|t| &t.tok)
            .filter(|t| **t != Tok::White)
            .collect();
        let Tok::Ident(name) = toks.first()? else {
            return None;
        };
        let (op, value) = match toks[1..] {
            [] => (AttrOp::Exists, None),
            [Tok::Delim('='), value] => (AttrOp::Equals, Some(value)),
            [Tok::Delim('~'), Tok::Delim('='), value] => (AttrOp::ContainsWord, Some(value)),
            [Tok::Delim('^'), Tok::Delim('='), value] => (AttrOp::Prefix, Some(value)),
            _ => return None,
        };
        let value = match value {
            None => None,
            Some(Tok::Str(text) | Tok::Ident(text)) => Some(text.clone()),
            Some(_) => return None,
        };
        Some(AttrMatcher {
            name: name.to_ascii_lowercase(),
            op,
            value,
        })
    }
}

/// A media query as text: like a value, with `:`.
fn value_text_media(tokens: &[Token]) -> String {
    let mut out = String::new();
    for token in tokens {
        if token.tok == Tok::Delim(':') {
            out.push(':');
        } else {
            match value_text(std::slice::from_ref(token)) {
                Ok(text) if token.tok != Tok::White => out.push_str(&text),
                _ => out.push(' '),
            }
        }
    }
    out
}

pub const MEDIA_FEATURES: &str = "min-width, max-width, min-height, max-height, min-aspect-ratio, max-aspect-ratio, prefers-reduced-motion";

fn value_problem(name: &str, value: &str, got: &str, line: usize, col: usize) -> Problem {
    let takes = values::property(name).map_or(values::hook_takes(name), |p| p.takes);
    let here = if value == got {
        format!("`{name}: {value}`")
    } else {
        format!("`{name}: {value}` can become `{got}`, which")
    };
    Problem::new(
        "css-value-not-supported",
        format!("{here} is not supported. `{name}` takes: {takes}."),
        line,
        col,
    )
    .with_param("property", name)
    .with_param("value", got)
}

/// The most different texts a value with `var()` is tried as.
const MAX_VAR_CHOICES: usize = 64;

/// Every text `value` can become with the custom properties of the sheet.
fn choices(value: &str, sheet: &Stylesheet, depth: usize) -> Result<Vec<String>, String> {
    let Some(at) = value.find("var(") else {
        return Ok(vec![value.to_string()]);
    };
    let too_many = || {
        format!("`var()` here can become more than {MAX_VAR_CHOICES} values, or goes round in a circle. Write the value itself")
    };
    if depth > 12 {
        return Err(too_many());
    }
    let after = &value[at + 4..];
    let close = find_matching_paren(after).ok_or("`var(` is not closed")?;
    let (name, fallback) = split_first_top_comma(&after[..close]);
    let name = name.trim();
    if !name.starts_with("--") {
        return Err("`var()` needs a name that starts with `--`".into());
    }
    let mut set: Vec<&str> = sheet
        .rules
        .iter()
        .flat_map(|r| &r.declarations)
        .filter(|d| d.name == name)
        .map(|d| d.value.as_str())
        .collect();
    if let Some(fallback) = fallback {
        set.push(fallback.trim());
    }
    if set.is_empty() {
        return Err(format!(
            "`{name}` is not set anywhere and `var()` has no fallback"
        ));
    }
    set.sort_unstable();
    set.dedup();
    let mut out = Vec::new();
    for one in set {
        let text = format!("{}{}{}", &value[..at], one, &after[close + 1..]);
        if text.len() > 4096 {
            return Err(too_many());
        }
        out.extend(choices(&text, sheet, depth + 1)?);
        if out.len() > MAX_VAR_CHOICES {
            return Err(too_many());
        }
    }
    Ok(out)
}

/// What can only be checked with the whole sheet at hand: values with
/// `var()`, style hooks, and names of animations.
fn check_values(sheet: &Stylesheet, errors: &mut ProblemBag) {
    let decls = sheet.rules.iter().flat_map(|r| &r.declarations);
    for decl in decls {
        let hook = decl.name.starts_with("--reclogin-");
        if decl.name.starts_with("--") && !hook {
            continue;
        }
        let mut names = Vec::new();
        match &decl.set {
            Some(set) => names.extend(set.iter().cloned()),
            None => match choices(&decl.value, sheet, 0) {
                Err(why) => {
                    errors.push(Problem::new(
                        "css-variable-not-usable",
                        format!("`{}: {}`: {why}.", decl.name, decl.value),
                        decl.line,
                        decl.column,
                    ));
                    continue;
                }
                Ok(all) => {
                    for text in all {
                        let good = if hook {
                            values::hook_ok(&decl.name, &text)
                        } else if let Some(set) = values::read(&decl.name, &text) {
                            names.extend(set);
                            true
                        } else {
                            false
                        };
                        if !good {
                            errors.push(value_problem(
                                &decl.name,
                                &decl.value,
                                &text,
                                decl.line,
                                decl.column,
                            ));
                            break;
                        }
                    }
                }
            },
        }
        for (name, value) in names {
            if name != "animation-name" {
                continue;
            }
            for one in commas(&value) {
                if !matches!(one.as_str(), "none" | "inherit" | "initial" | "unset")
                    && !sheet.keyframes.iter().any(|k| k.name == one)
                {
                    errors.push(Problem::new(
                        "unknown-keyframes",
                        format!("`animation` names `{one}`, but there is no `@keyframes {one}`."),
                        decl.line,
                        decl.column,
                    ));
                }
            }
        }
    }
    for frames in &sheet.keyframes {
        for (name, value) in frames.stops.iter().flat_map(|s| &s.values) {
            if !value.contains("var(") {
                continue;
            }
            let problem = match choices(value, sheet, 0) {
                Err(why) => Some(Problem::new(
                    "css-variable-not-usable",
                    format!("`{name}: {value}` in `@keyframes {}`: {why}.", frames.name),
                    frames.line,
                    frames.column,
                )),
                Ok(all) => all
                    .iter()
                    .find(|v| values::read(name, v).is_none())
                    .map(|v| value_problem(name, value, v, frames.line, frames.column)),
            };
            if let Some(problem) = problem {
                errors.push(problem);
            }
        }
    }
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
                check_node_static(el, &[], None, sheet, w, h, true, errors, warnings);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn check_node_static(
    el: &Element,
    ancestors: &[&Element],
    parent: Option<&ComputedStyle>,
    sheet: &Stylesheet,
    vw: f32,
    vh: f32,
    report_warnings: bool,
    errors: &mut ProblemBag,
    warnings: &mut ProblemBag,
) {
    let mut chain = ancestors.to_vec();
    chain.push(el);
    let env = Env {
        vw,
        vh,
        zoom: 1.0,
        reduced: false,
        root: &BTreeMap::new(),
        open: &BTreeSet::new(),
    };
    let style = resolve_style(&chain, sheet, &env, parent);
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
                    format!(
                        "{what} has `opacity: {op}`; protected slots must have opacity >= 0.85."
                    ),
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
            .var("--reclogin-text")
            .and_then(|v| parse_color(&v))
            .or(style.color);
        let bg = style
            .var("--reclogin-surface")
            .and_then(|v| parse_color(&v))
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
                    Some(&style),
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

fn parse_px_plain(s: &str) -> Option<f32> {
    let s = s.trim();
    if let Some(n) = s.strip_suffix("px") {
        num(n)
    } else if s == "0" {
        Some(0.0)
    } else {
        None
    }
}

fn parse_ratio(s: &str) -> Option<f32> {
    if let Some((a, b)) = s.split_once('/') {
        let top = num(a)?;
        let den = num(b)?;
        (den > 0.0).then_some(top / den)
    } else {
        num(s)
    }
}

/// What the page is shown in: the size of the screen, the state of the login
/// and what the person did on the page.
pub struct Env<'a> {
    pub vw: f32,
    pub vh: f32,
    /// Device pixels for each `px` of the page; the stylesheet is
    /// [`Stylesheet::zoomed`] by it.
    pub zoom: f32,
    /// The person prefers less movement.
    pub reduced: bool,
    /// The `data-*` attributes of the root element.
    pub root: &'a BTreeMap<String, String>,
    /// The `<details>` that are open ([`Element::uid`]).
    pub open: &'a BTreeSet<usize>,
}

pub fn matches_selector(sel: &Selector, chain: &[&Element], env: &Env) -> bool {
    let Some(last_idx) = chain.len().checked_sub(1) else {
        return false;
    };
    let Some(part_idx) = sel.parts.len().checked_sub(1) else {
        return false;
    };
    if !matches_compound(&sel.parts[part_idx].1, chain[last_idx], last_idx == 0, env) {
        return false;
    }
    // Where on the way down the selector up to each part can end, one bit for
    // each element (`MAX_DEPTH` of them at most).
    let mut ends = 0u64;
    for (n, (comb, comp)) in sel.parts.iter().enumerate() {
        let mut now = 0u64;
        for (i, el) in chain.iter().enumerate().take(64) {
            let before = match (n, comb) {
                (0, _) => true,
                (_, Some(Combinator::Child)) => i > 0 && ends & (1 << (i - 1)) != 0,
                _ => ends & ((1 << i) - 1) != 0,
            };
            if before && matches_compound(comp, el, i == 0, env) {
                now |= 1 << i;
            }
        }
        if now == 0 {
            return false;
        }
        ends = now;
    }
    ends & (1 << last_idx.min(63)) != 0
}

fn matches_compound(comp: &CompoundSelector, el: &Element, is_root: bool, env: &Env) -> bool {
    if comp.root && !is_root {
        return false;
    }
    if comp.tag.as_ref().is_some_and(|tag| &el.tag != tag) {
        return false;
    }
    if comp.id.as_deref().is_some_and(|id| el.id() != Some(id)) {
        return false;
    }
    if !comp.classes.iter().all(|cls| el.has_class(cls)) {
        return false;
    }
    comp.attrs.iter().all(|matcher| {
        let val = if el.tag == "details" && matcher.name == "open" {
            env.open.contains(&el.uid).then_some("")
        } else {
            el.attr(&matcher.name).or_else(|| {
                is_root
                    .then(|| env.root.get(&matcher.name).map(String::as_str))
                    .flatten()
            })
        };
        let Some(val) = val else {
            return false;
        };
        let want = matcher.value.as_deref().unwrap_or("");
        match matcher.op {
            AttrOp::Exists => true,
            AttrOp::Equals => val == want,
            AttrOp::ContainsWord => val.split_whitespace().any(|tok| tok == want),
            AttrOp::Prefix => !want.is_empty() && val.starts_with(want),
        }
    })
}

// ---------------------------------------------------------------------------
// Computed style & custom-property resolution

#[derive(Debug, Clone, Default)]
pub struct ComputedStyle {
    /// Longhands with their final values, `var()` filled in.
    pub raw: BTreeMap<String, String>,
    pub vars: BTreeMap<String, String>,
    pub display: Option<String>,
    pub visibility: Option<String>,
    pub opacity: Option<f32>,
    pub pointer_events: Option<String>,
    pub color: Option<Rgba>,
    pub background_color: Option<Rgba>,
    pub font_size: Option<f32>,
    /// Text and rows run from right to left (`dir`).
    pub rtl: bool,
    /// The `lang` of the text.
    pub lang: Option<String>,
}

impl ComputedStyle {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.raw.get(name).map(String::as_str)
    }

    pub fn is(&self, name: &str, value: &str) -> bool {
        self.get(name) == Some(value)
    }

    /// The value of a custom property, `var()` filled in.
    pub fn var(&self, name: &str) -> Option<String> {
        self.vars.get(name).map(|v| resolve_vars(v, &self.vars, 0))
    }

    /// The `transform` of the element.
    pub fn offset(&self, vw: f32, vh: f32) -> motion::Offset {
        self.get("transform")
            .and_then(|v| motion::offset(v, self.font_size.unwrap_or(16.0), vw, vh))
            .unwrap_or_default()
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
    "text-decoration",
    "text-transform",
    "white-space",
    "visibility",
    "pointer-events",
];

/// What elements look like before the page's CSS: all of it is in the guide.
fn first_style(tag: &str) -> &'static [(&'static str, &'static str)] {
    match tag {
        "strong" | "b" => &[("font-weight", "700")],
        "em" | "i" => &[("font-style", "italic")],
        "th" => &[("font-weight", "700"), ("text-align", "center")],
        "caption" => &[("text-align", "center")],
        "pre" => &[("white-space", "pre")],
        "a" => &[("text-decoration", "underline")],
        _ => &[],
    }
}

/// A declaration that applies: `!important`, specificity, place in the file.
type Matched<'a> = (bool, (u32, u32, u32), usize, &'a Declaration);

pub fn resolve_style(
    chain: &[&Element],
    sheet: &Stylesheet,
    env: &Env,
    parent: Option<&ComputedStyle>,
) -> ComputedStyle {
    let (vw, vh) = (env.vw, env.vh);
    let parent_fs = parent.and_then(|p| p.font_size).unwrap_or(16.0 * env.zoom);
    let mut vars = parent.map(|p| p.vars.clone()).unwrap_or_default();
    let mut raw: BTreeMap<String, String> = BTreeMap::new();
    if let Some(p) = parent {
        for prop in INHERITED_PROPS {
            if let Some(v) = p.raw.get(*prop) {
                raw.insert((*prop).to_string(), v.clone());
            }
        }
        // A length in `em` or `%` is that of the element that set it.
        for prop in ["letter-spacing", "line-height"] {
            let Some(v) = raw.get(prop) else { continue };
            let own = p.font_size.unwrap_or(16.0);
            let px = match v.strip_suffix('%') {
                Some(share) => num(share).map(|n| n / 100.0 * own),
                None if v.contains("em") => parse_length_px(v, own, vw, vh),
                None => None,
            };
            if let Some(px) = px {
                raw.insert(prop.to_string(), format!("{px}px"));
            }
        }
    }
    let el = chain.last();
    for (name, value) in el.map_or(&[][..], |el| first_style(&el.tag)) {
        raw.insert((*name).to_string(), (*value).to_string());
    }
    // An `<img>` without a size in CSS has the one of its attributes.
    if let Some(el) = el.filter(|el| el.tag == "img") {
        for side in ["width", "height"] {
            if let Some(n) = el.attr(side) {
                let n = num(n).map_or(0.0, |n| n * env.zoom);
                raw.insert(side.to_string(), format!("{n}px"));
            }
        }
    }
    let rtl = match el.and_then(|el| el.attr("dir")) {
        Some("rtl") => true,
        Some("ltr") => false,
        Some("auto") => el.is_some_and(|el| el.first_strong_rtl().unwrap_or(false)),
        _ => parent.is_some_and(|p| p.rtl),
    };

    let mut matched: Vec<Matched> = Vec::new();
    for rule in &sheet.rules {
        if rule
            .media
            .as_ref()
            .is_some_and(|mq| !mq.matches(vw / env.zoom, vh / env.zoom, env.reduced))
        {
            continue;
        }
        let best = rule
            .selectors
            .iter()
            .filter(|sel| matches_selector(sel, chain, env))
            .map(|sel| sel.specificity)
            .max();
        if let Some(spec) = best {
            for decl in &rule.declarations {
                matched.push((decl.important, spec, rule.order, decl));
            }
        }
    }
    matched.sort_by_key(|(important, spec, ord, _)| (*important, *spec, *ord));

    for (.., decl) in &matched {
        if decl.name.starts_with("--") {
            vars.insert(decl.name.clone(), decl.value.clone());
        }
    }
    for (.., decl) in &matched {
        if decl.name.starts_with("--") {
            continue;
        }
        let filled;
        let set = match &decl.set {
            Some(set) => set,
            None => match values::read(&decl.name, &resolve_vars(&decl.value, &vars, 0)) {
                Some(set) => {
                    filled = set;
                    &filled
                }
                None => continue,
            },
        };
        for (name, value) in set {
            let above = match value.as_str() {
                "inherit" => parent.and_then(|p| p.raw.get(name)),
                "unset" if INHERITED_PROPS.contains(&name.as_str()) => {
                    parent.and_then(|p| p.raw.get(name))
                }
                "currentcolor" if name == "color" => parent.and_then(|p| p.raw.get(name)),
                "initial" | "unset" => None,
                _ => Some(value),
            };
            match above {
                Some(v) => {
                    raw.insert(name.clone(), v.clone());
                }
                None => {
                    raw.remove(name);
                }
            }
        }
    }

    // From here on every value is the final one.
    let font_size = raw
        .get("font-size")
        .and_then(|s| match s.strip_suffix('%') {
            Some(share) => num(share).map(|n| n / 100.0 * parent_fs),
            None => parse_length_px(s, parent_fs, vw, vh),
        })
        .or((env.zoom != 1.0).then_some(parent_fs));
    if let Some(px) = font_size {
        raw.insert("font-size".into(), format!("{px}px"));
    }
    let ink = raw.get("color").cloned();
    for (name, value) in raw.iter_mut() {
        if value == "currentcolor" && name != "color" {
            *value = ink.clone().unwrap_or("#ffffff".into());
        }
    }
    let word = |name: &str| raw.get(name).cloned();
    ComputedStyle {
        display: word("display"),
        visibility: word("visibility"),
        opacity: raw.get("opacity").and_then(|v| values::opacity(v)),
        pointer_events: word("pointer-events"),
        color: raw.get("color").and_then(|s| parse_color(s)),
        background_color: raw.get("background-color").and_then(|s| parse_color(s)),
        font_size,
        rtl,
        lang: el
            .and_then(|el| el.attr("lang"))
            .map(str::to_string)
            .or_else(|| parent.and_then(|p| p.lang.clone())),
        raw,
        vars,
    }
}

pub fn resolve_vars(input: &str, vars: &BTreeMap<String, String>, depth: usize) -> String {
    if depth > 12 || input.len() > 4096 || !input.contains("var(") {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find("var(") {
        out.push_str(&rest[..idx]);
        let after = &rest[idx + 4..];
        let Some(close) = find_matching_paren(after) else {
            out.push_str(&rest[idx..]);
            return out;
        };
        let (var_name, fallback) = split_first_top_comma(&after[..close]);
        if let Some(val) = vars.get(var_name.trim()) {
            out.push_str(&resolve_vars(val, vars, depth + 1));
        } else if let Some(fb) = fallback {
            out.push_str(&resolve_vars(fb.trim(), vars, depth + 1));
        }
        if out.len() > 4096 {
            return out;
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

/// A plain CSS number: digits, one dot, an exponent. Nothing else that Rust
/// would read as one (`inf`, `nan`).
pub fn num(s: &str) -> Option<f32> {
    let s = s.trim();
    let first = s.trim_start_matches(['-', '+']);
    if !first.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
        return None;
    }
    s.parse::<f32>().ok().filter(|n| n.is_finite())
}

/// `value` with every length in `px` or `rem` as `by` times as many pixels.
fn zoom_lengths(value: &str, by: f32) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(c) = rest.chars().next() {
        let after = &rest[c.len_utf8()..];
        let name = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_');
        let taken = if c == '"' {
            // The name of a picture.
            after.find('"').map_or(rest.len(), |i| i + 2)
        } else if c.is_ascii_digit() || c == '.' {
            let end = rest
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '.')
                .unwrap_or(rest.len());
            let word = &rest[..end];
            let px = word
                .strip_suffix("px")
                .and_then(num)
                .or_else(|| word.strip_suffix("rem").and_then(num).map(|n| n * 16.0));
            if let Some(px) = px {
                out.push_str(&format!("{}px", px * by));
                rest = &rest[end..];
                continue;
            }
            end
        } else if c.is_alphabetic() || c == '#' || c == '_' || rest.starts_with("--") {
            c.len_utf8() + after.find(|c| !name(c)).unwrap_or(after.len())
        } else {
            c.len_utf8()
        };
        out.push_str(&rest[..taken]);
        rest = &rest[taken..];
    }
    out
}

/// A length in pixels: a unit, `0`, or a sum of these. Text in lower case.
pub fn parse_length_px(raw: &str, font_size: f32, vw: f32, vh: f32) -> Option<f32> {
    let s = raw.trim();
    if s == "0" {
        return Some(0.0);
    }
    if ["calc", "min", "max", "clamp"]
        .iter()
        .any(|f| call(s, f).is_some())
    {
        let mut sum = Sum {
            s,
            font_size,
            vw,
            vh,
            depth: 0,
        };
        let (value, is_length) = sum.atom()?;
        return (sum.s.trim().is_empty() && (is_length || value == 0.0) && value.is_finite())
            .then_some(value);
    }
    let split = s
        .find(|c: char| c.is_ascii_alphabetic() && c != 'e')
        .or_else(|| s.find("em"))?;
    // `1e3px`: the `e` belongs to the number; `1em`: it does not.
    let split = if s[..split].ends_with('e') {
        split - 1
    } else {
        split
    };
    let (n, unit) = s.split_at(split);
    let per = match unit {
        "px" => 1.0,
        "rem" => 16.0,
        "em" => font_size,
        "vw" | "cqw" => vw / 100.0,
        "vh" | "cqh" => vh / 100.0,
        "vmin" => vw.min(vh) / 100.0,
        "vmax" => vw.max(vh) / 100.0,
        _ => return None,
    };
    num(n).map(|n| n * per)
}

/// Reads `calc()` and its kind: a value and whether it is a length.
struct Sum<'a> {
    s: &'a str,
    font_size: f32,
    vw: f32,
    vh: f32,
    depth: usize,
}

impl Sum<'_> {
    fn eat(&mut self, c: char) -> bool {
        self.s = self.s.trim_start();
        match self.s.strip_prefix(c) {
            Some(rest) => {
                self.s = rest;
                true
            }
            None => false,
        }
    }

    fn sum(&mut self) -> Option<(f32, bool)> {
        let mut left = self.product()?;
        loop {
            let minus = if self.eat('+') {
                false
            } else if self.eat('-') {
                true
            } else {
                return Some(left);
            };
            let right = self.product()?;
            if left.1 != right.1 {
                return None;
            }
            left.0 += if minus { -right.0 } else { right.0 };
        }
    }

    fn product(&mut self) -> Option<(f32, bool)> {
        let mut left = self.atom()?;
        loop {
            if self.eat('*') {
                let right = self.atom()?;
                if left.1 && right.1 {
                    return None;
                }
                left = (left.0 * right.0, left.1 || right.1);
            } else if self.eat('/') {
                let right = self.atom()?;
                if right.1 || right.0 == 0.0 {
                    return None;
                }
                left.0 /= right.0;
            } else {
                return Some(left);
            }
        }
    }

    fn list(&mut self) -> Option<Vec<(f32, bool)>> {
        let mut out = vec![self.sum()?];
        while self.eat(',') {
            out.push(self.sum()?);
        }
        let kind = out[0].1;
        (self.eat(')') && out.iter().all(|v| v.1 == kind)).then_some(out)
    }

    fn atom(&mut self) -> Option<(f32, bool)> {
        self.depth += 1;
        if self.depth > 200 {
            return None;
        }
        self.s = self.s.trim_start();
        let name_end = self
            .s
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(self.s.len());
        if self.s[name_end..].starts_with('(') {
            let name = &self.s[..name_end];
            let name = match name {
                "calc" | "" => "calc",
                "min" | "max" | "clamp" => name,
                _ => return None,
            }
            .to_string();
            self.s = &self.s[name_end + 1..];
            let all = self.list()?;
            let kind = all[0].1;
            let values = all.iter().map(|v| v.0);
            let value = match (name.as_str(), all.len()) {
                ("calc", 1) => all[0].0,
                ("min", _) => values.reduce(f32::min)?,
                ("max", _) => values.reduce(f32::max)?,
                // As CSS says: the smallest wins over the largest.
                ("clamp", 3) => all[1].0.min(all[2].0).max(all[0].0),
                _ => return None,
            };
            return Some((value, kind));
        }
        let mut end = 0;
        for (i, c) in self.s.char_indices() {
            let sign = matches!(c, '-' | '+') && (i == 0 || self.s[..i].ends_with('e'));
            if !(c.is_ascii_alphanumeric() || c == '.' || sign) {
                break;
            }
            end = i + c.len_utf8();
        }
        let (word, rest) = self.s.split_at(end);
        self.s = rest;
        match num(word).filter(|_| !word.ends_with(|c: char| c.is_ascii_alphabetic())) {
            Some(n) => Some((n, false)),
            None => parse_length_px(word, self.font_size, self.vw, self.vh).map(|v| (v, true)),
        }
    }
}

pub fn parse_color(raw: &str) -> Option<Rgba> {
    let s = raw.trim().to_ascii_lowercase();
    if s == "transparent" {
        return Some(Rgba::TRANSPARENT);
    }
    if let Some(hex) = s.strip_prefix('#').filter(|h| h.is_ascii()) {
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
        if !(vals.len() == 3 || (vals.len() == 4 && alpha_part.is_none())) {
            return None;
        }
        let chan = |v: &str| -> Option<u8> {
            if let Some(p) = v.strip_suffix('%') {
                Some((num(p)?.clamp(0.0, 100.0) * 2.55).round() as u8)
            } else {
                Some(num(v)?.clamp(0.0, 255.0).round() as u8)
            }
        };
        let a_str = alpha_part.or_else(|| vals.get(3).copied());
        let a = match a_str {
            Some(v) => {
                if let Some(p) = v.strip_suffix('%') {
                    (num(p)?.clamp(0.0, 100.0) * 2.55).round() as u8
                } else {
                    (num(v)?.clamp(0.0, 1.0) * 255.0).round() as u8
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
        if !(vals.len() == 3 || (vals.len() == 4 && alpha_part.is_none())) {
            return None;
        }
        let h = num(vals[0].trim_end_matches("deg"))?.rem_euclid(360.0);
        let sat = num(vals[1].strip_suffix('%')?)?.clamp(0.0, 100.0) / 100.0;
        let lig = num(vals[2].strip_suffix('%')?)?.clamp(0.0, 100.0) / 100.0;
        let a = match alpha_part.or_else(|| vals.get(3).copied()) {
            Some(v) => (values::opacity(v)? * 255.0).round() as u8,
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
    let at = COLOR_NAMES
        .binary_search_by(|(name, _)| (*name).cmp(s))
        .ok()?;
    let [_, r, g, b] = COLOR_NAMES[at].1.to_be_bytes();
    Some(Rgba::rgb(r, g, b))
}

/// The colour names of CSS, in order.
#[rustfmt::skip]
const COLOR_NAMES: &[(&str, u32)] = &[
    ("aliceblue", 0xf0f8ff), ("antiquewhite", 0xfaebd7), ("aqua", 0x00ffff),
    ("aquamarine", 0x7fffd4), ("azure", 0xf0ffff), ("beige", 0xf5f5dc), ("bisque", 0xffe4c4),
    ("black", 0x000000), ("blanchedalmond", 0xffebcd), ("blue", 0x0000ff), ("blueviolet", 0x8a2be2),
    ("brown", 0xa52a2a), ("burlywood", 0xdeb887), ("cadetblue", 0x5f9ea0), ("chartreuse", 0x7fff00),
    ("chocolate", 0xd2691e), ("coral", 0xff7f50), ("cornflowerblue", 0x6495ed),
    ("cornsilk", 0xfff8dc), ("crimson", 0xdc143c), ("cyan", 0x00ffff), ("darkblue", 0x00008b),
    ("darkcyan", 0x008b8b), ("darkgoldenrod", 0xb8860b), ("darkgray", 0xa9a9a9),
    ("darkgreen", 0x006400), ("darkgrey", 0xa9a9a9), ("darkkhaki", 0xbdb76b),
    ("darkmagenta", 0x8b008b), ("darkolivegreen", 0x556b2f), ("darkorange", 0xff8c00),
    ("darkorchid", 0x9932cc), ("darkred", 0x8b0000), ("darksalmon", 0xe9967a),
    ("darkseagreen", 0x8fbc8f), ("darkslateblue", 0x483d8b), ("darkslategray", 0x2f4f4f),
    ("darkslategrey", 0x2f4f4f), ("darkturquoise", 0x00ced1), ("darkviolet", 0x9400d3),
    ("deeppink", 0xff1493), ("deepskyblue", 0x00bfff), ("dimgray", 0x696969), ("dimgrey", 0x696969),
    ("dodgerblue", 0x1e90ff), ("firebrick", 0xb22222), ("floralwhite", 0xfffaf0),
    ("forestgreen", 0x228b22), ("fuchsia", 0xff00ff), ("gainsboro", 0xdcdcdc),
    ("ghostwhite", 0xf8f8ff), ("gold", 0xffd700), ("goldenrod", 0xdaa520), ("gray", 0x808080),
    ("green", 0x008000), ("greenyellow", 0xadff2f), ("grey", 0x808080), ("honeydew", 0xf0fff0),
    ("hotpink", 0xff69b4), ("indianred", 0xcd5c5c), ("indigo", 0x4b0082), ("ivory", 0xfffff0),
    ("khaki", 0xf0e68c), ("lavender", 0xe6e6fa), ("lavenderblush", 0xfff0f5),
    ("lawngreen", 0x7cfc00), ("lemonchiffon", 0xfffacd), ("lightblue", 0xadd8e6),
    ("lightcoral", 0xf08080), ("lightcyan", 0xe0ffff), ("lightgoldenrodyellow", 0xfafad2),
    ("lightgray", 0xd3d3d3), ("lightgreen", 0x90ee90), ("lightgrey", 0xd3d3d3),
    ("lightpink", 0xffb6c1), ("lightsalmon", 0xffa07a), ("lightseagreen", 0x20b2aa),
    ("lightskyblue", 0x87cefa), ("lightslategray", 0x778899), ("lightslategrey", 0x778899),
    ("lightsteelblue", 0xb0c4de), ("lightyellow", 0xffffe0), ("lime", 0x00ff00),
    ("limegreen", 0x32cd32), ("linen", 0xfaf0e6), ("magenta", 0xff00ff), ("maroon", 0x800000),
    ("mediumaquamarine", 0x66cdaa), ("mediumblue", 0x0000cd), ("mediumorchid", 0xba55d3),
    ("mediumpurple", 0x9370db), ("mediumseagreen", 0x3cb371), ("mediumslateblue", 0x7b68ee),
    ("mediumspringgreen", 0x00fa9a), ("mediumturquoise", 0x48d1cc), ("mediumvioletred", 0xc71585),
    ("midnightblue", 0x191970), ("mintcream", 0xf5fffa), ("mistyrose", 0xffe4e1),
    ("moccasin", 0xffe4b5), ("navajowhite", 0xffdead), ("navy", 0x000080), ("oldlace", 0xfdf5e6),
    ("olive", 0x808000), ("olivedrab", 0x6b8e23), ("orange", 0xffa500), ("orangered", 0xff4500),
    ("orchid", 0xda70d6), ("palegoldenrod", 0xeee8aa), ("palegreen", 0x98fb98),
    ("paleturquoise", 0xafeeee), ("palevioletred", 0xdb7093), ("papayawhip", 0xffefd5),
    ("peachpuff", 0xffdab9), ("peru", 0xcd853f), ("pink", 0xffc0cb), ("plum", 0xdda0dd),
    ("powderblue", 0xb0e0e6), ("purple", 0x800080), ("rebeccapurple", 0x663399), ("red", 0xff0000),
    ("rosybrown", 0xbc8f8f), ("royalblue", 0x4169e1), ("saddlebrown", 0x8b4513),
    ("salmon", 0xfa8072), ("sandybrown", 0xf4a460), ("seagreen", 0x2e8b57), ("seashell", 0xfff5ee),
    ("sienna", 0xa0522d), ("silver", 0xc0c0c0), ("skyblue", 0x87ceeb), ("slateblue", 0x6a5acd),
    ("slategray", 0x708090), ("slategrey", 0x708090), ("snow", 0xfffafa), ("springgreen", 0x00ff7f),
    ("steelblue", 0x4682b4), ("tan", 0xd2b48c), ("teal", 0x008080), ("thistle", 0xd8bfd8),
    ("tomato", 0xff6347), ("turquoise", 0x40e0d0), ("violet", 0xee82ee), ("wheat", 0xf5deb3),
    ("white", 0xffffff), ("whitesmoke", 0xf5f5f5), ("yellow", 0xffff00), ("yellowgreen", 0x9acd32),
];
