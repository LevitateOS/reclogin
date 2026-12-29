//! Agent Page Standard 0.1 (`madebyagent.page/standard/0.1`) support for
//! `reclogin`: declarative spec & guide generator, strict HTML/CSS/SVG
//! validators, atomic edits, pure-Rust `taffy` + `tiny-skia` + `cosmic-text` +
//! `resvg` renderer, drawn-page H16 verification, and safe storage/versioning.

pub mod css;
pub mod diagnostics;
pub mod draw;
pub mod edits;
pub mod html;
pub mod layout;
pub mod motion;
pub mod preview;
pub mod render;
pub mod spec;
pub mod storage;
pub mod syntax;
pub mod values;
pub mod verify;

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;

pub use css::Stylesheet;
pub use diagnostics::{CheckReport, Disclosure, Problem, ProblemBag, Status};
pub use edits::{apply_edits, DesignEdit, EditFile};
pub use html::HtmlDoc;
pub use layout::{PageView, Playing};
pub use motion::Moment;
pub use preview::{load_state_file, PreviewPreset};
pub use render::{Drawn, LoadedPage};
pub use spec::{generate_guide, ToolNames, STANDARD_VERSION};
pub use storage::{default_page_dir, PageTarget, SYSTEM_PAGE_DIR, USER_PAGES_DIR};

/// Result of running the full Agent Page check pipeline (HTML + CSS + static H16/P2 + drawn-page H16).
pub struct ValidatedPage {
    pub report: CheckReport,
    pub doc: Option<HtmlDoc>,
    pub sheet: Option<Stylesheet>,
    pub canonical_html: Option<String>,
}

/// Run the full validation pipeline on `(html, css)`.
pub fn check(html_src: &str, css_src: &str, disclosure: Option<Disclosure>) -> ValidatedPage {
    validate(html_src, css_src, disclosure, true)
}

/// `advise`: also look for hidden text, which only gives warnings.
fn validate(
    html_src: &str,
    css_src: &str,
    disclosure: Option<Disclosure>,
    advise: bool,
) -> ValidatedPage {
    let mut html_errors = ProblemBag::default();
    let mut css_errors = ProblemBag::default();
    let mut warnings = ProblemBag::default();
    let errors = BTreeMap::new();

    let doc = html::parse_and_validate(html_src, disclosure, &mut html_errors, &mut warnings);
    let sheet = css::parse_and_validate(css_src, &mut css_errors, &mut warnings);

    if let (Some(d), Some(s)) = (&doc, &sheet) {
        if !verify::too_heavy(d, s, &mut css_errors) {
            css::check_static_rules(d, s, &mut css_errors, &mut warnings);
            verify::verify_drawn(d, s, &mut css_errors, &mut warnings);
        }
        if advise && html_errors.is_empty() && css_errors.is_empty() {
            verify::hidden_text(d, s, &mut warnings);
        }
    }

    let report = CheckReport::from_bags(html_errors, css_errors, warnings, errors);
    let (canonical_html, doc, sheet) = if report.is_ok() {
        let canonical = doc.as_ref().map(html::serialize_canonical);
        (canonical, doc, sheet)
    } else {
        (None, None, None)
    };

    ValidatedPage {
        report,
        doc,
        sheet,
        canonical_html,
    }
}

/// Load and strictly validate an Agent Page from disk. Returns `Ok(None)` if no
/// page is installed in `dir`; returns `Err` if files exist but fail validation
/// (so callers log the reason and fall back immediately to the built-in screen).
pub fn load_and_validate_dir(dir: &Path, brand_dir: &Path) -> Result<Option<LoadedPage>> {
    let Some(files) = storage::load_live(dir)? else {
        return Ok(None);
    };
    let disclosure = files.meta.as_ref().and_then(|m| m.disclosure);
    let checked = validate(&files.html, &files.css, disclosure, false);
    if !checked.report.is_ok() {
        let first = checked
            .report
            .html_errors
            .first()
            .or_else(|| checked.report.css_errors.first())
            .map(|p| format!("{}: {}", p.code, p.message))
            .unwrap_or_else(|| "invalid page".to_string());
        anyhow::bail!("Agent Page in {} failed validation: {first}", dir.display());
    }
    let (Some(doc), Some(sheet)) = (checked.doc, checked.sheet) else {
        anyhow::bail!("Agent Page in {} failed validation", dir.display());
    };
    let sha = storage::content_sha256(&files.html, &files.css);
    Ok(Some(
        LoadedPage::compile(doc, sheet, brand_dir, files.assets_dir.as_deref())
            .with_fingerprint(sha),
    ))
}
