//! On-disk storage for Agent Pages: live system page, per-user pages, version
//! history (H26), and private expiring previews (H24, H25).
//!
//! All paths reject symlinks and path traversal. `reclogind` and
//! `reclogin-greeter` never read `/home/*`: per-user pages live in
//! `/var/lib/reclogin/pages/<user>/`, readable by the unprivileged greeter via
//! Landlock.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::diagnostics::Disclosure;
use super::spec::{MAX_IMAGE_BYTES, MAX_VERSIONS_KEPT, PREVIEW_TTL_SECS, STANDARD_VERSION};

pub const SYSTEM_PAGE_DIR: &str = "/var/lib/reclogin/page";
pub const USER_PAGES_DIR: &str = "/var/lib/reclogin/pages";

/// Path to the shipped default Agent Page inside a brand directory
/// (e.g. `/usr/share/reclogin/page`).
pub fn default_page_dir(brand_dir: &Path) -> PathBuf {
    brand_dir.join("page")
}

/// Where a login page applies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageTarget {
    System,
    User(String),
}

impl PageTarget {
    pub fn parse(raw: &str) -> Result<Self> {
        let s = raw.trim();
        if s == "system" {
            return Ok(PageTarget::System);
        }
        let user = s.strip_prefix("user:").unwrap_or(s);
        validate_username(user)?;
        Ok(PageTarget::User(user.to_string()))
    }

    pub fn label(&self) -> String {
        match self {
            PageTarget::System => "system".to_string(),
            PageTarget::User(u) => format!("user:{u}"),
        }
    }

    pub fn live_dir(&self) -> PathBuf {
        self.live_dir_under(Path::new(SYSTEM_PAGE_DIR), Path::new(USER_PAGES_DIR))
    }

    pub fn live_dir_under(&self, system_dir: &Path, users_dir: &Path) -> PathBuf {
        match self {
            PageTarget::System => system_dir.to_path_buf(),
            PageTarget::User(u) => users_dir.join(u),
        }
    }
}

pub fn validate_username(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || name.starts_with('-')
        || name.starts_with('.')
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    {
        bail!("invalid account name {name:?}");
    }
    Ok(())
}

pub fn validate_id(id: &str, kind: &str) -> Result<()> {
    if id.len() < 4
        || id.len() > 64
        || id.starts_with('-')
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        bail!("invalid {kind} id {id:?}");
    }
    Ok(())
}

/// SHA-256 digest of `(html, css)` in lowercase hex.
pub fn content_sha256(html: &str, css: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(html.as_bytes());
    hasher.update([0u8]);
    hasher.update(css.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Generate a collision-resistant random ID using kernel `getrandom`.
pub fn random_id(prefix: &str) -> String {
    let mut bytes = [0u8; 8];
    let got = unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), bytes.len(), 0) };
    let val = if got == bytes.len() as isize {
        u64::from_le_bytes(bytes)
    } else {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        nanos ^ (u64::from(std::process::id()) << 32)
    };
    let ts = Utc::now().timestamp();
    format!("{prefix}-{ts}-{val:016x}")
}

/// Default private preview directory for the calling user (`$XDG_STATE_HOME` or `~/.local/state`).
pub fn default_preview_dir() -> Result<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME").filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(xdg).join("reclogin/previews"));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(home).join(".local/state/reclogin/previews"));
    }
    bail!("cannot determine preview directory: neither XDG_STATE_HOME nor HOME is set")
}

/// Reject symlinks along a file path before reading or writing.
pub fn reject_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!("refusing symlink at {}", path.display())
        }
        Ok(_) | Err(_) => Ok(()),
    }
}

