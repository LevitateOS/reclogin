//! CSS tokens, read as the CSS syntax standard says: comments, strings,
//! `url(...)` and escapes (`\75rl(` is `url(`).
//!
//! Every rule in [`super::css`] looks at decoded tokens, so an escape can
//! never carry a word past a check. A decoded name or string that holds a
//! character no supported value can hold is an error here.

use super::diagnostics::{line_col, Problem, ProblemBag};

#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    Ident(String),
    /// A name directly followed by `(`; in lower case.
    Function(String),
    /// `@name`, in lower case.
    At(String),
    /// `#name`.
    Hash(String),
    Str(String),
    /// `url(...)`, with or without quotes.
    Url(String),
    /// A number with its unit (`12px`, `50%`, `1.5`), in lower case.
    Number(String),
    /// Any other character.
    Delim(char),
    White,
}

#[derive(Debug, Clone)]
pub struct Token {
    pub tok: Tok,
    /// Byte offset in the source.
    pub at: usize,
}

struct Reader<'a> {
    src: &'a str,
    chars: Vec<(usize, char)>,
    i: usize,
}

fn name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || !c.is_ascii()
}

fn name_char(c: char) -> bool {
    name_start(c) || c.is_ascii_digit() || c == '-'
}

impl Reader<'_> {
    fn peek(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.i + ahead).map(|(_, c)| *c)
    }

    fn at(&self) -> usize {
        self.chars.get(self.i).map_or(self.src.len(), |(at, _)| *at)
    }

    fn escape_here(&self, ahead: usize) -> bool {
        self.peek(ahead) == Some('\\')
            && !matches!(self.peek(ahead + 1), None | Some('\n' | '\r' | '\x0c'))
    }

    /// The character an escape stands for; `i` is on the backslash.
    fn escape(&mut self) -> char {
        self.i += 1;
        let mut value = 0u32;
        let mut digits = 0;
        while digits < 6 {
            let Some(d) = self.peek(0).and_then(|c| c.to_digit(16)) else {
                break;
            };
            value = value * 16 + d;
            digits += 1;
            self.i += 1;
        }
        if digits == 0 {
            let c = self.peek(0).unwrap_or('\u{fffd}');
            self.i += 1;
            return c;
        }
        // One white space after the digits belongs to the escape.
        if self.peek(0) == Some('\r') && self.peek(1) == Some('\n') {
            self.i += 2;
        } else if self.peek(0).is_some_and(|c| c.is_ascii_whitespace()) {
            self.i += 1;
        }
        match char::from_u32(value) {
            Some('\0') | None => '\u{fffd}',
            Some(c) => c,
        }
    }

    fn starts_name(&self, ahead: usize) -> bool {
        match self.peek(ahead) {
            Some('-') => {
                self.peek(ahead + 1)
                    .is_some_and(|c| name_start(c) || c == '-')
                    || self.escape_here(ahead + 1)
            }
            Some(c) => name_start(c) || self.escape_here(ahead),
            None => false,
        }
    }

    fn name(&mut self) -> String {
        let mut out = String::new();
        loop {
            match self.peek(0) {
                Some(c) if name_char(c) => {
                    out.push(c);
                    self.i += 1;
                }
                Some('\\') if self.escape_here(0) => out.push(self.escape()),
                _ => return out,
            }
        }
    }

    fn starts_number(&self) -> bool {
        let digit = |n: usize| self.peek(n).is_some_and(|c| c.is_ascii_digit());
        match self.peek(0) {
            Some('+' | '-') => digit(1) || (self.peek(1) == Some('.') && digit(2)),
            Some('.') => digit(1),
            Some(c) => c.is_ascii_digit(),
            None => false,
        }
    }

    fn number(&mut self) -> String {
        let mut out = String::new();
        if let Some(c @ ('+' | '-')) = self.peek(0) {
            if c == '-' {
                out.push(c);
            }
            self.i += 1;
        }
        let mut dot = false;
        while let Some(c) = self.peek(0) {
            let next_digit = self.peek(1).is_some_and(|c| c.is_ascii_digit());
            if c.is_ascii_digit() || (c == '.' && !dot && next_digit) {
                dot |= c == '.';
                out.push(c);
                self.i += 1;
            } else {
                break;
            }
        }
        if matches!(self.peek(0), Some('e' | 'E')) {
            let digit = |n: usize| self.peek(n).is_some_and(|c| c.is_ascii_digit());
            if digit(1) || (matches!(self.peek(1), Some('+' | '-')) && digit(2)) {
                out.push('e');
                self.i += 1;
                if let Some(c @ ('+' | '-')) = self.peek(0) {
                    out.push(c);
                    self.i += 1;
                }
                while let Some(c) = self.peek(0).filter(char::is_ascii_digit) {
                    out.push(c);
                    self.i += 1;
                }
            }
        }
        if self.peek(0) == Some('%') {
            out.push('%');
            self.i += 1;
        } else if self.starts_name(0) {
            out.push_str(&self.name().to_ascii_lowercase());
        }
        out
    }

    /// The text of a string; `i` is on the opening quote. `None`: it has no
    /// closing quote on its line.
    fn string(&mut self) -> Option<String> {
        let quote = self.peek(0)?;
        self.i += 1;
        let mut out = String::new();
        loop {
            match self.peek(0)? {
                c if c == quote => {
                    self.i += 1;
                    return Some(out);
                }
                '\n' | '\r' | '\x0c' => return None,
                '\\' => match self.peek(1) {
                    None => return None,
                    // A line break after a backslash is left out.
                    Some('\r') if self.peek(2) == Some('\n') => self.i += 3,
                    Some('\n' | '\r' | '\x0c') => self.i += 2,
                    Some(_) => out.push(self.escape()),
                },
                c => {
                    out.push(c);
                    self.i += 1;
                }
            }
        }
    }

    fn skip_white(&mut self) {
        while self.peek(0).is_some_and(|c| c.is_ascii_whitespace()) {
            self.i += 1;
        }
    }

    /// The address of `url(`; `i` is after the bracket.
    fn url(&mut self) -> Option<String> {
        self.skip_white();
        if matches!(self.peek(0), Some('"' | '\'')) {
            let text = self.string()?;
            self.skip_white();
            if self.peek(0) != Some(')') {
                return None;
            }
            self.i += 1;
            return Some(text);
        }
        let mut out = String::new();
        loop {
            match self.peek(0)? {
                ')' => {
                    self.i += 1;
                    return Some(out);
                }
                c if c.is_ascii_whitespace() => {
                    self.skip_white();
                    if self.peek(0) != Some(')') {
                        return None;
                    }
                }
                '"' | '\'' | '(' => return None,
                '\\' if self.escape_here(0) => out.push(self.escape()),
                '\\' => return None,
                c if c.is_control() => return None,
                c => {
                    out.push(c);
                    self.i += 1;
                }
            }
        }
    }
}

