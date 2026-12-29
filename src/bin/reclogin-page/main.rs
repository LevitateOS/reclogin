//! `reclogin-page`: CLI and standalone stdio MCP server for managing
//! `reclogin` Agent Pages (Standard 0.1, `madebyagent.page/standard/0.1`).
//!
//! Subcommands:
//!   guide   [--mcp-names recmcp|standard] [--brand-dir DIR] [--target TARGET] [--json]
//!   check   --html FILE --css FILE [--assets-dir DIR] [--brand-dir DIR] [--disclosure VALUE] [--json]
//!   get     [--target system|me|user:NAME] [--brand-dir DIR] [--preview ID] [--preview-dir DIR] [--version ID] [--json]
//!   list    [--json]
//!   images  [--target system|me|user:NAME] [--brand-dir DIR] [--json]
//!   preview [--target system|me|user:NAME] (--html FILE --css FILE | --edits FILE | --version ID)
//!           [--disclosure VALUE] [--assets-dir DIR] [--brand-dir DIR]
//!           [--moment SECONDS] [--open] [--reduced-motion]
//!           [--size WxH] [--preset NAME | --state FILE] [--at 'YYYY-MM-DD HH:MM'] [--preview-dir DIR] [--json]
//!   publish --preview ID [--target system|me|user:NAME] [--preview-dir DIR] [--brand-dir DIR] [--json]
//!   remove  --confirm [--target system|me|user:NAME] [--json]
//!   mcp     [--brand-dir DIR] [--preview-dir DIR]

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use base64::Engine;
use chrono::{Local, NaiveDateTime, TimeZone};
use reclogin::brand::{self, Brand};
use reclogin::page::storage::{
    default_page_dir, default_preview_dir, list_assets, list_versions, load_live, load_preview,
    load_version, publish_to_live, remove_live, save_preview, PageTarget, SYSTEM_PAGE_DIR,
    USER_PAGES_DIR,
};
use reclogin::page::{
    self, apply_edits, generate_guide, load_state_file, DesignEdit, Disclosure, PreviewPreset,
    Status, ToolNames, STANDARD_VERSION,
};
use reclogin::protocol::State;
use reclogin::ui::form::Form;
use reclogin::ui::paint::Look;
use reclogin::ui::screens::login;
use reclogin::ui::screens::Clock;
use serde_json::{json, Value};
use tiny_skia::Pixmap;

const USAGE: &str =
    "usage: reclogin-page <guide|check|get|list|images|preview|publish|remove|mcp> [options]

Commands:
  guide    Print the Agent Page Standard 0.1 design guide (single source of truth).
  check    Validate an HTML/CSS pair and report every error with code, line, column.
  get      Read the current live page, a preview, or version history.
  list     List editable login pages (system + calling user).
  images   List local images available for `brand/...` and `assets/...`.
  preview  Validate, render a PNG preview, and save it privately (24h expiry).
           --moment SECONDS shows an animation at that time (else at rest),
           --open opens every <details>, --reduced-motion shows it so.
  publish  Re-validate and atomically publish an exact preview id.
  remove   Archive and remove the live page, restoring the built-in login screen.
  mcp      Run a standalone stdio MCP server with Standard §6 tool names.";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    if matches!(args[0].as_str(), "-V" | "--version") {
        println!("reclogin-page {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let result = match args[0].as_str() {
        "guide" => cmd_guide(&args[1..]),
        "check" => cmd_check(&args[1..]),
        "get" => cmd_get(&args[1..]),
        "list" => cmd_list(&args[1..]),
        "images" => cmd_images(&args[1..]),
        "preview" => cmd_preview(&args[1..]),
        "publish" => cmd_publish(&args[1..]),
        "remove" => cmd_remove(&args[1..]),
        "mcp" => cmd_mcp(&args[1..]),
        other => Err(anyhow::anyhow!("unknown command {other:?}\n{USAGE}")),
    };
    match result {
        Ok(code) => code,
        Err(e) => {
            if args.iter().any(|a| a == "--json") {
                println!(
                    "{}",
                    json!({
                        "status": "invalid",
                        "errors": { "request": format!("{e:#}") }
                    })
                );
            } else {
                eprintln!("reclogin-page: {e:#}");
            }
            ExitCode::FAILURE
        }
    }
}