/// Read a live page directory (`page.html` + `page.css` + optional `meta.json`).
#[derive(Debug, Clone)]
pub struct LoadedFiles {
    pub html: String,
    pub css: String,
    pub meta: Option<LiveMeta>,
    pub assets_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveMeta {
    pub standard: String,
    pub target: String,
    pub version_id: String,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disclosure: Option<Disclosure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_id: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewMeta {
    pub id: String,
    pub standard: String,
    pub target: String,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disclosure: Option<Disclosure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub based_on: Option<String>,
    pub created_at: String,
    pub expires_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assets_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionSummary {
    pub id: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disclosure: Option<Disclosure>,
    pub sha256: String,
}

pub fn load_live(dir: &Path) -> Result<Option<LoadedFiles>> {
    let html_path = dir.join("page.html");
    let css_path = dir.join("page.css");
    if !html_path.exists() && !css_path.exists() {
        return Ok(None);
    }
    reject_symlink(dir)?;
    reject_symlink(&html_path)?;
    reject_symlink(&css_path)?;
    let html = fs::read_to_string(&html_path)
        .with_context(|| format!("reading {}", html_path.display()))?;
    let css =
        fs::read_to_string(&css_path).with_context(|| format!("reading {}", css_path.display()))?;
    let meta_path = dir.join("meta.json");
    let meta = if meta_path.is_file() {
        reject_symlink(&meta_path)?;
        let raw = fs::read_to_string(&meta_path).ok();
        raw.and_then(|s| serde_json::from_str(&s).ok())
    } else {
        None
    };
    let assets_dir = dir.join("assets");
    Ok(Some(LoadedFiles {
        html,
        css,
        meta,
        assets_dir: assets_dir.is_dir().then_some(assets_dir),
    }))
}

/// Save a private preview (mode `0700` dir, `0600` files, H24).
#[allow(clippy::too_many_arguments)]
pub fn save_preview(
    preview_root: &Path,
    target: &PageTarget,
    html: &str,
    css: &str,
    png_bytes: &[u8],
    disclosure: Option<Disclosure>,
    based_on: Option<String>,
    assets_dir: Option<&Path>,
) -> Result<(PreviewMeta, PathBuf)> {
    fs::create_dir_all(preview_root)
        .with_context(|| format!("creating {}", preview_root.display()))?;
    let _ = fs::set_permissions(preview_root, fs::Permissions::from_mode(0o700));
    reject_symlink(preview_root)?;

    let id = random_id("prv");
    let dir = preview_root.join(&id);
    fs::create_dir(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));

    let now = Utc::now();
    let expires = now + Duration::seconds(PREVIEW_TTL_SECS);
    let sha = content_sha256(html, css);

    let copied_assets = if let Some(src_assets) = assets_dir.filter(|p| p.is_dir()) {
        let dst = dir.join("assets");
        copy_safe_assets(src_assets, &dst)?;
        Some(dst)
    } else {
        None
    };

    let meta = PreviewMeta {
        id,
        standard: STANDARD_VERSION.to_string(),
        target: target.label(),
        sha256: sha,
        disclosure,
        based_on,
        created_at: now.to_rfc3339(),
        expires_at: expires.to_rfc3339(),
        assets_dir: copied_assets,
    };

    write_file_mode(&dir.join("page.html"), html.as_bytes(), 0o600)?;
    write_file_mode(&dir.join("page.css"), css.as_bytes(), 0o600)?;
    write_file_mode(&dir.join("preview.png"), png_bytes, 0o600)?;
    let meta_json = serde_json::to_vec_pretty(&meta)?;
    write_file_mode(&dir.join("meta.json"), &meta_json, 0o600)?;

    let png_path = dir.join("preview.png");
    Ok((meta, png_path))
}

/// Load a preview and verify its target, expiry, and SHA-256 digest (H24, H25).
pub fn load_preview(
    preview_root: &Path,
    preview_id: &str,
    expected_target: Option<&PageTarget>,
) -> Result<(PreviewMeta, String, String, PathBuf)> {
    validate_id(preview_id, "preview")?;
    let dir = preview_root.join(preview_id);
    reject_symlink(&dir)?;
    if !dir.is_dir() {
        bail!("preview {preview_id} was not found");
    }
    let meta_raw = fs::read_to_string(dir.join("meta.json"))
        .with_context(|| format!("reading preview {preview_id} metadata"))?;
    let meta: PreviewMeta = serde_json::from_str(&meta_raw)
        .with_context(|| format!("parsing preview {preview_id} metadata"))?;

    if let Some(target) = expected_target {
        if meta.target != target.label() {
            bail!(
                "preview {preview_id} belongs to {}, not {}",
                meta.target,
                target.label()
            );
        }
    }
    if let Ok(expires) = DateTime::parse_from_rfc3339(&meta.expires_at) {
        if Utc::now() > expires.with_timezone(&Utc) {
            bail!("preview {preview_id} has expired; generate a fresh preview");
        }
    }
    let html_path = dir.join("page.html");
    let css_path = dir.join("page.css");
    reject_symlink(&html_path)?;
    reject_symlink(&css_path)?;
    let html = fs::read_to_string(&html_path)?;
    let css = fs::read_to_string(&css_path)?;
    let actual_sha = content_sha256(&html, &css);
    if actual_sha != meta.sha256 {
        bail!("preview {preview_id} files were modified after previewing (SHA-256 mismatch)");
    }
    Ok((meta, html, css, dir.join("preview.png")))
}

/// Snapshot current live page (if any) into `versions/<version_id>/` (H26).
fn snapshot_live_to_versions(live_dir: &Path) -> Result<()> {
    let html_path = live_dir.join("page.html");
    if !html_path.is_file() {
        return Ok(());
    }
    let versions_dir = live_dir.join("versions");
    fs::create_dir_all(&versions_dir)?;
    let _ = fs::set_permissions(&versions_dir, fs::Permissions::from_mode(0o755));

    let existing_meta = fs::read_to_string(live_dir.join("meta.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<LiveMeta>(&s).ok());
    let ver_id = existing_meta
        .as_ref()
        .map(|m| m.version_id.clone())
        .unwrap_or_else(|| random_id("ver"));
    let dst = versions_dir.join(&ver_id);
    if !dst.exists() {
        fs::create_dir_all(&dst)?;
        for name in ["page.html", "page.css", "meta.json"] {
            let src = live_dir.join(name);
            if src.is_file() {
                fs::copy(&src, dst.join(name))?;
                let _ = fs::set_permissions(dst.join(name), fs::Permissions::from_mode(0o644));
            }
        }
        let src_assets = live_dir.join("assets");
        if src_assets.is_dir() {
            let _ = copy_safe_assets(&src_assets, &dst.join("assets"));
        }
    }
    prune_versions(&versions_dir);
    Ok(())
}

fn prune_versions(versions_dir: &Path) {
    let Ok(entries) = fs::read_dir(versions_dir) else {
        return;
    };
    let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let p = e.path();
            if !p.is_dir() {
                return None;
            }
            let mtime = e.metadata().ok()?.modified().ok()?;
            Some((mtime, p))
        })
        .collect();
    dirs.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (_, old) in dirs.into_iter().skip(MAX_VERSIONS_KEPT) {
        let _ = fs::remove_dir_all(old);
    }
}

/// Atomically publish a validated preview to `live_dir` (H8, H25, H26).
pub fn publish_to_live(
    live_dir: &Path,
    target: &PageTarget,
    canonical_html: &str,
    css: &str,
    disclosure: Option<Disclosure>,
    preview_id: Option<&str>,
    assets_dir: Option<&Path>,
) -> Result<LiveMeta> {
    if let Some(parent) = live_dir.parent() {
        fs::create_dir_all(parent)?;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o755));
    }
    fs::create_dir_all(live_dir)?;
    let _ = fs::set_permissions(live_dir, fs::Permissions::from_mode(0o755));
    reject_symlink(live_dir)?;

