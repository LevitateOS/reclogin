//! reclogin-greeter: the half of reclogin with no rights.
//!
//! Started by reclogind as the account `reclogin`, it receives the display
//! and its input devices as open handles over its socket, sets the mode,
//! draws the login screen on the processor, reads input and tells reclogind
//! what the person chose and typed.
//!
//! Drawing is separate from devices: a screen ([`screens`]) is a function
//! from the brand, the state from reclogind and the [`form`] (what the
//! person typed and focused) to pixels. [`kms`] and [`input`] are the only
//! modules that touch devices.
//!
//! `--render-png` draws one frame to a file for development, with no device
//! and no socket.

mod input;
mod kms;
mod link;
mod sample;
mod sandbox;
mod watch;

use std::cell::RefCell;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use chrono::{Local, Timelike};
use reclogin::brand::Brand;
use reclogin::log;
use reclogin::page::{self, Drawn, LoadedPage, Moment, PageView};
use reclogin::protocol::{
    Secret, State, ToDaemon, ToGreeter, GREETER_EXIT_NO_MODE, GREETER_EXIT_NO_SCREEN, VERSION,
};
use tiny_skia::Pixmap;

use input::{Happening, Input};
use kms::{NoScreen, Screen};
use link::Link;
use reclogin::ui::form::{Action, Focus, Form, Outgoing, Row};
use reclogin::ui::paint::{Area, Look};
use reclogin::ui::screens::{login, Clock, Target};

const WHO: &str = "reclogin-greeter";

const USAGE: &str = "usage: reclogin-greeter [--no-sandbox]
       reclogin-greeter --render-png FILE --brand-dir DIR [--size WxH] [--state FILE.json]
                        [--at 'YYYY-MM-DD HH:MM'] [--typed N] [--second-screen]
                        [--background NAME] [--page-dir DIR]

Without arguments it is started by reclogind, which passes its socket and
has locked it down; --no-sandbox (passed by `reclogind --no-sandbox`) lets it
run without that lock-down. --render-png draws one frame of the login screen to FILE and exits; it opens
no device and no socket. --size defaults to 1920x1080, --state to a built-in
sample, --at to now, --typed (characters in the password field) to 12.
--second-screen draws what the other monitors show instead of the login.
--background NAME shows that one of brand.json's `backgrounds` (default: the
first); without --render-png one is picked at random at every start.";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = if args.is_empty() || args == ["--no-sandbox"] {
        run(args.is_empty())
    } else {
        match render_options(&args) {
            Ok(Some(options)) => sample::render(&options),
            Ok(None) => return ExitCode::SUCCESS,
            Err(e) => Err(e),
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            log(WHO, format_args!("{e:#}"));
            // No screen is not a failure: reclogind waits for one.
            if e.downcast_ref::<NoScreen>().is_some() {
                return ExitCode::from(GREETER_EXIT_NO_SCREEN);
            }
            // reclogind names this one in its log (and counts it).
            if e.downcast_ref::<NoMode>().is_some() {
                return ExitCode::from(GREETER_EXIT_NO_MODE);
            }
            ExitCode::FAILURE
        }
    }
}

/// A connected screen took no mode (or showed no first frame): the exit status
/// says so (`GREETER_EXIT_NO_MODE`).
#[derive(Debug)]
struct NoMode;

impl std::fmt::Display for NoMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the display could not be set up")
    }
}

impl std::error::Error for NoMode {}