struct Flags {
    values: BTreeMap<String, String>,
    bools: Vec<String>,
}

impl Flags {
    fn parse(args: &[String]) -> Result<Self> {
        let mut values = BTreeMap::new();
        let mut bools = Vec::new();
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            if matches!(
                arg.as_str(),
                "--json" | "--confirm" | "--open" | "--reduced-motion" | "--help" | "-h"
            ) {
                bools.push(arg.clone());
                continue;
            }
            if let Some((k, v)) = arg.split_once('=') {
                values.insert(k.to_string(), v.to_string());
                continue;
            }
            if arg.starts_with("--") {
                let val = it
                    .next()
                    .with_context(|| format!("{arg} requires a value"))?;
                values.insert(arg.clone(), val.clone());
                continue;
            }
            bail!("unexpected argument {arg:?}");
        }
        Ok(Self { values, bools })
    }

    fn has(&self, flag: &str) -> bool {
        self.bools.iter().any(|b| b == flag)
    }

    fn get(&self, flag: &str) -> Option<&str> {
        self.values.get(flag).map(String::as_str)
    }

    fn brand_dir(&self) -> PathBuf {
        self.get("--brand-dir")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(brand::DEFAULT_DIR))
    }

    fn preview_dir(&self) -> Result<PathBuf> {
        match self.get("--preview-dir") {
            Some(p) => Ok(PathBuf::from(p)),
            None => default_preview_dir(),
        }
    }

    fn target(&self) -> Result<PageTarget> {
        let raw = self.get("--target").unwrap_or("system");
        resolve_target(raw)
    }
}

fn resolve_target(raw: &str) -> Result<PageTarget> {
    if raw == "me" {
        let user = current_username()?;
        return PageTarget::parse(&format!("user:{user}"));
    }
    PageTarget::parse(raw)
}

fn current_username() -> Result<String> {
    let uid = unsafe { libc::geteuid() };
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    let mut res: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe { libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut res) };
    if rc != 0 || res.is_null() {
        bail!("cannot resolve current user name for uid {uid}");
    }
    let name = unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) }
        .to_string_lossy()
        .to_string();
    Ok(name)
}

fn brand_images(brand_dir: &Path) -> Vec<String> {
    let Ok(brand) = Brand::load(brand_dir) else {
        return Vec::new();
    };
    brand.backgrounds
}