/// Read `src` as CSS tokens. What cannot be read is reported and left out.
pub fn tokenize(src: &str, errors: &mut ProblemBag) -> Vec<Token> {
    let mut r = Reader {
        src,
        chars: src.char_indices().collect(),
        i: 0,
    };
    let mut out: Vec<Token> = Vec::new();
    let mut fail = |at: usize, code: &str, text: String| {
        let (line, col) = line_col(src, at);
        errors.push(Problem::new(code, text, line, col));
    };
    while let Some(c) = r.peek(0) {
        let at = r.at();
        let tok = if c == '/' && r.peek(1) == Some('*') {
            r.i += 2;
            loop {
                match r.peek(0) {
                    None => {
                        fail(
                            at,
                            "unclosed-comment",
                            "CSS comment `/*` is missing its closing `*/`.".into(),
                        );
                        break;
                    }
                    Some('*') if r.peek(1) == Some('/') => {
                        r.i += 2;
                        break;
                    }
                    Some(_) => r.i += 1,
                }
            }
            continue;
        } else if c.is_ascii_whitespace() {
            r.skip_white();
            Tok::White
        } else if c == '"' || c == '\'' {
            match r.string() {
                Some(text) => Tok::Str(text),
                None => {
                    fail(
                        at,
                        "unclosed-string",
                        "CSS string is missing its closing quote on the same line.".into(),
                    );
                    continue;
                }
            }
        } else if r.starts_number() {
            Tok::Number(r.number())
        } else if r.starts_name(0) {
            let name = r.name();
            if r.peek(0) == Some('(') {
                r.i += 1;
                let lower = name.to_ascii_lowercase();
                if lower == "url" {
                    match r.url() {
                        Some(address) => Tok::Url(address),
                        None => {
                            fail(
                                at,
                                "malformed-url",
                                "`url(` cannot be read. Write `url(\"brand/<file>\")` or `url(\"assets/<file>\")`.".into(),
                            );
                            continue;
                        }
                    }
                } else {
                    Tok::Function(lower)
                }
            } else {
                Tok::Ident(name)
            }
        } else if c == '#' && (r.peek(1).is_some_and(name_char) || r.escape_here(1)) {
            r.i += 1;
            Tok::Hash(r.name())
        } else if c == '@' && r.starts_name(1) {
            r.i += 1;
            Tok::At(r.name().to_ascii_lowercase())
        } else {
            r.i += 1;
            Tok::Delim(c)
        };
        out.push(Token { tok, at });
    }
    out
}