    snapshot_live_to_versions(live_dir)?;

    let meta = LiveMeta {
        standard: STANDARD_VERSION.to_string(),
        target: target.label(),
        version_id: random_id("ver"),
        sha256: content_sha256(canonical_html, css),
        disclosure,
        preview_id: preview_id.map(str::to_string),
        updated_at: Utc::now().to_rfc3339(),
    };

    // Write new files atomically via temp file + rename.
    write_file_atomic(
        &live_dir.join("page.html"),
        canonical_html.as_bytes(),
        0o644,
    )?;
    write_file_atomic(&live_dir.join("page.css"), css.as_bytes(), 0o644)?;
    let meta_json = serde_json::to_vec_pretty(&meta)?;
    write_file_atomic(&live_dir.join("meta.json"), &meta_json, 0o644)?;

    let dst_assets = live_dir.join("assets");
    if let Some(src_assets) = assets_dir.filter(|p| p.is_dir()) {
        if src_assets != dst_assets {
            let tmp_assets = live_dir.join(".assets.new");
            let _ = fs::remove_dir_all(&tmp_assets);
            copy_safe_assets(src_assets, &tmp_assets)?;
            let _ = fs::remove_dir_all(&dst_assets);
            fs::rename(&tmp_assets, &dst_assets)?;
        }
    } else if dst_assets.exists() {
        let _ = fs::remove_dir_all(&dst_assets);
    }