fn cmd_guide(args: &[String]) -> Result<ExitCode> {
    let f = Flags::parse(args)?;
    let tools = match f.get("--mcp-names").unwrap_or("standard") {
        "recmcp" => ToolNames::RECMCP,
        "standard" => ToolNames::STANDARD,
        other => bail!("--mcp-names must be `standard` or `recmcp`, not {other:?}"),
    };
    let brand_dir = f.brand_dir();
    let target = f.target().unwrap_or(PageTarget::System);
    let assets_dir = target.live_dir().join("assets");
    let page_assets = list_assets(Some(&assets_dir));
    let guide = generate_guide(tools, &brand_images(&brand_dir), &page_assets);
    if f.has("--json") {
        println!(
            "{}",
            json!({
                "status": "ok",
                "standard": STANDARD_VERSION,
                "guide": guide,
            })
        );
    } else {
        print!("{guide}");
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_check(args: &[String]) -> Result<ExitCode> {
    let f = Flags::parse(args)?;
    let html_path = f.get("--html").context("--html is required")?;
    let css_path = f.get("--css").context("--css is required")?;
    let html = fs::read_to_string(html_path).with_context(|| format!("reading {html_path}"))?;
    let css = fs::read_to_string(css_path).with_context(|| format!("reading {css_path}"))?;
    let disclosure = match f.get("--disclosure") {
        Some(v) => Some(Disclosure::parse(v).context("invalid --disclosure")?),
        None => None,
    };
    let checked = page::check(&html, &css, disclosure);
    if f.has("--json") {
        println!("{}", serde_json::to_string_pretty(&checked.report)?);
    } else if checked.report.is_ok() {
        println!("OK (Standard {STANDARD_VERSION})");
        for w in &checked.report.warnings {
            println!(
                "  warning [{}] {}:{}: {}",
                w.code, w.line, w.column, w.message
            );
        }
    } else {
        for p in checked
            .report
            .html_errors
            .iter()
            .chain(checked.report.css_errors.iter())
        {
            println!("error [{}] {}:{}: {}", p.code, p.line, p.column, p.message);
        }
        for w in &checked.report.warnings {
            println!(
                "warning [{}] {}:{}: {}",
                w.code, w.line, w.column, w.message
            );
        }
    }
    Ok(if checked.report.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

fn cmd_get(args: &[String]) -> Result<ExitCode> {
    let f = Flags::parse(args)?;
    if let Some(preview_id) = f.get("--preview") {
        let preview_dir = f.preview_dir()?;
        let (meta, html, css, png_path) = load_preview(&preview_dir, preview_id, None)?;
        let out = json!({
            "status": "ok",
            "preview_id": meta.id,
            "target": meta.target,
            "sha256": meta.sha256,
            "disclosure": meta.disclosure,
            "expires_at": meta.expires_at,
            "preview_png": png_path,
            "html": html,
            "css": css,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(ExitCode::SUCCESS);
    }
    let target = f.target()?;
    let brand_dir = f.brand_dir();
    let live_dir = target.live_dir();
    if let Some(ver_id) = f.get("--version") {
        let files = load_version(&live_dir, ver_id)?;
        let out = json!({
            "status": "ok",
            "target": target.label(),
            "version_id": ver_id,
            "disclosure": files.meta.as_ref().and_then(|m| m.disclosure),
            "html": files.html,
            "css": files.css,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(ExitCode::SUCCESS);
    }
    let versions = list_versions(&live_dir);
    let live = load_live(&live_dir)?;
    let out = match live {
        Some(files) => json!({
            "status": "ok",
            "target": target.label(),
            "source": "live",
            "live": true,
            "meta": files.meta,
            "html": files.html,
            "css": files.css,
            "versions": versions,
        }),
        None => match load_live(&default_page_dir(&brand_dir))? {
            Some(files) => json!({
                "status": "ok",
                "target": target.label(),
                "source": "default",
                "live": false,
                "html": files.html,
                "css": files.css,
                "versions": versions,
            }),
            None => json!({
                "status": "ok",
                "target": target.label(),
                "live": false,
                "versions": versions,
            }),
        },
    };
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(ExitCode::SUCCESS)
}

fn cmd_list(args: &[String]) -> Result<ExitCode> {
    let f = Flags::parse(args)?;
    let sys_live = load_live(Path::new(SYSTEM_PAGE_DIR))
        .ok()
        .flatten()
        .is_some();
    let mut pages = vec![json!({
        "target": "system",
        "title": "System login screen",
        "live": sys_live,
    })];
    if let Ok(user) = current_username() {
        let user_dir = Path::new(USER_PAGES_DIR).join(&user);
        let live = load_live(&user_dir).ok().flatten().is_some();
        pages.push(json!({
            "target": "me",
            "account": user,
            "title": format!("Personal login screen ({user})"),
            "live": live,
        }));
    }
    if f.has("--json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({ "status": "ok", "pages": pages }))?
        );
    } else {
        for p in pages {
            println!(
                "{} (live: {})",
                p["target"].as_str().unwrap_or(""),
                p["live"]
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_images(args: &[String]) -> Result<ExitCode> {
    let f = Flags::parse(args)?;
    let brand_dir = f.brand_dir();
    let target = f.target()?;
    let mut imgs: Vec<Value> = brand_images(&brand_dir)
        .into_iter()
        .map(|name| json!({ "src": format!("brand/{name}"), "source": "brand" }))
        .collect();
    for name in list_assets(Some(&target.live_dir().join("assets"))) {
        imgs.push(json!({ "src": format!("assets/{name}"), "source": "page" }));
    }
    if f.has("--json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({ "status": "ok", "images": imgs }))?
        );
    } else {
        for img in imgs {
            println!("{}", img["src"].as_str().unwrap_or(""));
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_preview(args: &[String]) -> Result<ExitCode> {
    let f = Flags::parse(args)?;
    let target = f.target()?;
    let live_dir = target.live_dir();
    let brand_dir = f.brand_dir();
    let preview_root = f.preview_dir()?;
    let (w, h) = match f.get("--size") {
        Some(s) => parse_size(s)?,
        None => (1280, 800),
    };
    let disclosure = match f.get("--disclosure") {
        Some(v) => Some(Disclosure::parse(v).context("invalid --disclosure")?),
        None => None,
    };

    let (html, css, based_on, resolved_disclosure, base_assets_dir) = if let Some(edits_path) =
        f.get("--edits")
    {
        let (base, base_label) = match load_live(&live_dir)? {
            Some(live) => {
                let lbl = live.meta.as_ref().map(|m| m.version_id.clone());
                (live, lbl)
            }
            None => {
                let default = load_live(&default_page_dir(&brand_dir))?
                    .context("cannot apply edits: no live or shipped default Agent Page exists")?;
                (default, Some("default".to_string()))
            }
        };
        let raw_edits = fs::read_to_string(edits_path)?;
        let edits: Vec<DesignEdit> = serde_json::from_str(&raw_edits)?;
        match apply_edits(&base.html, &base.css, &edits) {
            Ok((h, c)) => (
                h,
                c,
                base_label,
                disclosure.or_else(|| base.meta.as_ref().and_then(|m| m.disclosure)),
                base.assets_dir,
            ),
            Err(errs) => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "status": "invalid",
                        "errors": errs,
                    }))?
                );
                return Ok(ExitCode::from(1));
            }
        }
    } else if let Some(ver_id) = f.get("--version") {
        let files = load_version(&live_dir, ver_id)?;
        (
            files.html,
            files.css,
            Some(ver_id.to_string()),
            disclosure.or_else(|| files.meta.as_ref().and_then(|m| m.disclosure)),
            files.assets_dir,
        )
    } else {
        let html_path = f
            .get("--html")
            .context("--html is required (or use --edits / --version)")?;
        let css_path = f
            .get("--css")
            .context("--css is required (or use --edits / --version)")?;
        (
            fs::read_to_string(html_path)?,
            fs::read_to_string(css_path)?,
            None,
            disclosure,
            None,
        )
    };

    let assets_dir = f
        .get("--assets-dir")
        .map(PathBuf::from)
        .or(base_assets_dir)
        .or_else(|| {
            let p = live_dir.join("assets");
            p.is_dir().then_some(p)
        });

    if f.get("--preset").is_some() && f.get("--state").is_some() {
        bail!("pass either --preset or --state, not both");
    }
    let preset = match f.get("--preset") {
        Some(raw) => Some(PreviewPreset::parse(raw).with_context(|| {
            format!(
                "unknown --preset {raw:?}; expected one of: {}",
                PreviewPreset::names_csv()
            )
        })?),
        None => None,
    };

    let checked = page::check(&html, &css, resolved_disclosure);
    if !checked.report.is_ok() {
        println!("{}", serde_json::to_string_pretty(&checked.report)?);
        return Ok(ExitCode::from(1));
    }

    let (Some(doc), Some(sheet), Some(canonical)) =
        (checked.doc, checked.sheet, checked.canonical_html)
    else {
        bail!("internal validation failure");
    };

    let now = match f.get("--at") {
        Some(s) => {
            let naive = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M")?;
            Local
                .from_local_datetime(&naive)
                .earliest()
                .context("invalid local time")?
        }
        None => Local::now(),
    };

    let shown = Shown {
        moment: match f.get("--moment") {
            Some(s) => {
                let seconds: f32 = s.parse().context("--moment needs a number of seconds")?;
                Some(seconds.clamp(0.0, 3600.0))
            }
            None => None,
        },
        open: f.has("--open"),
        reduced_motion: f.has("--reduced-motion"),
    };

    let brand = Brand::load(&brand_dir)?;
    let (state, form, second_screen) = match f.get("--state") {
        Some(path) => {
            let (st, fm) = load_state_file(Path::new(path), 0)?;
            (st, fm, false)
        }
        None => preset
            .unwrap_or(PreviewPreset::Login)
            .build(Some(&brand.name), now),
    };

    let png_bytes = render_preview_png(
        doc,
        sheet,
        brand,
        &brand_dir,
        assets_dir.as_deref(),
        &state,
        &form,
        second_screen,
        &shown,
        now,
        (w, h),
    )?;

    let (meta, png_path) = save_preview(
        &preview_root,
        &target,
        &canonical,
        &css,
        &png_bytes,
        resolved_disclosure,
        based_on,
        assets_dir.as_deref(),
    )?;

    let out = json!({
        "status": "ok",
        "preview_id": meta.id,
        "preview_url": format!("file://{}", png_path.display()),
        "preview_png": png_path,
        "target": meta.target,
        "state": preset.map(PreviewPreset::as_str).unwrap_or(if f.get("--state").is_some() { "custom" } else { "login" }),
        "based_on": meta.based_on,
        "sha256": meta.sha256,
        "expires_at": meta.expires_at,
        "disclosure": meta.disclosure,
        "warnings": checked.report.warnings,
    });
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(ExitCode::SUCCESS)
}

fn cmd_publish(args: &[String]) -> Result<ExitCode> {
    let f = Flags::parse(args)?;
    let preview_id = f.get("--preview").context("--preview is required")?;
    let target = f.target()?;
    let preview_root = f.preview_dir()?;
    let (meta, html, css, _png_path) = load_preview(&preview_root, preview_id, Some(&target))?;

    // Requirement H8: re-run full validation on publish.
    let checked = page::check(&html, &css, meta.disclosure);
    if !checked.report.is_ok() {
        println!("{}", serde_json::to_string_pretty(&checked.report)?);
        return Ok(ExitCode::from(1));
    }
    let canonical = checked
        .canonical_html
        .context("missing canonical HTML after validation")?;
    let live_dir = target.live_dir();
    let live_meta = publish_to_live(
        &live_dir,
        &target,
        &canonical,
        &css,
        meta.disclosure,
        Some(&meta.id),
        meta.assets_dir.as_deref(),
    )?;
    let out = json!({
        "status": "ok",
        "target": target.label(),
        "version_id": live_meta.version_id,
        "sha256": live_meta.sha256,
        "preview_id": meta.id,
        "live_dir": live_dir,
        "warnings": checked.report.warnings,
    });
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(ExitCode::SUCCESS)
}

fn cmd_remove(args: &[String]) -> Result<ExitCode> {
    let f = Flags::parse(args)?;
    if !f.has("--confirm") {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "status": "invalid",
                "errors": { "confirm": "Pass --confirm to archive and remove the live Agent Page." }
            }))?
        );
        return Ok(ExitCode::from(1));
    }
    let target = f.target()?;
    let removed = remove_live(&target.live_dir())?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "status": "ok",
            "target": target.label(),
            "removed": removed,
        }))?
    );
    Ok(ExitCode::SUCCESS)
}

