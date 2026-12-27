//! Other people and power: who is logged in, returning to a running
//! session, and the power actions, on `reclogind`'s side.
//!
//! The login service (systemd-logind or elogind) is asked through a helper
//! process, `reclogind --login-service` ([`crate::loginhelper`]), because
//! the D-Bus library starts threads and this process must stay
//! single-threaded. The two talk over a socket pair with the crate's framing:
//! the helper sends a [`View`] (every session of class `user`, on any seat
//! or over the network, and which power actions are allowed) whenever it
//! changes, and answers requests (`activate`, `power`) with `done`. A
//! request it does not answer within 15 seconds fails for the greeter, and
//! the helper is ended and started again.
//!
//! - **While the helper is gone** (it died and waits out its back-off, or
//!   was never started) the view is empty: no logged-in marks, no power
//!   actions on the screen. Logging in does not use it and works.
//! - **The state** the greeter shows is rebuilt and sent again whenever the
//!   view changes ([`Daemon::view_changed`]).
//! - **Returning** ([`Daemon::on_return_to`]): the helper activates the
//!   user's newest session on `seat0`; once it says so, the greeter is
//!   paused and the display given up exactly as at a session start
//!   ([`Daemon::release_display`], the same steps as when the kernel asks
//!   for the console). The console comes back the usual way (`SIGUSR2`),
//!   and the paused greeter is resumed.
//! - **Who counts where**: the logged-in marks of the list, returning, and
//!   the foreground session use only sessions on `seat0` with a console
//!   ([`View::local`]); the power question names everyone with a session.
//! - **Power** ([`Daemon::on_power`]): refused unless the service allows
//!   it. A restart or shut down while people are logged in is a question
//!   reclogind asks (`power_question`, with who), and `confirmed` is
//!   honoured only for the same action, within a minute of that question,
//!   and only while nobody has logged in since; otherwise it asks again,
//!   whatever the greeter says. An accepted restart or shut down that has
//!   not happened 90 seconds later is given up, and the greeter is told.
//! - **Not stealing the display**: see [`Service::start`] and
//!   [`Daemon::view_changed`] (the foreground session).

use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use reclogin::log;
use reclogin::protocol::{Framed, LoggedIn, Power, PowerAction, ToGreeter};
use reclogin::wire::Channel;
use serde::{Deserialize, Serialize};

use crate::{console, Daemon, Next, WHO};

/// The hidden switch that makes `reclogind` the login-service helper.
pub const SWITCH: &str = "--login-service";

/// The helper's end of the socket.
pub const SOCKET_FD: i32 = 3;

/// What the helper starts with (it needs nothing but the bus socket).
const HELPER_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// How long start-up, and the return after a session, wait for a report.
const FIRST_REPORT: Duration = Duration::from_secs(2);
/// A helper that lived this long starts its next back-off from the least.
const LIVED_WELL: Duration = Duration::from_secs(60);
const BACK_OFF_LEAST: Duration = Duration::from_secs(1);
const BACK_OFF_MOST: Duration = Duration::from_secs(30);
/// After a return was accepted: how long the login console may stay shown
/// before the greeter takes the display back.
const RETURN_WITHIN: Duration = Duration::from_secs(5);
/// How long the helper has to answer a request.
const ANSWER_WITHIN: Duration = Duration::from_secs(15);
/// How long a `confirmed: true` may follow its question.
const QUESTION_LASTS: Duration = Duration::from_secs(60);
/// How long an accepted restart or shut down may take to happen.
const GOING_DOWN_WITHIN: Duration = Duration::from_secs(90);

const SERVICE_GONE: &str = "The login service is not available.";
const TRY_AGAIN: &str = "Try again in a moment.";

// ---------------------------------------------------------------------------
// the messages

/// One running session of class `user`, as the helper read it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SeatSession {
    pub id: String,
    pub user: String,
    pub uid: u32,
    /// `VTNr`; 0 when the session has no console.
    pub console: u32,
    /// `Type`: `wayland`, `x11`, `tty`, ...
    pub kind: String,
    /// `State`: `online` or `active`.
    pub state: String,
    /// `Desktop`: what the session was registered with (`XDG_SESSION_DESKTOP`).
    pub desktop: String,
    /// `Timestamp`, in seconds since the epoch, when the service gives it.
    pub since: Option<i64>,
    /// The seat; empty for a session on none (one over the network).
    #[serde(default)]
    pub seat: String,
    /// `Remote`: logged in over the network.
    #[serde(default)]
    pub remote: bool,
}