fn render_options(args: &[String]) -> Result<Option<sample::Options>> {
    let (mut png, mut brand_dir, mut size, mut state, mut at, mut typed) =
        (None, None, (1920, 1080), None, None, 12);
    let mut second = false;
    let mut background = None;
    let mut page_dir = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || {
            it.next()
                .cloned()
                .with_context(|| format!("{arg} needs a value"))
        };
        match arg.as_str() {
            "--render-png" => png = Some(PathBuf::from(value()?)),
            "--brand-dir" => brand_dir = Some(PathBuf::from(value()?)),
            "--size" => size = sample::parse_size(&value()?)?,
            "--state" => state = Some(PathBuf::from(value()?)),
            "--at" => at = Some(value()?),
            "--second-screen" => second = true,
            "--background" => background = Some(value()?),
            "--page-dir" => page_dir = Some(PathBuf::from(value()?)),
            "--typed" => {
                typed = value()?
                    .parse::<usize>()
                    .context("--typed needs a number")?
                    .min(64)
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(None);
            }
            "--version" | "-V" => {
                println!("reclogin-greeter {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            other => bail!("unknown argument {other:?}\n{USAGE}"),
        }
    }
    let png = png.with_context(|| format!("--render-png is missing\n{USAGE}"))?;
    let brand_dir = brand_dir.context("--render-png needs --brand-dir")?;
    Ok(Some(sample::Options {
        png,
        brand_dir,
        size,
        state,
        at,
        typed,
        second,
        background,
        page_dir,
    }))
}

/// Load Brand + Look as soon as Hello arrives so font/PNG decoding overlaps
/// with reclogind's logind handshake and taking the console.
struct PageStore {
    brand_dir: PathBuf,
    user_pages_dir: Option<PathBuf>,
    system_page: Option<LoadedPage>,
    /// Shipped default Agent Page loaded from `<brand_dir>/page/`.
    default_page: Option<LoadedPage>,
    /// Cached per-user Agent Pages (None means checked and missing/invalid).
    user_cache: std::collections::BTreeMap<String, Option<LoadedPage>>,
    /// Toggled via F1 rescue hotkey (or draw error) to fall back to built-in Rust screens.
    fallback_only: bool,
}

impl PageStore {
    fn load(
        brand_dir: PathBuf,
        page_dir: Option<PathBuf>,
        user_pages_dir: Option<PathBuf>,
    ) -> Self {
        let system_page = page_dir.as_deref().and_then(|dir| {
            match page::load_and_validate_dir(dir, &brand_dir) {
                Ok(Some(p)) => {
                    log(
                        WHO,
                        format_args!("loaded Agent Page from {}", dir.display()),
                    );
                    Some(p)
                }
                Ok(None) => None,
                Err(e) => {
                    log(
                        WHO,
                        format_args!("{e:#}; falling back to default Agent Page"),
                    );
                    None
                }
            }
        });
        let default_dir = page::default_page_dir(&brand_dir);
        let default_page = match page::load_and_validate_dir(&default_dir, &brand_dir) {
            Ok(Some(p)) => {
                log(
                    WHO,
                    format_args!("loaded default Agent Page from {}", default_dir.display()),
                );
                Some(p)
            }
            Ok(None) => None,
            Err(e) => {
                log(WHO, format_args!("{e:#}; using built-in login screen"));
                None
            }
        };
        Self {
            brand_dir,
            user_pages_dir,
            system_page,
            default_page,
            user_cache: std::collections::BTreeMap::new(),
            fallback_only: false,
        }
    }

    fn active_for(&mut self, row: &Row) -> Option<&LoadedPage> {
        if self.fallback_only {
            return None;
        }
        if let (Row::User(name), Some(users_dir)) = (row, &self.user_pages_dir) {
            if !self.user_cache.contains_key(name) {
                if self.user_cache.len() >= 8 {
                    if let Some(first) = self.user_cache.keys().next().cloned() {
                        self.user_cache.remove(&first);
                    }
                }
                let dir = users_dir.join(name);
                let loaded = match page::load_and_validate_dir(&dir, &self.brand_dir) {
                    Ok(p) => p,
                    Err(e) => {
                        log(
                            WHO,
                            format_args!("user page for {name}: {e:#}; falling back"),
                        );
                        None
                    }
                };
                self.user_cache.insert(name.clone(), loaded);
            }
            if let Some(Some(p)) = self.user_cache.get(name) {
                return Some(p);
            }
        }
        self.system_page.as_ref().or(self.default_page.as_ref())
    }
}

/// What the first three messages bring: who we talk to (and the number of
/// this greeter's first attempt), the display, the state.
struct Start {
    look: Look,
    pages: PageStore,
    display: OwnedFd,
    state: State,
    first_attempt: u64,
}

fn start(link: &mut Link) -> Result<Option<Start>> {
    let (brand_dir, page_dir, user_pages_dir, first_attempt) = match link.next()? {
        (
            ToGreeter::Hello {
                version,
                brand_dir,
                page_dir,
                user_pages_dir,
                first_attempt,
            },
            _,
        ) if version == VERSION => (brand_dir, page_dir, user_pages_dir, first_attempt),
        (ToGreeter::Hello { version, .. }, _) => {
            bail!("reclogind speaks version {version}, the greeter {VERSION}")
        }
        (other, _) => bail!(
            "expected hello, got {}",
            reclogin::protocol::Framed::kind(&other)
        ),
    };
    let pages = PageStore::load(brand_dir.clone(), page_dir, user_pages_dir);
    let brand = Brand::load(&brand_dir)?;
    let first = reclogin::ui::paint::random_index(brand.backgrounds.len());
    let look = Look::load(brand, first)?;
    let passed_over = |other: &ToGreeter, waiting: &str| {
        log(
            WHO,
            format_args!(
                "{} before the {waiting} passed over",
                reclogin::protocol::Framed::kind(other)
            ),
        );
    };
    let display = loop {
        match link.next()? {
            (ToGreeter::Display { path }, mut handles) => {
                log(WHO, format_args!("display {path}"));
                break handles
                    .pop()
                    .context("the display came without its handle")?;
            }
            (ToGreeter::Quit, _) => return Ok(None),
            (other, _) => passed_over(&other, "display"),
        }
    };
    let state = loop {
        match link.next()? {
            (ToGreeter::State(state), _) => break *state,
            (ToGreeter::Quit, _) => return Ok(None),
            (other, _) => passed_over(&other, "state"),
        }
    };
    Ok(Some(Start {
        look,
        pages,
        display,
        state,
        first_attempt,
    }))
}

/// The Agent Page on the screen and what the person did on it.
struct OnPage {
    fingerprint: String,
    view: PageView,
    /// Its moments are counted from here.
    began: Instant,
}

/// Pictures of a moving page: at most this many a second, and never more
/// than a quarter of the time spent on drawing, so that typing and the login
/// come first on a slow computer too.
const FRAMES_PER_SECOND: f32 = 30.0;
const REST_PER_DRAW: f32 = 3.0;

struct Greeter {
    link: Rc<RefCell<Link>>,
    look: Look,
    pages: PageStore,
    screen: Screen,
    input: Input,
    state: State,
    form: Form,
    frame: Pixmap,
    hits: Vec<(Area, Target)>,
    on_page: Option<OnPage>,
    /// When an animation of the page needs the next picture; `None`: nothing
    /// moves.
    next_frame: Option<Instant>,
    paused: bool,
    dirty: bool,
    /// Pointer drawn into the frame because there is no hardware cursor.
    soft_pointer: Option<(f32, f32)>,
    minute: u32,
    watch: watch::Watch,
}

enum Next {
    Continue,
    Quit,
}

/// `locked`: started by reclogind with the lock-down (no `--no-sandbox`).
fn run(locked: bool) -> Result<()> {
    sandbox::check(locked)?;
    let link = Rc::new(RefCell::new(Link::from_env()?));
    // No new sockets from here on (Unix sockets in the file system, the
    // system bus, the log sockets): before anything is read from reclogind
    // or from input. The inherited socket keeps working.
    if locked {
        sandbox::no_new_sockets()?;
    }
    let Some(Start {
        mut look,
        mut pages,
        display,
        state,
        first_attempt,
    }) = start(&mut link.borrow_mut())?
    else {
        return Ok(());
    };
    // `NoScreen` passes through: `main` looks for it first.
    let mut screen = Screen::new(display).map_err(|e| e.context(NoMode))?;
    let (w, h) = screen.size();
    let mut form = Form::new(&state);
    form.next_attempt = first_attempt;
    let mut frame = Pixmap::new(w, h).context("frame size")?;
    let minute = Local::now().minute();
    // Put the first frame on screen BEFORE XKB compile + libinput device probing.
    let mut on_page = None;
    let drawn = {
        let clock = Clock::at(Local::now(), state.clock_24h);
        let view = login::View {
            state: &state,
            form: &form,
            clock: &clock,
        };
        let drawn = render_frame(&mut look, &mut pages, &mut on_page, &mut frame, &view);
        screen.present(&frame).map_err(|e| e.context(NoMode))?;
        drawn
    };
    let layout = state
        .layouts
        .iter()
        .find(|l| l.name == state.current_layout)
        .or(state.layouts.first());
    let input = Input::new(link.clone(), layout, (w, h))?;
    let mut greeter = Greeter {
        link,
        look,
        pages,
        screen,
        input,
        state,
        form,
        frame,
        hits: Vec::new(),
        on_page,
        next_frame: None,
        paused: false,
        dirty: false,
        soft_pointer: None,
        minute,
        watch: watch::Watch::new(),
    };
    greeter.drew(drawn, Instant::now());
    greeter.draw_others();
    greeter.link.borrow().send(&ToDaemon::Ready)?;
    greeter.serve()
}

impl Greeter {
    fn serve(&mut self) -> Result<()> {
        loop {
            // Messages kept while libinput waited for a device come first.
            loop {
                let kept = self.link.borrow_mut().kept();
                let Some((message, handles)) = kept else {
                    break;
                };
                if let Next::Quit = self.on_message(message, handles) {
                    return Ok(());
                }
            }
            // Looked at every time, not only when the descriptor is
            // readable: what libinput says about a device as it is added
            // (a closed lid) is queued without waking the poll.
            if !self.paused {
                for happening in self.input.read() {
                    self.on_happening(happening);
                }
            }
            // Nothing moves while the screens are off or another console is
            // shown.
            let moving = self
                .next_frame
                .filter(|_| !self.paused && !self.watch.asleep);
            if moving.is_some_and(|due| due <= Instant::now()) {
                self.next_frame = None;
                if self.dirty || !self.screen.ready() || !self.draw_moving()? {
                    self.dirty = true;
                }
            }
            if self.dirty && !self.paused && !self.watch.asleep && self.screen.ready() {
                self.draw()?;
            }

            let timeout = if self.paused {
                -1
            } else {
                let now = Instant::now();
                let mut due = next_minute();
                if let Some(watch) = self.watch_due() {
                    due = due.min(watch);
                }
                if let Some(frame) = self.next_frame.filter(|_| !self.watch.asleep) {
                    due = due.min(frame);
                }
                if let Some(repeat) = self.input.repeat_due() {
                    due = due.min(repeat);
                }
                due.saturating_duration_since(now).as_millis().min(60_000) as i32
            };
            let link_fd = self.link.borrow().fd();
            let mut fds = vec![
                libc::pollfd {
                    fd: link_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.screen.fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            if !self.paused {
                fds.push(libc::pollfd {
                    fd: self.input.fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
                fds.push(libc::pollfd {
                    fd: self.input.arrivals_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
            if n < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error).context("waiting");
            }
            if fds[0].revents != 0 {
                let (message, handles) = self.link.borrow_mut().next()?;
                if let Next::Quit = self.on_message(message, handles) {
                    return Ok(());
                }
            }
            if fds[1].revents != 0 {
                self.screen.on_readable();
            }
            if fds.len() > 3 && fds[3].revents != 0 {
                self.input.add_new();
            }
            if let Some(happening) = self.input.repeat_now(Instant::now()) {
                self.on_happening(happening);
            }
            self.tick()?;
            let minute = Local::now().minute();
            if minute != self.minute {
                self.minute = minute;
                self.dirty = true;
            }
        }
    }

    fn draw(&mut self) -> Result<()> {
        self.sync_keyboard();
        let clock = Clock::at(Local::now(), self.state.clock_24h);
        let view = login::View {
            state: &self.state,
            form: &self.form,
            clock: &clock,
        };
        let started = Instant::now();
        let drawn = render_frame(
            &mut self.look,
            &mut self.pages,
            &mut self.on_page,
            &mut self.frame,
            &view,
        );
        if let Some((x, y)) = self.soft_pointer {
            let size = (self.frame.width(), self.frame.height());
            kms::draw_arrow(&mut self.frame, x, y, size);
        }
        self.screen.present(&self.frame)?;
        self.draw_others();
        self.dirty = false;
        self.drew(drawn, started);
        self.after_draw();
        Ok(())
    }

    /// Take over what a picture, begun at `started`, left behind.
    fn drew(&mut self, drawn: Drawn, started: Instant) {
        self.hits = drawn.hits;
        if self.form.set_page_stops(drawn.stops, &self.state) {
            self.dirty = true;
        }
        self.plan_next(drawn.next, started);
    }

    /// The next moment of the page's animations, drawn over the picture
    /// before it. `false`: it needs a whole new picture.
    fn draw_moving(&mut self) -> Result<bool> {
        // A pointer drawn into the picture would leave a copy of itself.
        if self.soft_pointer.is_some() {
            return Ok(false);
        }
        let clock = Clock::at(Local::now(), self.state.clock_24h);
        let view = login::View {
            state: &self.state,
            form: &self.form,
            clock: &clock,
        };
        let started = Instant::now();
        let (Some(page), Some(on)) = (self.pages.active_for(&self.form.row), &mut self.on_page)
        else {
            return Ok(false);
        };
        if page.fingerprint != on.fingerprint {
            return Ok(false);
        }
        on.view.moment = Moment::At(on.began.elapsed().as_secs_f32());
        let Some(moved) = page.draw_moving(&mut self.look, &mut self.frame, &view, &on.view) else {
            return Ok(false);
        };
        on.view.since = Some(moved.playing);
        self.screen.present(&self.frame)?;
        self.plan_next(moved.next, started);
        Ok(true)
    }

    fn plan_next(&mut self, next: Option<f32>, started: Instant) {
        self.next_frame = next.map(|next| {
            let pause = started.elapsed().as_secs_f32() * REST_PER_DRAW;
            Instant::now()
                + Duration::from_secs_f32(next.max(1.0 / FRAMES_PER_SECOND).max(pause).min(3600.0))
        });
    }

    /// Open or close a fold of the page, or go to a place on it. Nothing
    /// leaves the greeter, and what is typed stays as it is.
    fn activate(&mut self, uid: usize) {
        let clock = Clock::at(Local::now(), self.state.clock_24h);
        let view = login::View {
            state: &self.state,
            form: &self.form,
            clock: &clock,
        };
        let size = (self.frame.width(), self.frame.height());
        if let (Some(page), Some(on)) = (self.pages.active_for(&self.form.row), &mut self.on_page) {
            if page.fingerprint == on.fingerprint {
                page.activate(&mut self.look, size, &view, &mut on.view, uid);
            }
        }
    }

    fn send(&self, message: &ToDaemon) {
        if let Err(e) = self.link.borrow().send(message) {
            log(
                WHO,
                format_args!("sending {}: {e}", reclogin::protocol::Framed::kind(message)),
            );
        }
    }

    /// Send a secret answer (`answer`, then the raw secret); `secret` is
    /// overwritten when the caller drops it.
    fn send_answer(&self, prompt_id: u64, secret: &Secret) {
        if let Err(e) = self.link.borrow().send_answer(prompt_id, secret) {
            log(WHO, format_args!("sending answer: {e}"));
        }
    }

    fn on_message(&mut self, message: ToGreeter, _handles: Vec<OwnedFd>) -> Next {
        match message {
            ToGreeter::State(mut state) => {
                // reclogind names the first layout in every state: the one
                // picked here stays while it is configured.
                if state
                    .layouts
                    .iter()
                    .any(|l| l.name == self.state.current_layout)
                {
                    state.current_layout = self.state.current_layout.clone();
                }
                if *state == self.state {
                    return Next::Continue;
                }
                let layout_changed = state.current_layout != self.state.current_layout
                    || state.layouts != self.state.layouts;
                self.state = *state;
                self.form.adopt(&self.state);
                if layout_changed {
                    if let Some(layout) = self
                        .state
                        .layouts
                        .iter()
                        .find(|l| l.name == self.state.current_layout)
                    {
                        self.input.set_layout(layout);
                    }
                }
            }
            // Not on a screen nobody sees; reclogind asks again.
            ToGreeter::PowerQuestion { .. } if self.paused => return Next::Continue,
            message @ (ToGreeter::AutoLogin { .. }
            | ToGreeter::Prompt { .. }
            | ToGreeter::Message { .. }
            | ToGreeter::Accepted { .. }
            | ToGreeter::Notice { .. }
            | ToGreeter::GoingDown { .. }
            | ToGreeter::PowerRefused { .. }
            | ToGreeter::PowerQuestion { .. }
            | ToGreeter::AuthResult { .. }) => {
                let out = self.form.receive(message, &self.state);
                self.send_all(out);
            }
            ToGreeter::Ping { seq } => {
                // Liveness: reclogind takes a greeter that does not answer
                // within ten seconds as hung.
                self.send(&ToDaemon::Pong { seq });
                return Next::Continue;
            }
            ToGreeter::Pause => {
                self.paused = true;
                self.form.left(&self.state);
                self.input.suspend();
                self.screen.pause();
                // The lid may open while the input devices are let go, and
                // only a closed one is reported when they are taken again.
                self.screen.set_lid(false);
                self.watch.paused();
                return Next::Continue;
            }
            ToGreeter::Resume => {
                self.paused = false;
                self.watch.resumed();
                self.input.resume();
            }
            ToGreeter::Quit => return Next::Quit,
            other @ (ToGreeter::Hello { .. }
            | ToGreeter::Display { .. }
            | ToGreeter::Device { .. }
            | ToGreeter::DeviceRefused { .. }) => {
                log(
                    WHO,
                    format_args!(
                        "unexpected {} ignored",
                        reclogin::protocol::Framed::kind(&other)
                    ),
                );
                return Next::Continue;
            }
        }
        self.dirty = true;
        Next::Continue
    }

    fn on_happening(&mut self, happening: Happening) {
        // Not the person's input: it wakes nothing by itself. The screens
        // are looked at again at once.
        if let Happening::Lid(closed) = happening {
            self.screen.set_lid(closed);
            self.watch.rescan_now();
            return;
        }
        let Some(happening) = self.admit(happening) else {
            self.dirty = true;
            return;
        };
        match happening {
            Happening::Key(reclogin::ui::form::Key::ToggleFallback) => {
                self.pages.fallback_only = !self.pages.fallback_only;
                log(
                    WHO,
                    format_args!(
                        "F1 pressed: {}",
                        if self.pages.fallback_only {
                            "switched to built-in login screen"
                        } else {
                            "switched to Agent Page"
                        }
                    ),
                );
            }
            Happening::Key(key) => {
                if let Some(action) = self.form.key(key, &self.state) {
                    self.act(action);
                }
            }
            Happening::CapsLock(on) => self.form.caps_lock = on,
            Happening::Pointer(x, y) => {
                if self.screen.move_pointer(x, y) {
                    self.soft_pointer = None;
                    return;
                }
                self.soft_pointer = Some((x, y));
            }
            Happening::Press(x, y) => {
                let touched = self.take_touch_down();
                // The last one drawn is on top (the session menu).
                let target = self
                    .hits
                    .iter()
                    .rev()
                    .find(|(area, _)| area.contains(x, y))
                    .map(|(_, t)| *t);
                if let Some(target) = target {
                    self.press(target);
                    self.after_press(target, touched);
                }
            }
            // Handled (and turned into presses) by `admit`.
            Happening::Release | Happening::Touch(..) | Happening::Lid(_) => {}
        }
        self.dirty = true;
    }

    fn press(&mut self, target: Target) {
        // An open session menu takes the click: an entry picks, anything
        // else closes it (the label itself toggles).
        if self.form.menu().is_some() {
            match target {
                Target::SessionOption(i) => {
                    if let Some(action) = self.form.pick_session(i, &self.state) {
                        self.act(action);
                    }
                }
                Target::Menu => {}
                Target::Session => self.form.close_menu(),
                _ => {
                    self.form.close_menu();
                    self.press_outside_menu(target);
                }
            }
            return;
        }
        self.press_outside_menu(target);
    }

    fn press_outside_menu(&mut self, target: Target) {
        if self.form.question().is_some() {
            self.press_question(target);
            return;
        }
        match target {
            Target::User(i) => {
                if let Some(user) = self.state.users.get(i) {
                    self.form.select(Row::User(user.name.clone()), &self.state);
                    self.form.entered(&self.state);
                }
            }
            Target::Guest => {
                self.form.select(Row::Guest, &self.state);
                self.form.entered(&self.state);
            }
            Target::OtherUser => {
                self.form.select(Row::Other, &self.state);
                self.form.entered(&self.state);
            }
            // The fields and buttons of a screen that waits for reclogind
            // take no focus (nothing may be typed or sent).
            Target::UserName | Target::Password | Target::LogIn | Target::EndGuest
                if !self.form.stage.listens() => {}
            Target::UserName => self.form.focus = Focus::UserName,
            Target::Password => self.form.focus = Focus::Password,
            Target::ShowPassword => self.form.show_password = !self.form.show_password,
            Target::LogIn => {
                self.form.focus = Focus::LogIn;
                if let Some(action) = self.form.key(reclogin::ui::form::Key::Enter, &self.state) {
                    self.act(action);
                }
            }
            Target::Cancel => self.act(Action::Cancel),
            Target::Session => self.form.open_menu(&self.state),
            Target::Layout => {
                if self.state.layouts.len() > 1 {
                    self.form.focus = Focus::Layout;
                    self.act(Action::NextLayout);
                }
            }
            Target::Power(action) => {
                if let Some(action) = self.form.press_power(action, &self.state) {
                    self.act(action);
                }
            }
            Target::EndGuest => {
                self.form.focus = Focus::EndGuest;
                self.act(Action::EndGuest);
            }
            Target::Page(uid) => self.act(Action::Page(uid)),
            Target::SessionOption(_) | Target::Menu | Target::Confirm | Target::Slot => {}
            Target::OnScreenKeyboard => reclogin::ui::osk::open(&mut self.form, &self.state),
            Target::Key(id) => self.press_key(id),
        }
    }

    /// A click while the power question is shown: "… anyway", "Cancel", a
    /// footer action, or the layout.
    fn press_question(&mut self, target: Target) {
        let Some(question) = self.form.question() else {
            return;
        };
        match target {
            Target::Confirm => self.act(Action::Power {
                action: question,
                confirmed: true,
            }),
            Target::Cancel => self.form.close_question(&self.state),
            Target::Power(action) => {
                self.form.focus = Focus::Power(action);
                if let Some(action) = self.form.press_power(action, &self.state) {
                    self.act(action);
                }
            }
            Target::Layout if self.state.layouts.len() > 1 => {
                self.form.focus = Focus::Layout;
                self.act(Action::NextLayout);
            }
            _ => {}
        }
    }

    /// Switch to the next configured layout: the keymap is compiled again
    /// (what is typed from now on, and the "Typed with the … layout." line,
    /// follow), and reclogind is told. It remembers nothing: the layout
    /// lasts until the greeter is restarted.
    fn next_layout(&mut self) {
        let layouts = &self.state.layouts;
        if layouts.len() < 2 {
            return;
        }
        let at = layouts
            .iter()
            .position(|l| l.name == self.state.current_layout)
            .unwrap_or(0);
        // One that cannot be loaded is passed over.
        for step in 1..layouts.len() {
            let next = &layouts[(at + step) % layouts.len()];
            if self.input.set_layout(next) {
                let name = next.name.clone();
                self.state.current_layout = name.clone();
                self.send(&ToDaemon::SetLayout { name });
                return;
            }
        }
    }

    fn act(&mut self, action: Action) {
        if action == Action::NextLayout {
            self.next_layout();
            return;
        }
        if let Action::Page(uid) = action {
            self.activate(uid);
            return;
        }
        let out = self.form.apply(action, &self.state);
        self.send_all(out);
    }

    fn send_all(&self, out: Vec<Outgoing>) {
        for one in out {
            match one {
                Outgoing::Message(message) => self.send(&message),
                Outgoing::Answer { prompt_id, secret } => self.send_answer(prompt_id, &secret),
            }
        }
    }
}

/// Draw via the active Agent Page (per-user if present, else system), falling
/// back immediately to the built-in login screen on any error or when F1 toggled it.
fn render_frame(
    look: &mut Look,
    pages: &mut PageStore,
    on_page: &mut Option<OnPage>,
    frame: &mut Pixmap,
    view: &login::View,
) -> Drawn {
    if let Some(page) = pages.active_for(&view.form.row) {
        // Another page starts anew.
        let on = match on_page.take() {
            Some(on) if on.fingerprint == page.fingerprint => on,
            _ => OnPage {
                fingerprint: page.fingerprint.clone(),
                view: PageView {
                    since: Some(page::Playing::new()),
                    ..PageView::first(&page.doc, view.state.reduced_motion)
                },
                began: Instant::now(),
            },
        };
        let on = on_page.insert(on);
        on.view.moment = Moment::At(on.began.elapsed().as_secs_f32());
        on.view.reduced = view.state.reduced_motion;
        on.view.focus = match view.form.focus {
            Focus::Page(uid) => Some(uid),
            _ => None,
        };
        match page.draw(look, frame, view, &on.view) {
            Ok(mut drawn) => {
                if let Some(playing) = drawn.playing.take() {
                    on.view.since = Some(playing);
                }
                return drawn;
            }
            Err(e) => {
                log(
                    WHO,
                    format_args!("Agent Page draw failed: {e:#}; falling back"),
                );
                pages.fallback_only = true;
            }
        }
    }
    *on_page = None;
    let mut painter = look.begin(frame);
    reclogin::ui::screens::draw(&mut painter, view);
    Drawn {
        hits: painter.into_hits(),
        ..Drawn::default()
    }
}

/// A little after the clock's next minute.
fn next_minute() -> Instant {
    let now = Local::now();
    let into = Duration::from_secs(u64::from(now.second()))
        + Duration::from_nanos(u64::from(now.nanosecond() % 1_000_000_000));
    Instant::now() + Duration::from_secs(60).saturating_sub(into) + Duration::from_millis(20)
}