fn parse_size(s: &str) -> Result<(u32, u32)> {
    let (w, h) = s
        .split_once(['x', 'X'])
        .context("--size must be WIDTHxHEIGHT")?;
    let (w, h): (u32, u32) = (w.parse()?, h.parse()?);
    if !(320..=3840).contains(&w) || !(200..=2160).contains(&h) {
        bail!("--size {w}x{h} is out of range (320x200..3840x2160)");
    }
    Ok((w, h))
}

/// What of a moving or folded page a preview shows.
#[derive(Default)]
struct Shown {
    /// Seconds after the page came on the screen; `None`: at rest.
    moment: Option<f32>,
    /// Every `<details>` open.
    open: bool,
    reduced_motion: bool,
}

#[allow(clippy::too_many_arguments)]
fn render_preview_png(
    doc: page::HtmlDoc,
    sheet: page::Stylesheet,
    brand: Brand,
    brand_dir: &Path,
    assets_dir: Option<&Path>,
    state: &State,
    form: &Form,
    second_screen: bool,
    shown: &Shown,
    now: chrono::DateTime<Local>,
    size: (u32, u32),
) -> Result<Vec<u8>> {
    let mut look = Look::load(brand, 0)?;
    let loaded = page::LoadedPage::compile(doc, sheet, brand_dir, assets_dir);
    let mut pixmap = Pixmap::new(size.0, size.1).context("pixmap allocation failed")?;
    if second_screen {
        loaded.draw_second(&mut look, &mut pixmap, state)?;
    } else {
        let clock = Clock::at(now, state.clock_24h);
        let view = login::View {
            state,
            form,
            clock: &clock,
        };
        let mut at =
            page::PageView::first(&loaded.doc, state.reduced_motion || shown.reduced_motion);
        if shown.open {
            page::layout::each(&loaded.doc, &mut |el| {
                if el.tag == "details" {
                    at.open.insert(el.uid);
                }
            });
        }
        if let Some(seconds) = shown.moment {
            at.moment = page::Moment::At(seconds);
        }
        loaded.draw(&mut look, &mut pixmap, &view, &at)?;
    }
    pixmap.encode_png().context("encoding preview PNG")
}