impl SeatSession {
    /// On `seat0` with a console of its own: what the list marks and what
    /// can be returned to.
    pub fn is_local(&self) -> bool {
        self.seat == "seat0" && self.console != 0
    }
}

/// Everything asked of the login service, put together.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct View {
    /// The service answered. When not, nothing else here is known.
    pub available: bool,
    /// Oldest first.
    pub sessions: Vec<SeatSession>,
    pub power: Power,
}

impl View {
    /// The sessions on `seat0` with a console ([`SeatSession::is_local`]).
    pub fn local(&self) -> impl Iterator<Item = &SeatSession> {
        self.sessions.iter().filter(|s| s.is_local())
    }

    /// Everyone with a running session, anywhere, in the order of first
    /// start; remote when none of their sessions is local.
    pub fn people(&self) -> Vec<LoggedIn> {
        let mut people: Vec<LoggedIn> = Vec::new();
        for session in &self.sessions {
            match people.iter_mut().find(|p| p.user == session.user) {
                Some(person) => person.remote &= session.remote,
                None => people.push(LoggedIn {
                    user: session.user.clone(),
                    remote: session.remote,
                }),
            }
        }
        people
    }

    /// The user names with a running session (anywhere), in the order of
    /// first start.
    pub fn users(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for session in &self.sessions {
            if !names.contains(&session.user) {
                names.push(session.user.clone());
            }
        }
        names
    }

    /// The newest local session of `user` (the one started last).
    fn newest_of(&self, user: &str) -> Option<&SeatSession> {
        self.local()
            .filter(|s| s.user == user)
            .max_by_key(|s| s.since.unwrap_or(0))
    }

