//! Agent Page Standard 0.1 diagnostic types, status enum, and disclosure mark.
//!
//! Every problem carries a stable kebab-case `code`, a plain-language `message`
//! explaining what is wrong and what to do instead, and 1-based `line`/`column`
//! coordinates (`0` when not tied to a single location) — requirements H5, H6,
//! and I1.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Maximum number of problems recorded per category (HTML or CSS) before
/// truncating with a warning (H5).
pub const MAX_ERRORS_PER_CATEGORY: usize = 100;

/// Operation status values defined by Agent Page Standard 0.1 (I1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    Invalid,
    NotFound,
    Forbidden,
    Unauthenticated,
    ChallengeFailed,
    Blocked,
    TryAgainLater,
}

/// AI Content Disclosure for HTML value placed on the agent page root element (7.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Disclosure {
    HumanOnly,
    AiAssisted,
    AiAutonomous,
}

impl Disclosure {
    pub fn as_str(self) -> &'static str {
        match self {
            Disclosure::HumanOnly => "human-only",
            Disclosure::AiAssisted => "ai-assisted",
            Disclosure::AiAutonomous => "ai-autonomous",
        }
    }

    pub fn parse(value: &str) -> Option<Disclosure> {
        match value.trim() {
            "human-only" => Some(Disclosure::HumanOnly),
            "ai-assisted" => Some(Disclosure::AiAssisted),
            "ai-autonomous" => Some(Disclosure::AiAutonomous),
            _ => None,
        }
    }
}

/// A single actionable problem in HTML, CSS, or layout verification (H6).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Problem {
    pub code: String,
    pub message: String,
    pub line: usize,
    pub column: usize,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, serde_json::Value>,
}

impl Problem {
    pub fn new(code: &str, message: impl Into<String>, line: usize, column: usize) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            line,
            column,
            params: BTreeMap::new(),
        }
    }

    pub fn with_param(mut self, key: &str, value: impl Into<serde_json::Value>) -> Self {
        self.params.insert(key.to_string(), value.into());
        self
    }
}

/// Collects all validation problems up to [`MAX_ERRORS_PER_CATEGORY`] (H5).
#[derive(Debug, Default)]
pub struct ProblemBag {
    pub items: Vec<Problem>,
    pub truncated: bool,
}

impl ProblemBag {
    pub fn push(&mut self, problem: Problem) {
        if self.items.len() >= MAX_ERRORS_PER_CATEGORY {
            self.truncated = true;
            return;
        }
        self.items.push(problem);
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// Full check report conforming to Agent Page Standard 0.1 `result.schema.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckReport {
    pub status: Status,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub errors: BTreeMap<String, String>,
    #[serde(default)]
    pub html_errors: Vec<Problem>,
    #[serde(default)]
    pub css_errors: Vec<Problem>,
    #[serde(default)]
    pub warnings: Vec<Problem>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

impl CheckReport {
    pub fn from_bags(
        html_errors: ProblemBag,
        css_errors: ProblemBag,
        mut warnings: ProblemBag,
        mut errors: BTreeMap<String, String>,
    ) -> Self {
        let truncated = html_errors.truncated || css_errors.truncated;
        if html_errors.truncated {
            warnings.push(Problem::new(
                "html-errors-truncated",
                format!(
                    "Stopped listing HTML errors at {MAX_ERRORS_PER_CATEGORY}. Fix these and check again to see any remaining errors."
                ),
                0,
                0,
            ));
        }
        if css_errors.truncated {
            warnings.push(Problem::new(
                "css-errors-truncated",
                format!(
                    "Stopped listing CSS errors at {MAX_ERRORS_PER_CATEGORY}. Fix these and check again to see any remaining errors."
                ),
                0,
                0,
            ));
        }
        if !html_errors.is_empty() && !errors.contains_key("html") {
            errors.insert(
                "html".to_string(),
                format!("{} HTML error(s) found.", html_errors.items.len()),
            );
        }
        if !css_errors.is_empty() && !errors.contains_key("css") {
            errors.insert(
                "css".to_string(),
                format!("{} CSS error(s) found.", css_errors.items.len()),
            );
        }
        let status = if errors.is_empty() && html_errors.is_empty() && css_errors.is_empty() {
            Status::Ok
        } else {
            Status::Invalid
        };
        Self {
            status,
            errors,
            html_errors: html_errors.items,
            css_errors: css_errors.items,
            warnings: warnings.items,
            truncated,
        }
    }

    pub fn is_ok(&self) -> bool {
        self.status == Status::Ok
    }
}

/// Converts a byte offset in `source` into 1-based `(line, column)`.
pub fn line_col(source: &str, byte_offset: usize) -> (usize, usize) {
    let clamped = byte_offset.min(source.len());
    let mut line = 1usize;
    let mut col = 1usize;
    for (idx, ch) in source.char_indices() {
        if idx >= clamped {
            break;
        }
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}