/// Tokens of a value as text in one form: names in lower case (custom
/// property names keep theirs), strings and addresses in double quotes, one
/// space for white space. `Err` is what stands in the way.
pub fn value_text(tokens: &[Token]) -> Result<String, String> {
    let plain = |name: &str| name.chars().all(name_char);
    let mut out = String::new();
    for token in tokens {
        match &token.tok {
            Tok::Ident(name) | Tok::Function(name) => {
                if !plain(name) {
                    return Err(format!("`{name}` is not a name any supported value has"));
                }
                if name.starts_with("--") {
                    out.push_str(name);
                } else {
                    out.push_str(&name.to_ascii_lowercase());
                }
                if matches!(token.tok, Tok::Function(_)) {
                    out.push('(');
                }
            }
            Tok::Hash(name) => {
                if !plain(name) {
                    return Err(format!("`#{name}` is not a colour"));
                }
                out.push('#');
                out.push_str(&name.to_ascii_lowercase());
            }
            Tok::Str(text) | Tok::Url(text) => {
                if text
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '"' | '\\' | '(' | ')'))
                {
                    return Err("a string in it holds a quote, a bracket, a backslash or a control character".into());
                }
                let url = matches!(token.tok, Tok::Url(_));
                out.push_str(if url { "url(\"" } else { "\"" });
                out.push_str(text);
                out.push_str(if url { "\")" } else { "\"" });
            }
            Tok::Number(text) => {
                if !text
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '%'))
                {
                    return Err(format!("`{text}` is not a number with a unit"));
                }
                out.push_str(text);
            }
            Tok::At(name) => return Err(format!("`@{name}` does not belong in a value")),
            Tok::Delim(c @ (',' | '(' | ')' | '/' | '+' | '*' | '-')) => out.push(*c),
            Tok::Delim(c) => return Err(format!("`{c}` does not belong in a value")),
            Tok::White => out.push(' '),
        }
    }
    Ok(out.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// Split at `sep` where no bracket or quote is open.
fn split_top(s: &str, sep: impl Fn(char) -> bool) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut depth = 0usize;
    let mut quoted = false;
    for ch in s.chars() {
        match ch {
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth = depth.saturating_sub(1),
            c if !quoted && depth == 0 && sep(c) => {
                out.push(String::new());
                continue;
            }
            _ => {}
        }
        if let Some(last) = out.last_mut() {
            last.push(ch);
        }
    }
    out.into_iter().map(|p| p.trim().to_string()).collect()
}

/// The parts of a value between commas.
pub fn commas(s: &str) -> Vec<String> {
    split_top(s, |c| c == ',')
}

/// The words of a value; `/` is a word of its own.
pub fn words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in split_top(s, |c| c == ' ') {
        if part.is_empty() {
            continue;
        }
        let slashed = split_top(&part, |c| c == '/');
        for (i, piece) in slashed.iter().enumerate() {
            if i > 0 {
                out.push("/".into());
            }
            if !piece.is_empty() {
                out.push(piece.clone());
            }
        }
    }
    out
}

/// The inside of `name(...)` when `s` is that whole call.
pub fn call<'a>(s: &'a str, name: &str) -> Option<&'a str> {
    let inner = s.strip_prefix(name)?.strip_prefix('(')?.strip_suffix(')')?;
    let mut depth = 0i32;
    for c in inner.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        if depth < 0 {
            return None;
        }
    }
    Some(inner)
}
