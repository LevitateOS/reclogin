//! `--render-png`: one frame of the login screen to a PNG file, for
//! development. Opens no device and no socket.
//!
//! A `--state` file is a [`State`] in JSON. It may also carry a `"sample"`
//! object (ignored by everything else) that puts the form in a state PAM
//! would leave it in: a failed attempt (`notice`, `caps_lock`), further
//! questions (`messages`, `fields`), what it waits for (`state`, by its name
//! in `docs/states.md`), or on another screen: `row` (`"guest"`,
//! `"other"` or a user name), `user_name`, `focus`, `menu` (the session menu
//! open), `question` (the power question, `restart` or `shut_down`) and
//! `running_since` (when the running sessions started, local time), and the
//! on-screen keyboard: `keyboard` (open), `shift` (`once` or `lock`) and
//! `symbols`. `--second-screen` draws what the other monitors show instead of
//! the login. `reclogin::page::load_state_file` reads it, for `reclogin-page`
//! too. See `assets/dev/state-*.json`.

use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use chrono::{Local, NaiveDateTime, TimeZone};
use reclogin::brand::Brand;
use reclogin::protocol::{Layout, Power, State, User};
use tiny_skia::Pixmap;

use crate::input;
use reclogin::ui::form::Form;
use reclogin::ui::paint::Look;
use reclogin::ui::screens::{login, Clock};

pub struct Options {
    pub png: PathBuf,
    pub brand_dir: PathBuf,
    pub size: (u32, u32),
    pub state: Option<PathBuf>,
    /// The time shown, `YYYY-MM-DD HH:MM`; now when not given.
    pub at: Option<String>,
    /// How many characters the password field holds.
    pub typed: usize,
    /// Draw the picture of the screens that do not show the login.
    pub second: bool,
    /// The background to show, by its name in `brand.json`'s `backgrounds`;
    /// the first one when not given (a render must be reproducible).
    pub background: Option<String>,
    /// Optional Agent Page directory (`page.html` + `page.css`).
    pub page_dir: Option<PathBuf>,
}

/// A state with no OS in it, for when no `--state` file is given.
fn sample_state() -> State {
    State {
        hostname: "workstation".into(),
        root: Some("A".into()),
        users: vec![
            User {
                name: "ada".into(),
                real_name: "Ada Lindqvist".into(),
                logged_in: false,
            },
            User {
                name: "kai".into(),
                real_name: "Kai Moreno".into(),
                logged_in: true,
            },
            User {
                name: "noor".into(),
                real_name: "Noor Haddad".into(),
                logged_in: false,
            },
        ],
        sessions: Vec::new(),
        last_session_for: Default::default(),
        last_user: None,
        layouts: vec![Layout {
            name: "us".into(),
            label: "English (US)".into(),
            xkb_layout: "us".into(),
            xkb_variant: String::new(),
            xkb_model: String::new(),
            xkb_options: String::new(),
        }],
        current_layout: "us".into(),
        power: Power {
            sleep: true,
            restart: true,
            shut_down: true,
        },
        guest_offered: true,
        others_logged_in: vec!["kai".into()],
        running: Vec::new(),
        clock_24h: true,
        idle_seconds: None,
        reduced_motion: false,
    }
}

pub fn parse_size(text: &str) -> Result<(u32, u32)> {
    let (w, h) = text
        .split_once(['x', 'X'])
        .context("--size is WIDTHxHEIGHT")?;
    let (w, h): (u32, u32) = (
        w.parse().context("--size width")?,
        h.parse().context("--size height")?,
    );
    if !(320..=8192).contains(&w) || !(200..=8192).contains(&h) {
        bail!("--size {w}x{h} is out of range");
    }
    Ok((w, h))
}

pub fn render(options: &Options) -> Result<()> {
    let brand = Brand::load(&options.brand_dir)?;
    let first = match &options.background {
        None => 0,
        Some(name) => brand
            .backgrounds
            .iter()
            .position(|listed| listed == name)
            .with_context(|| {
                format!(
                    "--background {name}: brand.json lists {}",
                    brand.backgrounds.join(", ")
                )
            })?,
    };
    let mut look = Look::load(brand, first)?;
    let (state, mut form) = match &options.state {
        Some(path) => reclogin::page::load_state_file(path, options.typed)?,
        None => {
            let state = sample_state();
            let mut form = Form::new(&state);
            for _ in 0..options.typed {
                form.password.push('x');
            }
            (state, form)
        }
    };
    let now = match &options.at {
        Some(text) => {
            let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M")
                .context("--at is YYYY-MM-DD HH:MM")?;
            Local
                .from_local_datetime(&naive)
                .earliest()
                .context("--at is not a local time")?
        }
        None => Local::now(),
    };
    if options.second {
        let mut pixmap = Pixmap::new(options.size.0, options.size.1).context("frame size")?;
        if let Some(page_dir) = &options.page_dir {
            let page = reclogin::page::load_and_validate_dir(page_dir, &options.brand_dir)?
                .with_context(|| format!("no Agent Page found in {}", page_dir.display()))?;
            page.draw_second(&mut look, &mut pixmap, &state)?;
        } else {
            let mut painter = look.begin(&mut pixmap);
            reclogin::ui::screens::second::draw(&mut painter);
        }
        return pixmap
            .save_png(&options.png)
            .with_context(|| format!("writing {}", options.png.display()));
    }
    form.keyboard.table = input::table_for(
        state
            .layouts
            .iter()
            .find(|l| l.name == state.current_layout)
            .or(state.layouts.first()),
    );
    let clock = Clock::at(now, state.clock_24h);
    let (w, h) = options.size;
    let mut pixmap = Pixmap::new(w, h).context("frame size")?;
    let view = login::View {
        state: &state,
        form: &form,
        clock: &clock,
    };
    if let Some(page_dir) = &options.page_dir {
        let page = reclogin::page::load_and_validate_dir(page_dir, &options.brand_dir)?
            .with_context(|| format!("no Agent Page found in {}", page_dir.display()))?;
        let at = reclogin::page::PageView::first(&page.doc, state.reduced_motion);
        page.draw(&mut look, &mut pixmap, &view, &at)?;
    } else {
        let mut painter = look.begin(&mut pixmap);
        reclogin::ui::screens::draw(&mut painter, &view);
        drop(painter);
    }
    pixmap
        .save_png(&options.png)
        .with_context(|| format!("writing {}", options.png.display()))?;
    Ok(())
}