    fn allows(&self, action: PowerAction) -> bool {
        match action {
            PowerAction::Sleep => self.power.sleep,
            PowerAction::Restart => self.power.restart,
            PowerAction::ShutDown => self.power.shut_down,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToHelper {
    /// Read everything again and report it.
    Refresh,
    /// Pause periodic polling while the greeter is away (a session launched
    /// by `reclogind` owns the display and reports are unused).
    Paused { on: bool },
    /// `ActivateSession(id)`. Answered with `done { request }`.
    Activate { request: u64, id: String },
    /// `Suspend`, `Reboot` or `PowerOff`, not interactive.
    Power { request: u64, action: PowerAction },
}

impl Framed for ToHelper {
    fn handles(&self) -> usize {
        0
    }

    fn kind(&self) -> &'static str {
        match self {
            ToHelper::Refresh => "refresh",
            ToHelper::Paused { .. } => "paused",
            ToHelper::Activate { .. } => "activate",
            ToHelper::Power { .. } => "power",
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromHelper {
    /// Sent first and whenever the view changed.
    Report(View),
    /// The answer to a request: `text` is the service's reason when `ok` is
    /// false.
    Done {
        request: u64,
        ok: bool,
        text: String,
    },
}

impl Framed for FromHelper {
    fn handles(&self) -> usize {
        0
    }

    fn kind(&self) -> &'static str {
        match self {
            FromHelper::Report(_) => "report",
            FromHelper::Done { .. } => "done",
        }
    }
}

// ---------------------------------------------------------------------------
// the helper, as the main process sees it

struct Helper {
    child: Child,
    /// reclogind's end, non-blocking.
    channel: Channel,
    since: Instant,
}

impl Helper {
    /// `SIGTERM`, unless it has ended and been reaped: its number may be
    /// another process's by then.
    fn ask_to_end(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            unsafe {
                libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
            }
        }
    }
}

/// The request waiting for the helper's `done`. One at a time.
enum Pending {
    Activate { request: u64, console: u32 },
    Power { request: u64, action: PowerAction },
}

/// The power question reclogind sent: for which action, when, and who was
/// logged in then.
struct Asked {
    action: PowerAction,
    at: Instant,
    users: Vec<String>,
}

/// What came from the helper.
enum Received {
    Nothing,
    /// A report; whether it differs from the view held.
    Report(bool),
    Done {
        request: u64,
        ok: bool,
        text: String,
    },
    Gone,
}

pub struct Service {
    helper: Option<Helper>,
    /// What the screen shows; empty while no helper reports.
    pub view: View,
    restart_at: Option<Instant>,
    back_off: Duration,
    next_request: u64,
    pending: Option<Pending>,
    /// When `pending` was sent.
    pending_since: Option<Instant>,
    /// The last power question sent to the greeter.
    asked: Option<Asked>,
    /// The console of a user session that is the one shown while the login
    /// console is not: one returned to, or the one that was shown when
    /// reclogind started. When that session ends and nothing else is shown,
    /// the login console is shown.
    pub foreground: Option<u32>,
    /// After a return was accepted: when to check that the login console is
    /// no longer the one shown.
    returning: Option<Instant>,
    /// A restart or shut down went through, at this moment: nothing more
    /// is asked until it happens or [`GOING_DOWN_WITHIN`] has passed.
    going_down: Option<(PowerAction, Instant)>,
    /// Periodic helper reads are paused while the greeter is away.
    paused: bool,
}

impl Service {
    pub fn new() -> Service {
        Service {
            helper: None,
            view: View::default(),
            restart_at: None,
            back_off: BACK_OFF_LEAST,
            next_request: 0,
            pending: None,
            pending_since: None,
            asked: None,
            foreground: None,
            returning: None,
            going_down: None,
            paused: false,
        }
    }

    /// Spawn the helper without waiting for its first report, so DRM open and
    /// driver probing can overlap with the D-Bus/logind handshake.
    pub fn spawn_only() -> Service {
        let mut service = Service::new();
        service.spawn();
        service
    }

    /// Wait (at most `FIRST_REPORT`) for the helper's first report.
    pub fn wait_first_report(&mut self) {
        let deadline = Instant::now() + FIRST_REPORT;
        loop {
            let Some(helper) = &self.helper else {
                return;
            };
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                log(WHO, "no report from the login service yet; going on");
                return;
            }
            match helper.channel.wait_readable(left.as_millis() as i32 + 1) {
                Ok(true) => match self.receive() {
                    Received::Report(_) => return,
                    Received::Gone => {
                        self.lost();
                        return;
                    }
                    _ => {}
                },
                _ => return,
            }
        }
    }

    /// Whether `console` is the console of a running user session on
    /// `seat0`.
    pub fn session_on(&self, console: u32) -> bool {
        console != 0 && self.view.local().any(|s| s.console == console)
    }

    fn spawn(&mut self) {
        match spawn_helper() {
            Ok((child, channel)) => {
                if let Err(e) = channel.set_nonblocking() {
                    log(WHO, format_args!("the login-service helper's socket: {e}"));
                }
                self.restart_at = None;
                self.helper = Some(Helper {
                    child,
                    channel,
                    since: Instant::now(),
                });
                if self.paused {
                    self.send(&ToHelper::Paused { on: true });
                }
            }
            Err(e) => {
                log(WHO, format_args!("starting the login-service helper: {e}"));
                self.schedule_restart(Duration::ZERO);
            }
        }
    }

    /// Signal the helper to stop without waiting (for parallel shutdown).
    pub fn begin_stop(&mut self) {
        if let Some(helper) = &mut self.helper {
            helper.ask_to_end();
        }
    }

    /// The helper's socket for `poll`, or -1 (ignored by `poll`).
    pub fn fd(&self) -> RawFd {
        self.helper.as_ref().map_or(-1, |h| h.channel.as_raw_fd())
    }

    /// How long `poll` may wait for something timed here, in milliseconds.
    pub fn wait_ms(&self) -> Option<libc::c_int> {
        let now = Instant::now();
        let mut at: Option<Instant> = None;
        if self.helper.is_none() {
            at = self.restart_at;
        }
        let timers = [
            self.returning,
            self.pending_since.map(|t| t + ANSWER_WITHIN),
            self.going_down.map(|(_, t)| t + GOING_DOWN_WITHIN),
        ];
        for t in timers.into_iter().flatten() {
            at = Some(at.map_or(t, |a| a.min(t)));
        }
        at.map(|t| {
            (t.saturating_duration_since(now).as_millis().min(60_000) as libc::c_int).max(10)
        })
    }

    fn send(&mut self, message: &ToHelper) -> bool {
        let Some(helper) = &self.helper else {
            return false;
        };
        match helper.channel.send(message, &[]) {
            Ok(()) => true,
            Err(e) => {
                log(
                    WHO,
                    format_args!(
                        "sending {} to the login-service helper: {e}",
                        message.kind()
                    ),
                );
                false
            }
        }
    }

    /// Ask for a fresh report.
    pub fn refresh(&mut self) {
        self.send(&ToHelper::Refresh);
    }

    /// Pause or resume periodic polling in the helper.
    pub fn set_paused(&mut self, on: bool) {
        if self.paused == on {
            return;
        }
        self.paused = on;
        self.send(&ToHelper::Paused { on });
    }

    fn receive(&mut self) -> Received {
        let Some(helper) = &self.helper else {
            return Received::Nothing;
        };
        match helper.channel.recv::<FromHelper>() {
            Ok(Some((FromHelper::Report(view), _))) => {
                let changed = view != self.view;
                self.view = view;
                Received::Report(changed)
            }
            Ok(Some((FromHelper::Done { request, ok, text }, _))) => {
                Received::Done { request, ok, text }
            }
            Ok(None) => Received::Gone,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Received::Nothing,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                log(WHO, format_args!("from the login-service helper: {e}"));
                Received::Nothing
            }
            Err(e) => {
                log(WHO, format_args!("from the login-service helper: {e}"));
                Received::Gone
            }
        }
    }

    fn schedule_restart(&mut self, lived: Duration) {
        let wait = if lived >= LIVED_WELL {
            self.back_off = BACK_OFF_LEAST;
            BACK_OFF_LEAST
        } else {
            self.back_off
        };
        self.back_off = (self.back_off * 2).min(BACK_OFF_MOST);
        self.restart_at = Some(Instant::now() + wait);
        log(
            WHO,
            format_args!(
                "the login-service helper starts again in {} s; no logged-in marks or power actions until it reports",
                wait.as_secs().max(1)
            ),
        );
    }

    /// The helper is gone: reaped, a restart planned, the view emptied.
    /// Returns whether the view changed.
    fn lost(&mut self) -> bool {
        if let Some(mut helper) = self.helper.take() {
            let _ = helper.child.kill();
            let _ = helper.child.wait();
            self.schedule_restart(helper.since.elapsed());
        }
        let changed = self.view != View::default();
        self.view = View::default();
        changed
    }

    /// Whether the helper process has exited.
    fn exited(&mut self) -> bool {
        self.helper
            .as_mut()
            .is_some_and(|h| !matches!(h.child.try_wait(), Ok(None)))
    }

    /// reclogind is stopping: ask the helper to exit cleanly, wait up to
    /// 500 ms in 5 ms steps, then force-kill.
    pub fn stop(&mut self) {
        if let Some(mut helper) = self.helper.take() {
            helper.ask_to_end();
            let deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < deadline {
                if !matches!(helper.child.try_wait(), Ok(None)) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = helper.child.kill();
            let _ = helper.child.wait();
        }
    }
}

/// Start `reclogind --login-service` with its socket as descriptor 3.
fn spawn_helper() -> io::Result<(Child, Channel)> {
    let (ours, theirs) = Channel::pair()?;
    let theirs = theirs.into_fd();
    let their_fd = theirs.as_raw_fd();
    let mut command = Command::new("/proc/self/exe");
    command
        .arg(SWITCH)
        .env_clear()
        .env("PATH", HELPER_PATH)
        .stdin(Stdio::null())
        .current_dir("/");
    unsafe {
        command.pre_exec(move || {
            // Only async-signal-safe calls between fork and exec.
            let mut none: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut none);
            libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
            // reclogind gone: the helper goes too.
            if libc::prctl(
                libc::PR_SET_PDEATHSIG,
                libc::SIGTERM as libc::c_ulong,
                0,
                0,
                0,
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            if their_fd == SOCKET_FD {
                if libc::fcntl(their_fd, libc::F_SETFD, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
            } else if libc::dup2(their_fd, SOCKET_FD) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn()?;
    drop(theirs);
    Ok((child, ours))
}

// ---------------------------------------------------------------------------
// what the daemon does with it

impl Daemon {
    /// The helper's socket is readable.
    pub(crate) fn on_logind(&mut self) -> Next {
        loop {
            match self.logind.receive() {
                Received::Nothing => return Next::Continue,
                Received::Report(changed) => {
                    if changed {
                        if let Next::Stop = self.view_changed() {
                            return Next::Stop;
                        }
                    }
                }
                Received::Done { request, ok, text } => {
                    if let Next::Stop = self.on_done(request, ok, text) {
                        return Next::Stop;
                    }
                }
                Received::Gone => return self.logind_lost(),
            }
        }
    }

    /// The timed part, on every turn of the main loop: a helper that
    /// exited is noted and started again after its back-off; a return that
    /// was accepted but did not take the display away is undone.
    pub(crate) fn logind_tick(&mut self) -> Next {
        if self.logind.exited() {
            if let Next::Stop = self.logind_lost() {
                return Next::Stop;
            }
        }
        let now = Instant::now();
        if self
            .logind
            .pending_since
            .is_some_and(|t| now.duration_since(t) >= ANSWER_WITHIN)
        {
            log(
                WHO,
                "the login-service helper did not answer within 15 seconds; starting it again",
            );
            self.logind.pending_since = None;
            if let Some(pending) = self.logind.pending.take() {
                if let Next::Stop =
                    self.request_failed(pending, "The login service did not answer.")
                {
                    return Next::Stop;
                }
            }
            if let Next::Stop = self.logind_lost() {
                return Next::Stop;
            }
        }
        if let Some((action, since)) = self.logind.going_down {
            if now.duration_since(since) >= GOING_DOWN_WITHIN {
                self.logind.going_down = None;
                log(
                    WHO,
                    format_args!(
                        "the system did not {} within {} seconds; power actions are offered again",
                        verb(action),
                        GOING_DOWN_WITHIN.as_secs()
                    ),
                );
                if let Next::Stop = self.send(&ToGreeter::PowerRefused {
                    text: format!("The system did not {}.", verb(action)),
                }) {
                    return Next::Stop;
                }
            }
        }
        if self.logind.helper.is_none() && self.logind.restart_at.is_some_and(|t| now >= t) {
            self.logind.spawn();
        }
        if self.logind.returning.is_some_and(|t| now >= t) {
            self.logind.returning = None;
            self.logind.foreground = None;
            if !self.shown && console::active_console() == Some(self.console.number) {
                log(
                    WHO,
                    "the session did not come to the front; the login screen stays",
                );
                if let Next::Stop = self.retake_display() {
                    return Next::Stop;
                }
                return self.send(&ToGreeter::AuthResult {
                    ok: false,
                    text: "The session did not come to the front.".into(),
                });
            }
        }
        Next::Continue
    }

    /// A session is over: the paused helper reads again, and its report is
    /// waited for (at most [`FIRST_REPORT`]), so that the list held is not
    /// the one from before the session.
    pub(crate) fn logind_resume(&mut self) -> Next {
        // What was sent before is read first.
        if let Next::Stop = self.on_logind() {
            return Next::Stop;
        }
        self.logind.set_paused(false);
        self.logind.refresh();
        let deadline = Instant::now() + FIRST_REPORT;
        while let Some(helper) = &self.logind.helper {
            let left = deadline.saturating_duration_since(Instant::now());
            let ms = left.as_millis() as i32;
            if left.is_zero() || !matches!(helper.channel.wait_readable(ms + 1), Ok(true)) {
                log(WHO, "no fresh report from the login service; going on");
                break;
            }
            match self.logind.receive() {
                Received::Report(changed) => {
                    if changed {
                        return self.view_changed();
                    }
                    break;
                }
                Received::Done { request, ok, text } => {
                    if let Next::Stop = self.on_done(request, ok, text) {
                        return Next::Stop;
                    }
                }
                Received::Nothing => {}
                Received::Gone => return self.logind_lost(),
            }
        }
        Next::Continue
    }

    /// The login console is shown again (`SIGUSR2`): nothing is being
    /// returned to or waited for, and the list is read again.
    pub(crate) fn logind_shown(&mut self) {
        self.logind.foreground = None;
        self.logind.returning = None;
        self.logind.refresh();
    }

    /// The helper is gone: no marks and no power actions until it is back;
    /// a request waiting for it fails.
    fn logind_lost(&mut self) -> Next {
        let changed = self.logind.lost();
        self.logind.pending_since = None;
        if let Some(pending) = self.logind.pending.take() {
            if let Next::Stop = self.request_failed(pending, SERVICE_GONE) {
                return Next::Stop;
            }
        }
        if changed {
            self.view_changed()
        } else {
            Next::Continue
        }
    }

    /// The view changed: reclogind's copy for new greeters, the greeter
    /// itself, and the foreground session.
    fn view_changed(&mut self) -> Next {
        self.supervisor.view = self.logind.view.clone();
        if !self.login.greeter_away() && !self.supervisor.handshake_pending {
            // A paused greeter takes the new state too; it draws it when
            // shown. A greeter started while the console was not shown gets
            // a fresh state with its display (`finish_handshake`).
            let state = self.supervisor.state();
            if let Next::Stop = self.send(&ToGreeter::State(Box::new(state))) {
                return Next::Stop;
            }
        }
        // The session in front (one returned to, or the one shown at start)
        // ended, and the login console is not shown: if nothing else took
        // its place, the login console is shown. A person on another
        // console (a text login, say) is left where they are.
        // While waiting for a screen (`waiting.rs`) there is none to show.
        if let Some(shown) = self.logind.foreground.filter(|_| self.waiting.is_none()) {
            let view = &self.logind.view;
            if view.available && !view.local().any(|s| s.console == shown) {
                self.logind.foreground = None;
                if !self.shown
                    && !self.login.greeter_away()
                    && console::active_console() == Some(shown)
                {
                    log(
                        WHO,
                        format_args!(
                            "the session on console {shown} ended; showing the login console"
                        ),
                    );
                    if let Err(e) = self.console.switch_to(self.console.number) {
                        log(WHO, format_args!("showing the login console: {e}"));
                    }
                }
            }
        }
        Next::Continue
    }

    /// The greeter paused, the inputs revoked and the display given up:
    /// what happens when the kernel asks for the console, and when a
    /// session is returned to.
    pub(crate) fn release_display(&mut self) {
        self.shown = false;
        self.greeter.stop_pinging();
        self.inputs.revoke_all();
        self.display.give_up();
        let _ = self.send(&ToGreeter::Pause);
    }

    /// The display taken back and the paused greeter resumed, when the
    /// login console is the one shown (`console.rs`).
    fn retake_display(&mut self) -> Next {
        if self.shown
            || self.waiting.is_some()
            || !self.console.is_shown()
            || self.login.greeter_away()
        {
            return Next::Continue;
        }
        self.show_greeter()
    }

    /// `return_to { user }`: bring the user's session to the front.
    pub(crate) fn on_return_to(&mut self, user: String) -> Next {
        let refuse = |this: &mut Daemon, text: &str| {
            this.send(&ToGreeter::AuthResult {
                ok: false,
                text: text.into(),
            })
        };
        if self.login.worker_busy() {
            return refuse(self, TRY_AGAIN);
        }
        if !self.logind.view.available {
            return refuse(self, SERVICE_GONE);
        }
        if self.logind.pending.is_some() {
            return refuse(self, TRY_AGAIN);
        }
        // Return is about local sessions only (`View::local`).
        let Some(session) = self.logind.view.newest_of(&user).cloned() else {
            // It ended since the screen was drawn: the next state says so.
            return refuse(self, "That session is not running any more.");
        };
        if session.console == 0 || session.console == self.console.number {
            return refuse(self, "That session has no screen of its own to return to.");
        }
        self.logind.next_request += 1;
        let request = self.logind.next_request;
        self.logind.pending = Some(Pending::Activate {
            request,
            console: session.console,
        });
        self.logind.pending_since = Some(Instant::now());
        let sent = self.logind.send(&ToHelper::Activate {
            request,
            id: session.id,
        });
        if sent {
            Next::Continue
        } else {
            self.logind.pending = None;
            refuse(self, SERVICE_GONE)
        }
    }

    /// `power { action, confirmed }` from the greeter.
    pub(crate) fn on_power(&mut self, action: PowerAction, confirmed: bool) -> Next {
        let refuse = |this: &mut Daemon, text: &str| {
            this.send(&ToGreeter::PowerRefused { text: text.into() })
        };
        if self.logind.going_down.is_some() {
            return Next::Continue;
        }
        if !self.logind.view.available {
            return refuse(self, SERVICE_GONE);
        }
        if !self.logind.view.allows(action) {
            return refuse(self, "The system does not allow that now.");
        }
        // Restart and shut down end other people's sessions: only after
        // reclogind's own question, whatever the greeter says. Sleep keeps
        // them.
        if matches!(action, PowerAction::Restart | PowerAction::ShutDown) {
            let users = self.logind.view.users();
            let answered = confirmed
                && self.logind.asked.as_ref().is_some_and(|asked| {
                    asked.action == action
                        && asked.at.elapsed() < QUESTION_LASTS
                        && users.iter().all(|u| asked.users.contains(u))
                });
            if !users.is_empty() && !answered {
                if confirmed {
                    log(
                        WHO,
                        format_args!(
                            "a confirmed {} without a current question; asking again",
                            verb(action)
                        ),
                    );
                }
                self.logind.asked = Some(Asked {
                    action,
                    at: Instant::now(),
                    users,
                });
                let people = self.logind.view.people();
                return self.send(&ToGreeter::PowerQuestion { action, people });
            }
        }
        if self.logind.pending.is_some() {
            return refuse(self, TRY_AGAIN);
        }
        self.logind.asked = None;
        self.logind.next_request += 1;
        let request = self.logind.next_request;
        self.logind.pending = Some(Pending::Power { request, action });
        self.logind.pending_since = Some(Instant::now());
        log(
            WHO,
            format_args!("asking the login service to {}", verb(action)),
        );
        if self.logind.send(&ToHelper::Power { request, action }) {
            Next::Continue
        } else {
            self.logind.pending = None;
            refuse(self, SERVICE_GONE)
        }
    }

    /// The helper answered a request.
    fn on_done(&mut self, request: u64, ok: bool, text: String) -> Next {
        let matches = match &self.logind.pending {
            Some(Pending::Activate { request: r, .. })
            | Some(Pending::Power { request: r, .. }) => *r == request,
            None => false,
        };
        if !matches {
            return Next::Continue;
        }
        let pending = self.logind.pending.take().expect("checked above");
        self.logind.pending_since = None;
        if !ok {
            let reason = if text.is_empty() {
                "No reason was given.".to_string()
            } else {
                text
            };
            return self.request_failed(pending, &reason);
        }
        match pending {
            Pending::Activate { console, .. } => {
                // The session's console comes to the front; the display goes
                // with it as at a session start. The kernel may have asked
                // for the console already: then this does nothing again.
                self.logind.foreground = Some(console);
                self.logind.returning = Some(Instant::now() + RETURN_WITHIN);
                let ok = self.send(&ToGreeter::AuthResult {
                    ok: true,
                    text: String::new(),
                });
                if let Next::Stop = ok {
                    return Next::Stop;
                }
                if self.shown {
                    self.release_display();
                }
                Next::Continue
            }
            Pending::Power { action, .. } => {
                log(WHO, format_args!("the login service will {}", verb(action)));
                if action != PowerAction::Sleep {
                    self.logind.going_down = Some((action, Instant::now()));
                }
                Next::Continue
            }
        }
    }

    /// A request failed (the service refused, or the helper went): the
    /// greeter hears why, and a display already given up is taken back.
    fn request_failed(&mut self, pending: Pending, reason: &str) -> Next {
        match pending {
            Pending::Activate { .. } => {
                log(
                    WHO,
                    format_args!("returning to the session failed: {reason}"),
                );
                self.logind.foreground = None;
                self.logind.returning = None;
                if !self.shown && console::active_console() == Some(self.console.number) {
                    if let Next::Stop = self.retake_display() {
                        return Next::Stop;
                    }
                }
                self.send(&ToGreeter::AuthResult {
                    ok: false,
                    text: format!("The session could not be brought to the front. {reason}"),
                })
            }
            Pending::Power { action, .. } => {
                log(WHO, format_args!("{} failed: {reason}", verb(action)));
                self.send(&ToGreeter::PowerRefused {
                    text: format!("Could not {}. {reason}", verb(action)),
                })
            }
        }
    }
}

fn verb(action: PowerAction) -> &'static str {
    match action {
        PowerAction::Sleep => "sleep",
        PowerAction::Restart => "restart",
        PowerAction::ShutDown => "shut down",
    }
}