// ---------------------------------------------------------------------------
// Standalone stdio MCP server exposing Agent Page Standard §6 default tools

fn cmd_mcp(args: &[String]) -> Result<ExitCode> {
    let f = Flags::parse(args)?;
    let brand_dir = f.brand_dir();
    let preview_root = f.preview_dir()?;
    let stdin = io::stdin();
    let mut stdout = io::stdout();

    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        let Some(id) = id else {
            continue;
        };

        let result = match method {
            "initialize" => Ok(json!({
                "protocolVersion": "2025-11-25",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "reclogin-page", "version": env!("CARGO_PKG_VERSION") }
            })),
            "tools/list" => Ok(json!({ "tools": mcp_tool_list() })),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let tool_args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                Ok(mcp_call(name, &tool_args, &brand_dir, &preview_root))
            }
            other => Err(json!({ "code": -32601, "message": format!("unknown method {other}") })),
        };

        let reply = match result {
            Ok(res) => json!({ "jsonrpc": "2.0", "id": id, "result": res }),
            Err(err) => json!({ "jsonrpc": "2.0", "id": id, "error": err }),
        };
        writeln!(stdout, "{}", serde_json::to_string(&reply)?)?;
        stdout.flush()?;
    }
    Ok(ExitCode::SUCCESS)
}

