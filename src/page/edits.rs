//! Atomic, all-or-nothing edits for Agent Page HTML and CSS (A7, I2).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::spec::MAX_EDITS;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditFile {
    Html,
    Css,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesignEdit {
    pub file: EditFile,
    pub old: String,
    pub new: String,
    #[serde(default)]
    pub all: bool,
}

/// Apply `edits` atomically to `(html, css)`.
///
/// Every edit is validated against the evolving draft first; if any edit has an
/// empty `old`, matches zero times, or matches more than once without
/// `all: true`, nothing is changed and every failing edit is returned keyed by
/// `edits.<index>`.
pub fn apply_edits(
    html: &str,
    css: &str,
    edits: &[DesignEdit],
) -> Result<(String, String), BTreeMap<String, String>> {
    let mut errors = BTreeMap::new();
    if edits.is_empty() {
        errors.insert(
            "edits".to_string(),
            "At least one edit is required.".to_string(),
        );
        return Err(errors);
    }
    if edits.len() > MAX_EDITS {
        errors.insert(
            "edits".to_string(),
            format!(
                "Too many edits ({}); at most {MAX_EDITS} are allowed per call.",
                edits.len()
            ),
        );
        return Err(errors);
    }
    let mut next_html = html.to_string();
    let mut next_css = css.to_string();

    for (idx, edit) in edits.iter().enumerate() {
        let key = format!("edits.{idx}");
        if edit.old.is_empty() {
            errors.insert(key, "Edit `old` text must not be empty.".to_string());
            continue;
        }
        let target = match edit.file {
            EditFile::Html => &mut next_html,
            EditFile::Css => &mut next_css,
        };
        let count = target.matches(&edit.old).count();
        if count == 0 {
            errors.insert(
                key,
                format!(
                    "The `old` text was not found in {:?}. Read the current design first and match exact text.",
                    edit.file
                ),
            );
            continue;
        }
        if count > 1 && !edit.all {
            errors.insert(
                key,
                format!(
                    "The `old` text matched {count} places in {:?}. Provide more surrounding context or set `all: true`.",
                    edit.file
                ),
            );
            continue;
        }
        if edit.all {
            *target = target.replace(&edit.old, &edit.new);
        } else {
            *target = target.replacen(&edit.old, &edit.new, 1);
        }
    }

    if errors.is_empty() {
        Ok((next_html, next_css))
    } else {
        Err(errors)
    }
}