    Ok(meta)
}

/// Remove the active live page while archiving it to `versions/` (H26).
pub fn remove_live(live_dir: &Path) -> Result<bool> {
    if !live_dir.join("page.html").exists() && !live_dir.join("page.css").exists() {
        return Ok(false);
    }
    reject_symlink(live_dir)?;
    snapshot_live_to_versions(live_dir)?;
    for name in ["page.html", "page.css", "meta.json"] {
        let p = live_dir.join(name);
        if p.exists() {
            fs::remove_file(&p)?;
        }
    }
    let assets = live_dir.join("assets");
    if assets.is_dir() {
        let _ = fs::remove_dir_all(&assets);
    }
    Ok(true)
}

pub fn list_versions(live_dir: &Path) -> Vec<VersionSummary> {
    let versions_dir = live_dir.join("versions");
    let Ok(entries) = fs::read_dir(&versions_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        let id = entry.file_name().to_string_lossy().to_string();
        if let Ok(raw) = fs::read_to_string(p.join("meta.json")) {
            if let Ok(meta) = serde_json::from_str::<LiveMeta>(&raw) {
                out.push(VersionSummary {
                    id,
                    updated_at: meta.updated_at,
                    disclosure: meta.disclosure,
                    sha256: meta.sha256,
                });
                continue;
            }
        }
        out.push(VersionSummary {
            id,
            updated_at: String::new(),
            disclosure: None,
            sha256: String::new(),
        });
    }
    out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    out
}

pub fn load_version(live_dir: &Path, version_id: &str) -> Result<LoadedFiles> {
    validate_id(version_id, "version")?;
    let dir = live_dir.join("versions").join(version_id);
    reject_symlink(&dir)?;
    load_live(&dir)?.with_context(|| format!("version {version_id} was not found"))
}

/// List plain `.png` and `.svg` files in a page's `assets/` folder.
pub fn list_assets(assets_dir: Option<&Path>) -> Vec<String> {
    let Some(dir) = assets_dir.filter(|p| p.is_dir()) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let Ok(meta) = entry.file_type() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let lower = name.to_ascii_lowercase();
        if !name.starts_with('.') && (lower.ends_with(".png") || lower.ends_with(".svg")) {
            names.push(name);
        }
    }
    names.sort();
    names
}

fn copy_safe_assets(src_dir: &Path, dst_dir: &Path) -> Result<()> {
    fs::create_dir_all(dst_dir)?;
    let _ = fs::set_permissions(dst_dir, fs::Permissions::from_mode(0o755));
    for name in list_assets(Some(src_dir)) {
        let src = src_dir.join(&name);
        let meta = fs::symlink_metadata(&src)?;
        if meta.file_type().is_symlink() || meta.len() > MAX_IMAGE_BYTES as u64 {
            continue;
        }
        let dst = dst_dir.join(&name);
        fs::copy(&src, &dst)?;
        let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o644));
    }
    Ok(())
}

fn write_file_mode(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    let mut f = fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
    f.write_all(data)?;
    f.sync_all()?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn write_file_atomic(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    let tmp = path.with_extension("tmp");
    write_file_mode(&tmp, data, mode)?;
    fs::rename(&tmp, path)
        .with_context(|| format!("renaming {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}