fn mcp_tool_list() -> Value {
    json!([
        {
            "name": "get_design_guide",
            "description": "Read the complete reclogin Agent Page Standard 0.1 guide before writing HTML or CSS.",
            "inputSchema": { "type": "object", "properties": { "page": { "type": "string" } } },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        },
        {
            "name": "list_design_pages",
            "description": "List editable reclogin Agent Pages (system and current user).",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        },
        {
            "name": "list_design_images",
            "description": "List local brand/ and assets/ images allowed in the login page.",
            "inputSchema": { "type": "object", "properties": { "page": { "type": "string" } } },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        },
        {
            "name": "get_design",
            "description": "Read the live HTML/CSS, version history, or a saved preview.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "page": { "type": "string" },
                    "preview_id": { "type": "string" },
                    "version_id": { "type": "string" }
                }
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        },
        {
            "name": "preview_design",
            "description": "Validate HTML+CSS (or atomic edits), run drawn-page H16 checks, and render a PNG preview.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "page": { "type": "string" },
                    "html": { "type": "string" },
                    "css": { "type": "string" },
                    "edits": { "type": "array" },
                    "disclosure": { "type": "string", "enum": ["human-only", "ai-assisted", "ai-autonomous"] },
                    "state": {
                        "type": "string",
                        "enum": PreviewPreset::names()
                    },
                    "size": { "type": "string" }
                }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        },
        {
            "name": "publish_design",
            "description": "Re-validate and atomically publish an exact preview_id.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "page": { "type": "string" },
                    "preview_id": { "type": "string" }
                },
                "required": ["preview_id"]
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        },
        {
            "name": "remove_design",
            "description": "Archive and remove the live Agent Page, restoring the built-in login screen.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "page": { "type": "string" },
                    "confirm": { "type": "boolean" }
                },
                "required": ["confirm"]
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true }
        }
    ])
}

fn mcp_call(name: &str, args: &Value, brand_dir: &Path, preview_root: &Path) -> Value {
    let target_raw = args.get("page").and_then(Value::as_str).unwrap_or("system");
    let target = match resolve_target(target_raw) {
        Ok(t) => t,
        Err(e) => {
            return json!({
                "isError": true,
                "content": [{ "type": "text", "text": format!("{e:#}") }]
            });
        }
    };
    match name {
        "get_design_guide" => {
            let assets = list_assets(Some(&target.live_dir().join("assets")));
            let guide = generate_guide(ToolNames::STANDARD, &brand_images(brand_dir), &assets);
            json!({ "isError": false, "content": [{ "type": "text", "text": guide }] })
        }
        "list_design_pages" => {
            let sys_live = load_live(Path::new(SYSTEM_PAGE_DIR))
                .ok()
                .flatten()
                .is_some();
            let val =
                json!({ "status": "ok", "pages": [{ "target": "system", "live": sys_live }] });
            json!({ "isError": false, "content": [{ "type": "text", "text": val.to_string() }] })
        }
        "list_design_images" => {
            let mut imgs: Vec<Value> = brand_images(brand_dir)
                .into_iter()
                .map(|n| json!({ "src": format!("brand/{n}") }))
                .collect();
            for n in list_assets(Some(&target.live_dir().join("assets"))) {
                imgs.push(json!({ "src": format!("assets/{n}") }));
            }
            let val = json!({ "status": "ok", "images": imgs });
            json!({ "isError": false, "content": [{ "type": "text", "text": val.to_string() }] })
        }
        "get_design" => {
            let live_dir = target.live_dir();
            let val = if let Some(pid) = args.get("preview_id").and_then(Value::as_str) {
                match load_preview(preview_root, pid, Some(&target)) {
                    Ok((m, h, c, p)) => {
                        json!({ "status": "ok", "preview_id": m.id, "html": h, "css": c, "preview_png": p })
                    }
                    Err(e) => {
                        json!({ "status": "not_found", "errors": { "preview_id": format!("{e:#}") } })
                    }
                }
            } else {
                let versions = list_versions(&live_dir);
                match load_live(&live_dir) {
                    Ok(Some(f)) => {
                        json!({ "status": "ok", "source": "live", "live": true, "html": f.html, "css": f.css, "versions": versions })
                    }
                    Ok(None) => match load_live(&default_page_dir(brand_dir)) {
                        Ok(Some(f)) => {
                            json!({ "status": "ok", "source": "default", "live": false, "html": f.html, "css": f.css, "versions": versions })
                        }
                        Ok(None) => json!({ "status": "ok", "live": false, "versions": versions }),
                        Err(e) => {
                            json!({ "status": "try_again_later", "errors": { "page": format!("{e:#}") } })
                        }
                    },
                    Err(e) => {
                        json!({ "status": "try_again_later", "errors": { "page": format!("{e:#}") } })
                    }
                }
            };
            json!({ "isError": val["status"] != "ok", "content": [{ "type": "text", "text": val.to_string() }] })
        }
        "preview_design" => {
            let live_dir = target.live_dir();
            let disclosure = args
                .get("disclosure")
                .and_then(Value::as_str)
                .and_then(Disclosure::parse);
            let (html, css, based_on, resolved_disclosure) = if let Some(edits_val) =
                args.get("edits")
            {
                let edits: Vec<DesignEdit> = match serde_json::from_value(edits_val.clone()) {
                    Ok(e) => e,
                    Err(e) => {
                        return json!({ "isError": true, "content": [{ "type": "text", "text": format!("invalid edits: {e}") }] })
                    }
                };
                let (base, label) = match load_live(&live_dir) {
                    Ok(Some(f)) => {
                        let lbl = f.meta.as_ref().map(|m| m.version_id.clone());
                        (f, lbl)
                    }
                    Ok(None) => match load_live(&default_page_dir(brand_dir)) {
                        Ok(Some(f)) => (f, Some("default".to_string())),
                        _ => {
                            return json!({ "isError": true, "content": [{ "type": "text", "text": "no live or default page available for edits" }] })
                        }
                    },
                    Err(e) => {
                        return json!({ "isError": true, "content": [{ "type": "text", "text": format!("{e:#}") }] })
                    }
                };
                match apply_edits(&base.html, &base.css, &edits) {
                    Ok((h, c)) => (
                        h,
                        c,
                        label,
                        disclosure.or_else(|| base.meta.as_ref().and_then(|m| m.disclosure)),
                    ),
                    Err(errs) => {
                        return json!({ "isError": true, "content": [{ "type": "text", "text": json!({ "status": "invalid", "errors": errs }).to_string() }] })
                    }
                }
            } else {
                (
                    args.get("html")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    args.get("css")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    None,
                    disclosure,
                )
            };
            let preset = match args.get("state").and_then(Value::as_str) {
                Some(raw) => match PreviewPreset::parse(raw) {
                    Some(p) => p,
                    None => {
                        return json!({ "isError": true, "content": [{ "type": "text", "text": format!("unknown state {raw:?}; expected one of: {}", PreviewPreset::names_csv()) }] })
                    }
                },
                None => PreviewPreset::Login,
            };
            let checked = page::check(&html, &css, resolved_disclosure);
            if !checked.report.is_ok() {
                return json!({
                    "isError": true,
                    "content": [{ "type": "text", "text": serde_json::to_string_pretty(&checked.report).unwrap_or_default() }]
                });
            }
            let (Some(doc), Some(sheet), Some(canonical)) =
                (checked.doc, checked.sheet, checked.canonical_html)
            else {
                return json!({ "isError": true, "content": [{ "type": "text", "text": "validation failed" }] });
            };
            let size = args
                .get("size")
                .and_then(Value::as_str)
                .and_then(|s| parse_size(s).ok())
                .unwrap_or((1280, 800));
            let brand = match Brand::load(brand_dir) {
                Ok(b) => b,
                Err(e) => {
                    return json!({ "isError": true, "content": [{ "type": "text", "text": format!("{e:#}") }] })
                }
            };
            let now = Local::now();
            let (state, form, second_screen) = preset.build(Some(&brand.name), now);
            let png = match render_preview_png(
                doc,
                sheet,
                brand,
                brand_dir,
                None,
                &state,
                &form,
                second_screen,
                &Shown::default(),
                now,
                size,
            ) {
                Ok(bytes) => bytes,
                Err(e) => {
                    return json!({ "isError": true, "content": [{ "type": "text", "text": format!("{e:#}") }] })
                }
            };
            let (meta, _) = match save_preview(
                preview_root,
                &target,
                &canonical,
                &css,
                &png,
                resolved_disclosure,
                based_on,
                None,
            ) {
                Ok(res) => res,
                Err(e) => {
                    return json!({ "isError": true, "content": [{ "type": "text", "text": format!("{e:#}") }] })
                }
            };
            let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
            let summary = json!({
                "status": "ok",
                "preview_id": meta.id,
                "target": meta.target,
                "state": preset.as_str(),
                "based_on": meta.based_on,
                "expires_at": meta.expires_at,
                "warnings": checked.report.warnings,
            });
            json!({
                "isError": false,
                "content": [
                    { "type": "text", "text": serde_json::to_string_pretty(&summary).unwrap_or_default() },
                    { "type": "image", "data": b64, "mimeType": "image/png" }
                ]
            })
        }
        "publish_design" => {
            let Some(pid) = args.get("preview_id").and_then(Value::as_str) else {
                return json!({ "isError": true, "content": [{ "type": "text", "text": "preview_id is required" }] });
            };
            let res = load_preview(preview_root, pid, Some(&target)).and_then(|(m, h, c, _)| {
                let checked = page::check(&h, &c, m.disclosure);
                if !checked.report.is_ok() {
                    bail!("preview failed re-validation");
                }
                let canonical = checked.canonical_html.unwrap_or(h);
                let live = publish_to_live(&target.live_dir(), &target, &canonical, &c, m.disclosure, Some(&m.id), m.assets_dir.as_deref())?;
                Ok(json!({ "status": "ok", "version_id": live.version_id, "target": target.label() }))
            });
            match res {
                Ok(val) => {
                    json!({ "isError": false, "content": [{ "type": "text", "text": val.to_string() }] })
                }
                Err(e) => {
                    json!({ "isError": true, "content": [{ "type": "text", "text": format!("{e:#}") }] })
                }
            }
        }
        "remove_design" => {
            if args.get("confirm").and_then(Value::as_bool) != Some(true) {
                return json!({ "isError": true, "content": [{ "type": "text", "text": "confirm: true is required" }] });
            }
            match remove_live(&target.live_dir()) {
                Ok(removed) => {
                    json!({ "isError": false, "content": [{ "type": "text", "text": json!({ "status": "ok", "removed": removed }).to_string() }] })
                }
                Err(e) => {
                    json!({ "isError": true, "content": [{ "type": "text", "text": format!("{e:#}") }] })
                }
            }
        }
        other => {
            json!({ "isError": true, "content": [{ "type": "text", "text": format!("unknown tool {other}") }] })
        }
    }
}

#[allow(dead_code)]
fn _keep_status_enum() -> Status {
    Status::Ok
}
