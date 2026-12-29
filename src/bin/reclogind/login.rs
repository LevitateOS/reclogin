//! Logging in, on `reclogind`'s side: one login at a time. How far it is, is
//! one state ([`Progress`], `attempt.rs`, `docs/states.md` part 2); this
//! module does what follows from it.
//!
//! `begin` chooses the session's console and starts a session worker
//! ([`crate::worker`]) for the person; the worker's questions and messages
//! go to the greeter as `prompt` and `message`, the greeter's `answer` (its
//! secret as the raw packet after it) and `cancel` go back. Once its PAM
//! session is open the worker says `ready_to_start`, and `reclogind` lets the
//! greeter go, gives the display up and shows that console, and checks that
//! it is shown. While the session runs no greeter runs. When the worker has
//! exited, `reclogind` starts a fresh greeter and shows the login console,
//! but only to someone still on the ended session's console (or on no
//! session); anyone who moved to another session stays there. A worker
//! that has not exited a minute after its desktop ended is ended, and the
//! login console never stays shown without a greeter starting on it.
//!
//! A worker is never killed to make room: `cancel` asks it to end, it
//! closes what it opened (PAM session, credentials, console) and exits, and
//! until it has, every `begin` is answered with "Try again in a moment.".
//! One that has not exited fifteen seconds after being asked is killed, and
//! `reclogind` gives its console back itself. A worker that goes away while
//! its desktop runs leaves the desktop to `reclogind`, which ends it (its
//! process group, and the X server's) before the login screen comes back.
//! Every `begin` gets exactly one `auth_result`, with its attempt's number;
//! a `cancel` that ends a login gets it when the worker is gone, and so does
//! an attempt whose worker ended before the greeter was let go without saying
//! `failed`. What is to be said about no attempt of the greeter's (a session
//! that did not start, a login lost with the greeter) is a `notice`, kept
//! until a greeter can show it.
//!
//! A worker announces the steps that must not be cut short (`hold`: the
//! guest's cleanup and home, opening and closing the PAM session); while it
//! is in one, neither the fifteen seconds after a cancel nor the minute
//! after its desktop ended lead to a kill, for up to two minutes.
//!
//! The X server's and the desktop's process groups are signalled by
//! `reclogind` only while their leader lives, which it checks through the
//! process descriptors the worker sends with `ready_to_start` and `started`
//! (a number alone could have been given to another process after the
//! worker reaped them). When a leader is gone, the rest of its group (the
//! desktop's or X server's own children that stayed in it) is left to the
//! login service: on LevitateOS logind ends the session's scope only with
//! `KillUserProcesses`, so such processes may run on until they end by
//! themselves; a guest's are ended by the guest's cleanup in any case.
//!
//! How the greeter itself is started, restarted and given up on belongs to
//! [`crate::supervise`]; this module only calls it.

use std::fs::OpenOptions;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use reclogin::log;
use reclogin::protocol::{Framed, MessageKind, Secret, ToDaemon, ToGreeter, Who};
use reclogin::wire::Channel;

use crate::attempt::{self, Due, Group, Over, Progress, Told, Why};
use crate::holder::Holder;
use crate::supervise::FALLBACK_CONSOLE;
use crate::worker::{self, FromWorker, SessionRef, ToWorker};
use crate::{guest, last, session, sessions, users, Daemon, Next, WHO};

const NO_SESSION: &str = "No desktop session is installed.";
const SESSION_GONE: &str = "The chosen session is no longer installed.";
const NO_CONSOLE: &str = "There is no free console for the session.";
const TRY_AGAIN: &str = "Try again in a moment.";

/// How often a running session's desktop is looked at (has it ended?). Short, so
/// a worker that hangs after its desktop ended is noticed within seconds.
const DESKTOP_LOOK_MS: libc::c_int = 5000;
const KDGETMODE: libc::c_ulong = 0x4B3B;
const KDSETMODE: libc::c_ulong = 0x4B3A;

/// The environment a worker starts with; PAM's modules read nothing else.
const WORKER_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

const VT_OPENQRY: libc::c_ulong = 0x5600;
const VT_GETSTATE: libc::c_ulong = 0x5603;

/// The login under way, and what is kept between logins.
#[derive(Default)]
pub struct Login {
    /// How far it is: A0 to A8.
    pub(crate) progress: Progress,
    /// Its worker, from A1 to A7.
    worker: Option<Worker>,
    /// The session the greeter chose (`choose_session`), checked at `begin`.
    chosen: Option<String>,
    next_prompt: u64,
    /// The greeter sent `answer` for this prompt: its next packet is the
    /// secret, raw.
    raw_answer: Option<u64>,
    /// The greeter generation `raw_answer` belongs to.
    seen_generation: u64,
    /// A line for the login screen, until a greeter has its display and
    /// state ([`Daemon::notice`]).
    notice: Option<String>,
    /// Whether `begin {who: guest}` may start a guest, set at start
    /// (`guest::at_start`); refused until then.
    pub(crate) guest: guest::Setting,
    /// `guest_rules_check = off` in `/etc/reclogin.conf`: the guest's worker
    /// does not check the polkit order again (`guest::rules_first`).
    pub(crate) guest_rules_unchecked: bool,
    /// The guest's cleanup child (`guest.rs`).
    pub(crate) cleaner: guest::Cleaner,
}

/// How a login was started: the person asked (`begin`), or `reclogind`'s
/// start-up did (`autologin.rs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Entry {
    Typed,
    Automatic,
}

/// The worker of a login, and what never changes during one.
struct Worker {
    child: Child,
    /// `None` once the worker closed it.
    channel: Option<Channel>,
    /// The greeter's number for this login, or `AUTOMATIC`.
    attempt: u64,
    /// The session's console, chosen at `begin`.
    console: u32,
    /// Who and what, for `last.rs` once the session has started.
    user: String,
    session: String,
    /// Whether the person began it or the start-up did.
    entry: Entry,
    /// A guest login (`guest.rs`): never remembered in `last.rs`; its
    /// cleanup is run again here when the worker did not finish it.
    guest: bool,
    /// Since when the worker is in a step it announced as not to be cut
    /// short (`hold`).
    hold_since: Option<Instant>,
    /// `Supervisor::generation` of the greeter that began this login; a
    /// replaced greeter cannot answer its questions.
    generation: u64,
}

impl Login {
    /// The worker's socket for `poll`, or -1 (ignored by `poll`).
    pub fn fd(&self) -> RawFd {
        self.worker
            .as_ref()
            .and_then(|w| w.channel.as_ref())
            .map_or(-1, |c| c.as_raw_fd())
    }

    /// Whether the greeter's next packet is a raw secret (`answer` came).
    pub fn expects_raw_answer(&self) -> bool {
        self.raw_answer.is_some()
    }

    /// Whether something here is timed, so the main loop wakes up often:
    /// a worker asked to end or exiting, a console switch being checked, a
    /// desktop left behind being ended.
    pub fn wants_tick(&self) -> bool {
        self.progress.timed() || self.worker.as_ref().is_some_and(|w| w.channel.is_none())
    }

    /// The running desktop.
    fn desktop(&self) -> Option<&Group> {
        match &self.progress {
            Progress::Running { opened, .. } => opened.desktop.as_ref(),
            Progress::NoLogin { .. }
            | Progress::Asking { .. }
            | Progress::Opening
            | Progress::Showing { .. }
            | Progress::Closing { .. }
            | Progress::Ending { .. }
            | Progress::Killed { .. }
            | Progress::LeftBehind { .. } => None,
        }
    }

    /// The running desktop leader's process descriptor for `poll`, or -1
    /// when none is watched (no running session, or no pidfd). Polling it
    /// avoids periodic wake-ups during an active session.
    pub fn desktop_fd(&self) -> RawFd {
        self.desktop().and_then(Group::leader_fd).unwrap_or(-1)
    }

    /// While a session runs without a pollable desktop `pidfd`: fallback
    /// poll interval so a worker that hangs after its desktop ended is
    /// still noticed.
    pub fn wait_ms(&self) -> Option<libc::c_int> {
        self.desktop()
            .is_some_and(|g| g.leader_fd().is_none())
            .then_some(DESKTOP_LOOK_MS)
    }

    /// The console of the session being started or running.
    fn session_console(&self) -> Option<u32> {
        let w = self.worker.as_ref()?;
        self.progress.with_desktop().then_some(w.console)
    }
}

impl Worker {
    fn send(&mut self, message: &ToWorker) {
        let Some(channel) = &self.channel else {
            return;
        };
        if let Err(e) = channel.send(message, &[]) {
            log(
                WHO,
                format_args!("sending {} to the worker: {e}", message.kind()),
            );
        }
    }

    /// `answer`, and the secret as the raw packet after it.
    fn send_answer(&mut self, secret: &Secret) {
        let Some(channel) = &self.channel else {
            return;
        };
        if let Err(e) = channel
            .send(&ToWorker::Answer, &[])
            .and_then(|()| channel.send_secret(secret))
        {
            log(WHO, format_args!("sending answer to the worker: {e}"));
        }
    }

    /// Whether the process has exited (and is reaped).
    fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }
}

/// Console `number` given back by `reclogind` after a worker that did not:
/// text mode if it was left in graphics mode (an X server killed), whatever
/// still has it cut off, owner root, group `tty`, mode 0620.
fn reset_console(number: u32) {
    let opened = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(format!("/dev/tty{number}"));
    let tty = match opened {
        Ok(tty) => tty,
        Err(e) => {
            log(WHO, format_args!("giving console {number} back: {e}"));
            return;
        }
    };
    let fd = tty.as_raw_fd();
    let mut mode: libc::c_int = 0;
    unsafe {
        if libc::ioctl(fd, KDGETMODE as _, &mut mode) == 0 && mode != 0 {
            libc::ioctl(fd, KDSETMODE as _, 0 as libc::c_long);
        }
    }
    session::give_console_back(fd);
    log(WHO, format_args!("console {number} given back to root"));
}

/// Start `reclogind --session-worker` with its socket as descriptor 3.
fn spawn_worker() -> io::Result<(Child, Channel)> {
    let (ours, theirs) = Channel::pair()?;
    let theirs = theirs.into_fd();
    let their_fd = theirs.as_raw_fd();
    let mut command = Command::new("/proc/self/exe");
    command
        .arg(worker::SWITCH)
        .env_clear()
        .env("PATH", WORKER_PATH)
        .stdin(Stdio::null())
        .current_dir("/");
    unsafe {
        command.pre_exec(move || {
            // Only async-signal-safe calls between fork and exec.
            let mut none: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut none);
            libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
            // reclogind gone: the worker ends the login (and its session).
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
            if their_fd == worker::SOCKET_FD {
                if libc::fcntl(their_fd, libc::F_SETFD, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
            } else if libc::dup2(their_fd, worker::SOCKET_FD) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn()?;
    drop(theirs);
    Ok((child, ours))
}

fn open_tty0() -> io::Result<std::fs::File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_CLOEXEC)
        .open("/dev/tty0")
}

#[repr(C)]
#[derive(Default)]
struct VtStat {
    v_active: libc::c_ushort,
    v_signal: libc::c_ushort,
    v_state: libc::c_ushort,
}

fn vt_state() -> io::Result<VtStat> {
    let tty0 = open_tty0()?;
    let mut state = VtStat::default();
    if unsafe { libc::ioctl(tty0.as_raw_fd(), VT_GETSTATE as _, &mut state) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(state)
}

/// A console for a session: the first one after the login console that no
/// one has open, so that consoles 1 to 6 keep their text logins. The
/// kernel's in-use bits cover consoles 1 to 15; past those the kernel's
/// own choice (`VT_OPENQRY`) is taken when it is after the login console.
fn free_console(login_console: u32) -> io::Result<u32> {
    let state = vt_state()?;
    for n in (login_console + 1)..16 {
        if state.v_state & (1 << n) == 0 {
            return Ok(n);
        }
    }
    let tty0 = open_tty0()?;
    let mut n: libc::c_int = -1;
    if unsafe { libc::ioctl(tty0.as_raw_fd(), VT_OPENQRY as _, &mut n) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if n > login_console as libc::c_int {
        Ok(n as u32)
    } else {
        Err(io::Error::other("no free console after the login console"))
    }
}

/// A typed user name PAM may be given: any account name, root included.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| !c.is_control() && !c.is_whitespace() && c != '/' && c != ':')
}

/// A wait status in words, for the log.
fn describe_status(status: i32) -> String {
    if status == -1 {
        "it never ran".into()
    } else if libc::WIFEXITED(status) {
        format!("exit code {}", libc::WEXITSTATUS(status))
    } else if libc::WIFSIGNALED(status) {
        format!("signal {}", libc::WTERMSIG(status))
    } else {
        format!("status {status}")
    }
}

impl Daemon {
    /// `begin`, `answer`, `cancel` and `choose_session` from the greeter.
    pub(crate) fn on_login_message(&mut self, message: ToDaemon) -> Next {
        match message {
            ToDaemon::Begin { attempt, who } => self.begin(attempt, who),
            ToDaemon::Answer { prompt_id } => {
                // The secret is the next packet (`on_raw_answer`).
                self.login.raw_answer = Some(prompt_id);
                Next::Continue
            }
            ToDaemon::Cancel { attempt } => {
                if self
                    .login
                    .worker
                    .as_ref()
                    .is_some_and(|w| w.attempt == attempt)
                {
                    self.cancel_login();
                } else {
                    // Its `auth_result` was sent already (or is on its way).
                    log(WHO, "cancel for no login under way passed over");
                }
                Next::Continue
            }
            ToDaemon::ChooseSession { id } => {
                self.login.chosen = Some(id);
                Next::Continue
            }
            other => {
                log(WHO, format_args!("{} is not a login message", other.kind()));
                Next::Continue
            }
        }
    }

    /// The person's cancel. Only while the login screen waits (A1, A2): its
    /// answer comes when the worker is gone.
    pub(crate) fn cancel_login(&mut self) {
        if self.login.progress.with_screen() {
            let _ = self.end_worker(Why::Cancelled);
        }
    }

    /// The system restarts or shuts down: a login the screen waits for ends.
    pub(crate) fn login_going_down(&mut self) -> Next {
        if !self.login.progress.with_screen() {
            return Next::Continue;
        }
        self.end_worker(Why::GoingDown)
    }

    /// Ask the worker to end, once, for this reason; it closes what it
    /// opened and exits.
    fn end_worker(&mut self, why: Why) -> Next {
        let progress = std::mem::take(&mut self.login.progress);
        let (next, told) = progress.end(why, Instant::now());
        self.login.progress = next;
        if told == Told::Ignored {
            return Next::Continue;
        }
        if let Some(w) = self.login.worker.as_mut() {
            w.send(&ToWorker::Cancel);
        }
        self.tell(told)
    }

    /// Tell the person what a change of the login under way means: its
    /// answer, or a line.
    fn tell(&mut self, told: Told) -> Next {
        let Some(w) = self.login.worker.as_ref() else {
            return Next::Continue;
        };
        self.tell_about(told, w.attempt, w.entry, w.generation)
    }

    /// An answer goes only to the greeter that began the login.
    fn tell_about(&mut self, told: Told, attempt: u64, entry: Entry, generation: u64) -> Next {
        let (text, answer) = match told {
            Told::Nothing | Told::Ignored => return Next::Continue,
            Told::Answer(text) => (entry.line(&text), true),
            Told::AnswerEnded => (String::new(), true),
            Told::Line(text) => (entry.line(&text), false),
            Told::AboutDesktop(text) => (text.to_string(), false),
        };
        // The automatic login has no greeter of its own: one that cannot be
        // told now says it when it has its display and state.
        let later = entry == Entry::Automatic && !text.is_empty() && !self.greeter.listens();
        if !answer || later {
            return self.notice(text);
        }
        if generation != self.supervisor.generation {
            return Next::Continue;
        }
        self.refuse(attempt, &text)
    }

    /// A line on the login screen about no attempt of its own: shown now, or
    /// by the next greeter that has its display and state.
    pub(crate) fn notice(&mut self, text: String) -> Next {
        self.keep_notice(text);
        self.send_notice()
    }

    pub(crate) fn keep_notice(&mut self, text: String) {
        self.login.notice = Some(text);
    }

    pub(crate) fn send_notice(&mut self) -> Next {
        if !self.greeter.listens() {
            return Next::Continue;
        }
        match self.login.notice.take() {
            Some(text) => self.send(&ToGreeter::Notice {
                kind: MessageKind::Error,
                text,
            }),
            None => Next::Continue,
        }
    }

    /// The greeter's packet after `answer`: the secret, raw. It goes to the
    /// worker when it answers the question open now, else it is dropped
    /// (overwritten).
    pub(crate) fn on_raw_answer(&mut self) -> Next {
        let Some(prompt_id) = self.login.raw_answer.take() else {
            return Next::Continue;
        };
        match self.greeter.channel.recv_secret() {
            Ok(Some(secret)) => {
                if let Some(w) = self.login.worker.as_mut() {
                    if w.generation == self.supervisor.generation
                        && self.login.progress.answer(prompt_id)
                    {
                        w.send_answer(&secret);
                        return Next::Continue;
                    }
                }
                log(WHO, "an answer to no open question was dropped");
                Next::Continue
            }
            Ok(None) => self.greeter_gone("closed its socket"),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                self.login.raw_answer = Some(prompt_id);
                Next::Continue
            }
            Err(e) => {
                log(WHO, format_args!("the greeter's answer: {e}"));
                Next::Continue
            }
        }
    }

    /// The answer to the greeter's `attempt`: it did not work.
    pub(crate) fn refuse(&mut self, attempt: u64, text: &str) -> Next {
        self.send(&ToGreeter::AuthResult {
            attempt,
            ok: false,
            text: text.into(),
        })
    }

    /// A login that did not start: the greeter's attempt is answered; about
    /// the automatic one, which it was not told of, there is a line.
    fn turn_away(&mut self, entry: Entry, attempt: u64, text: &str) -> Next {
        match entry {
            Entry::Typed => self.refuse(attempt, text),
            Entry::Automatic => self.notice(entry.line(text)),
        }
    }

    /// A login cannot start now (the last one is still ending, or failed a
    /// moment ago): said, and the attempt answered.
    fn try_again(&mut self, attempt: u64) -> Next {
        if let Next::Stop = self.send(&ToGreeter::Message {
            attempt,
            kind: MessageKind::Error,
            text: TRY_AGAIN.into(),
        }) {
            return Next::Stop;
        }
        self.refuse(attempt, "")
    }

    fn begin(&mut self, attempt: u64, who: Who) -> Next {
        // The screen cannot ask for this while it goes back to a session.
        if !self.login.progress.free(Instant::now()) || self.returning() {
            log(
                WHO,
                format_args!(
                    "begin while the last login is not over ({}); try again",
                    self.login.progress.name()
                ),
            );
            return self.try_again(attempt);
        }
        let (user, guest) = match who {
            Who::User { name } => {
                let listed = users::listable(Path::new("/etc/passwd"), Path::new("/etc/shells"))
                    .iter()
                    .any(|u| u.name == name);
                if !listed {
                    log(WHO, "begin for a user not in the list refused");
                    return self.refuse(attempt, worker::AUTH_FAILED);
                }
                (name, false)
            }
            Who::TypedUser { name } => {
                // Typing `guest` never starts a guest session, and fails
                // like a wrong password (docs/reclogin-guest.md, point 4).
                if !valid_name(&name) || name == guest::NAME {
                    return self.refuse(attempt, worker::AUTH_FAILED);
                }
                (name, false)
            }
            Who::Guest => {
                if let Some(text) = self.login.guest.refusal() {
                    log(WHO, format_args!("guest refused ({:?})", self.login.guest));
                    return self.refuse(attempt, text);
                }
                // A cleanup runs or failed (the screen should not have
                // offered Guest then).
                if let Some(text) = guest::not_ready() {
                    log(
                        WHO,
                        "guest refused: the guest's cleanup has not finished clean",
                    );
                    return self.refuse(attempt, text);
                }
                (guest::NAME.to_string(), true)
            }
        };
        self.start_login(user, guest, Entry::Typed, attempt, None)
    }

    /// The rest of a login once it is known who: the session (`wanted`, else
    /// the one the greeter chose, else the first installed), a console and
    /// a worker. Every refusal is answered to the greeter.
    pub(crate) fn start_login(
        &mut self,
        user: String,
        guest: bool,
        entry: Entry,
        attempt: u64,
        wanted: Option<String>,
    ) -> Next {
        if self.login.progress.busy() {
            return self.turn_away(entry, attempt, TRY_AGAIN);
        }
        let installed = sessions::installed(
            Path::new(sessions::WAYLAND_DIR),
            Path::new(sessions::X11_DIR),
        );
        let id = wanted.or_else(|| self.login.chosen.clone());
        let session = match &id {
            Some(id) => match installed.iter().find(|s| &s.id == id) {
                Some(s) => s,
                None => return self.turn_away(entry, attempt, SESSION_GONE),
            },
            None => match installed.first() {
                Some(s) => s,
                None => return self.turn_away(entry, attempt, NO_SESSION),
            },
        };
        let session = SessionRef {
            id: session.id.clone(),
            kind: session.kind,
        };
        // The console now, so that PAM knows it while authenticating.
        let console = match free_console(self.console.number) {
            Ok(number) => number,
            Err(e) => {
                log(WHO, format_args!("finding a console for the session: {e}"));
                return self.turn_away(entry, attempt, NO_CONSOLE);
            }
        };
        let (child, channel) = match spawn_worker() {
            Ok(pair) => pair,
            Err(e) => {
                log(WHO, format_args!("starting the session worker: {e}"));
                return self.turn_away(entry, attempt, attempt::BROKEN);
            }
        };
        let mut w = Worker {
            child,
            channel: Some(channel),
            attempt,
            console,
            user: user.clone(),
            session: session.id.clone(),
            entry,
            guest,
            hold_since: None,
            generation: self.supervisor.generation,
        };
        if guest {
            // The automatic login at start comes while the start's cleanup
            // runs: it waits for it.
            w.send(&ToWorker::StartGuest {
                session,
                console,
                wait: entry == Entry::Automatic,
                rules_check: !self.login.guest_rules_unchecked,
            });
        } else if entry == Entry::Automatic {
            w.send(&ToWorker::StartAuto {
                user: user.clone(),
                session,
                console,
            });
        } else {
            w.send(&ToWorker::Start {
                user: user.clone(),
                session,
                console,
            });
        }
        self.login.worker = Some(w);
        let progress = std::mem::take(&mut self.login.progress);
        self.login.progress = progress.begin().0;
        match entry {
            Entry::Typed => Next::Continue,
            Entry::Automatic => self.tell_automatic(),
        }
    }

    /// The automatic login runs (and the person was accepted): said to a
    /// greeter when it begins, and to one that replaced it.
    fn tell_automatic(&mut self) -> Next {
        let Some(w) = self.login.worker.as_ref() else {
            return Next::Continue;
        };
        if w.entry != Entry::Automatic
            || !self.login.progress.with_screen()
            || !self.greeter.listens()
        {
            return Next::Continue;
        }
        let (user, attempt) = (w.user.clone(), w.attempt);
        if let Next::Stop = self.send(&ToGreeter::AutoLogin { user }) {
            return Next::Stop;
        }
        if matches!(self.login.progress, Progress::Opening) {
            return self.send(&ToGreeter::Accepted { attempt });
        }
        Next::Continue
    }

    /// The worker's socket is readable.
    pub(crate) fn on_worker(&mut self) -> Next {
        let Some(w) = self.login.worker.as_mut() else {
            return Next::Continue;
        };
        let Some(channel) = &w.channel else {
            return Next::Continue;
        };
        match channel.recv::<FromWorker>() {
            Ok(Some((message, handles))) => self.on_worker_message(message, handles),
            Ok(None) => {
                // It is exiting: the rest happens when it has (`login_reap`).
                w.channel = None;
                self.login_reap()
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Next::Continue,
            Err(e) => {
                log(WHO, format_args!("from the session worker: {e}"));
                self.end_worker(Why::Impossible)
            }
        }
    }

    fn on_worker_message(&mut self, message: FromWorker, mut handles: Vec<OwnedFd>) -> Next {
        let Some(w) = self.login.worker.as_mut() else {
            return Next::Continue;
        };
        let now = Instant::now();
        let attempt = w.attempt;
        let state = self.login.progress.name();
        let passed_over = |what: &str| {
            log(
                WHO,
                format_args!("{what} from the worker passed over in state {state}"),
            );
        };
        match message {
            FromWorker::Hold { on } => {
                if on {
                    w.hold_since.get_or_insert(now);
                } else if w.hold_since.take().is_some() {
                    self.login.progress.hold_over(now);
                }
                Next::Continue
            }
            FromWorker::Prompt { kind, text } => {
                let id = self.login.next_prompt + 1;
                if !self.login.progress.question(id) {
                    passed_over("a question");
                    // From one that was asked to end it means nothing; after
                    // the account check it is a fault.
                    return self.end_worker(Why::Impossible);
                }
                self.login.next_prompt = id;
                self.send(&ToGreeter::Prompt {
                    attempt,
                    id,
                    kind,
                    text,
                })
            }
            FromWorker::Message { kind, text } => {
                if !self.login.progress.with_screen() {
                    passed_over("a message");
                    return Next::Continue;
                }
                self.send(&ToGreeter::Message {
                    attempt,
                    kind,
                    text,
                })
            }
            FromWorker::Failed { text } => {
                let progress = std::mem::take(&mut self.login.progress);
                let (next, told) = progress.failed(text, now);
                self.login.progress = next;
                self.tell(told)
            }
            FromWorker::Accepted => {
                let progress = std::mem::take(&mut self.login.progress);
                let (next, told) = progress.accepted();
                self.login.progress = next;
                if told == Told::Ignored {
                    return Next::Continue;
                }
                self.send(&ToGreeter::Accepted { attempt })
            }
            FromWorker::ReadyToStart {
                console,
                x_server,
                x_pidfd,
            } => {
                let own = w.console;
                let x_server = x_server.map(|g| Group::new(g, &mut handles, x_pidfd));
                let next_holder = self.holder.let_go();
                let mut said = Next::Continue;
                if console != own || !matches!(self.login.progress, Progress::Opening) {
                    log(
                        WHO,
                        format_args!(
                            "the worker is ready on console {console} (its own is {own}) in state {state}"
                        ),
                    );
                    said = self.end_worker(Why::Impossible);
                } else if next_holder.is_none() {
                    log(
                        WHO,
                        format_args!(
                            "no desktop can be shown now ({}); the login attempt ends",
                            self.holder.name()
                        ),
                    );
                    // Without a screen the greeter that began it has gone.
                    said = self.end_worker(if self.holder.is_no_monitor() {
                        Why::ScreenReplaced
                    } else {
                        Why::Impossible
                    });
                }
                // One being ended keeps the X server, to be tidied up.
                let progress = std::mem::take(&mut self.login.progress);
                let (next, told) = progress.ready(x_server, now);
                self.login.progress = next;
                let Some(next_holder) = next_holder.filter(|_| told != Told::Ignored) else {
                    return said;
                };
                self.let_greeter_go(next_holder, attempt);
                if let Err(e) = self.console.switch_to(console) {
                    log(WHO, format_args!("showing console {console}: {e}"));
                }
                Next::Continue
            }
            FromWorker::Started {
                console,
                desktop,
                pidfd,
            } => {
                let desktop = Group::new(desktop, &mut handles, pidfd);
                // Remembered only now that a session really started; never
                // the guest, who is not in the list.
                let who = (!w.guest).then(|| (w.user.clone(), w.session.clone()));
                let mut said = Next::Continue;
                if console != w.console || self.login.progress.with_screen() {
                    log(
                        WHO,
                        format_args!("a desktop started on console {console} in state {state}"),
                    );
                    said = self.end_worker(Why::Impossible);
                }
                let progress = std::mem::take(&mut self.login.progress);
                let (next, told) = progress.started(desktop, now);
                self.login.progress = next;
                if told == Told::Ignored {
                    return said;
                }
                if let Some((user, session)) = who {
                    last::session_started(&user, &session);
                }
                Next::Continue
            }
            FromWorker::Ended { status } => {
                log(
                    WHO,
                    format_args!("the session ended: {}", describe_status(status)),
                );
                let progress = std::mem::take(&mut self.login.progress);
                let (next, told) = progress.ended(status, now);
                self.login.progress = next;
                self.tell(told)
            }
        }
    }

    /// The greeter is told it succeeded, paused and stopped; the display
    /// and the input devices are given up. Its exit is marked as expected
    /// before anything is sent, so that one dying right then is not counted.
    fn let_greeter_go(&mut self, next: Holder, attempt: u64) {
        self.holder = next;
        self.logind.set_paused(true);
        self.supervisor.stopping(self.greeter.child.id());
        let _ = self.send(&ToGreeter::AuthResult {
            attempt,
            ok: true,
            text: String::new(),
        });
        let _ = self.send(&ToGreeter::Pause);
        self.inputs.revoke_all();
        self.display.give_up();
        self.stop_greeter();
    }

    /// On `SIGCHLD`, a closed worker socket, and each timed turn: if the
    /// worker has exited, finish with it.
    pub(crate) fn login_reap(&mut self) -> Next {
        // The guest's cleanup child, if one ended (`guest.rs`).
        if let Next::Stop = self.reap_guest_cleanup() {
            return Next::Stop;
        }
        let exited = self.login.worker.as_mut().is_some_and(Worker::exited);
        if !exited {
            return Next::Continue;
        }
        // What it sent before it ended (why a login failed, say) is read
        // first: its exit can be seen before its messages are.
        while let Some((message, handles)) = self
            .login
            .worker
            .as_ref()
            .and_then(|w| w.channel.as_ref())
            .filter(|channel| matches!(channel.wait_readable(0), Ok(true)))
            .and_then(|channel| channel.recv::<FromWorker>().ok().flatten())
        {
            if let Next::Stop = self.on_worker_message(message, handles) {
                return Next::Stop;
            }
        }
        let w = self.login.worker.take().expect("checked above");
        self.worker_exited(w)
    }

    fn worker_exited(&mut self, w: Worker) -> Next {
        self.holder = self.holder.session_over(w.console);
        // After every guest worker, however it ended (killed too), the
        // cleanup child runs, with the login service's `TerminateUser`, which
        // the worker must not ask for itself (`guest.rs`); Guest is not
        // offered until it finished clean.
        if w.guest {
            self.start_guest_cleanup("after the guest's worker");
        }
        let progress = std::mem::take(&mut self.login.progress);
        let (next, told, give_back) = progress.gone(w.console, Instant::now());
        if let Progress::LeftBehind { groups, .. } = &next {
            // Its desktop runs on, unlocked, on another console: end it
            // before the login screen comes back.
            log(
                WHO,
                format_args!(
                    "the session worker went away while its session ran; ending the session on console {}",
                    w.console
                ),
            );
            attempt::signal_groups(groups, libc::SIGTERM);
        }
        if give_back {
            reset_console(w.console);
        }
        self.login.progress = next;
        if let Told::Answer(_) = &told {
            log(WHO, "the session worker ended in the middle of a login");
        }
        if let Next::Stop = self.tell_about(told, w.attempt, w.entry, w.generation) {
            return Next::Stop;
        }
        self.maybe_return_to_login()
    }

    /// Back to the login screen once nothing of the last session is left.
    fn maybe_return_to_login(&mut self) -> Next {
        if self.login.progress.busy() {
            Next::Continue
        } else {
            self.return_to_login()
        }
    }

    /// After a session: a fresh greeter, started through the supervisor
    /// (which counts a greeter that fails to start), and the login console
    /// shown. A greeter started while the console is not yet shown gets the
    /// display and the state when it is (`Daemon::finish_handshake`). With
    /// no screen connected reclogind waits for one (`waiting.rs`), and
    /// console 1 takes the login console's place.
    fn return_to_login(&mut self) -> Next {
        if !self.holder.is_session() {
            return Next::Continue;
        }
        // While the greeter still counts as let go: who is logged in, read
        // again, decides below and goes to the new greeter.
        if let Next::Stop = self.logind_resume() {
            return Next::Stop;
        }
        let ended = match self.holder {
            Holder::Session { ended } => ended,
            Holder::Login
            | Holder::Elsewhere { .. }
            | Holder::HandingOver { .. }
            | Holder::ComingBack { .. }
            | Holder::NoMonitor { .. }
            | Holder::GaveUp => None,
        };
        self.login.chosen = None;
        let screen = self.find_screen();
        // Reopened once on failure, and checked to be still shown
        // (`console.rs`).
        let shown_now = screen
            && matches!(vt_state(), Ok(s) if u32::from(s.v_active) == self.console.number)
            && self.take_display_for_greeter().is_some();
        self.holder = if shown_now {
            Holder::Login
        } else {
            // A desktop the person went to is watched from now on.
            Holder::Elsewhere {
                front: self.desktop_in_front(),
            }
        };
        match self.supervisor.launch_until_up(&self.display, shown_now) {
            Ok(fresh) => self.greeter = fresh,
            Err(reason) => self.give_up(&reason),
        }
        if let Next::Stop = self.login_after_handshake() {
            return Next::Stop;
        }
        if !screen {
            // Asked before the console is given back, which leaves ours.
            let wanted = self.login_console_wanted(ended);
            self.wait_for_screen();
            if wanted {
                if let Err(e) = self.console.switch_to(FALLBACK_CONSOLE) {
                    log(WHO, format_args!("showing console {FALLBACK_CONSOLE}: {e}"));
                }
                if let Holder::NoMonitor { back, .. } = &mut self.holder {
                    *back = ended.map(|console| (console, Instant::now()));
                }
            }
            return Next::Continue;
        }
        // Only a person still on the ended session's console (or on no
        // session at all) is brought to the login screen; anyone who moved
        // to another session stays, and the greeter takes over when the
        // login console is next shown.
        if !shown_now {
            if self.login_console_wanted(ended) {
                if let Err(e) = self.console.switch_to(self.console.number) {
                    log(WHO, format_args!("showing the login console: {e}"));
                }
                if let Some(from) = ended.or(self.console.active()) {
                    self.holder = Holder::ComingBack {
                        from,
                        since: Instant::now(),
                    };
                }
            } else {
                log(
                    WHO,
                    "another session is shown; the login screen waits until its console is",
                );
            }
        }
        Next::Continue
    }

    /// The greeter has its display and state: what else is true goes with
    /// them (the automatic login under way, a restart that was accepted),
    /// and a line kept for its screen. Nothing for one still waiting.
    pub(crate) fn login_after_handshake(&mut self) -> Next {
        if !self.greeter.listens() {
            return Next::Continue;
        }
        if let Next::Stop = self.tell_automatic() {
            return Next::Stop;
        }
        if let Some(action) = self.logind.going_down() {
            if let Next::Stop = self.send(&ToGreeter::GoingDown { action }) {
                return Next::Stop;
            }
        }
        self.send_notice()
    }

    /// Called on `ACQUIRE_SIGNAL` once acknowledged. While a session is
    /// being started or runs, no greeter runs to draw on the login console
    /// (and with the console's keyboard off nobody could switch away from
    /// it), so the session's console is shown again. `None`: the usual
    /// handling applies.
    pub(crate) fn login_on_acquire(&mut self) -> Option<Next> {
        if !self.holder.is_session() {
            return None;
        }
        // No session starting or running, yet no greeter: the last one is
        // still closing (or its worker hangs). The login console never stays
        // shown with nobody on it: a greeter starts now.
        let Some(console) = self.login.session_console() else {
            log(
                WHO,
                "the login console is shown while the last session is still closing; starting the login screen",
            );
            return Some(self.return_to_login());
        };
        if let Err(e) = self.console.switch_to(console) {
            log(WHO, format_args!("showing console {console} again: {e}"));
        }
        Some(Next::Continue)
    }

    /// Once per turn of the main loop: a login attempt whose greeter was
    /// replaced (it crashed and the supervisor started another) is ended;
    /// a running session is not touched. The automatic login asks the
    /// greeter nothing and goes on with the new one, unless none is shown
    /// for want of a screen.
    pub(crate) fn login_check_greeter(&mut self) -> Next {
        let generation = self.supervisor.generation;
        if self.login.seen_generation != generation {
            self.login.seen_generation = generation;
            self.login.raw_answer = None;
        }
        if !self.login.progress.with_screen() {
            return Next::Continue;
        }
        let Some(w) = self.login.worker.as_mut() else {
            return Next::Continue;
        };
        if w.generation == generation {
            return Next::Continue;
        }
        if w.entry == Entry::Automatic && !self.holder.is_no_monitor() {
            w.generation = generation;
            return Next::Continue;
        }
        log(WHO, "the greeter was replaced; the login attempt ends");
        self.end_worker(Why::ScreenReplaced)
    }

    /// The timed part, run on every turn of the main loop: a worker asked
    /// to end that has not is killed; the session's console must be shown
    /// within `SHOW_WITHIN`; desktops left behind are ended.
    pub(crate) fn login_tick(&mut self) -> Next {
        let now = Instant::now();
        loop {
            let worker = self.login.worker.as_ref();
            let held = worker.and_then(|w| w.hold_since);
            let console = worker.map(|w| w.console);
            let pid = worker.map_or(0, |w| w.child.id());
            let progress = std::mem::take(&mut self.login.progress);
            let (next, due) = progress.tick(now, held, || {
                console.is_some() && vt_state().ok().map(|s| u32::from(s.v_active)) == console
            });
            self.login.progress = next;
            let said = match due {
                Due::Nothing => break,
                Due::Closing | Due::Shown => Next::Continue,
                Due::NotShown => {
                    log(
                        WHO,
                        format_args!(
                            "console {} was not shown within {} seconds; the session is cancelled",
                            console.unwrap_or(0),
                            attempt::SHOW_WITHIN.as_secs()
                        ),
                    );
                    self.end_worker(Why::NotShown)
                }
                // A worker whose desktop ended had a minute to close: it is
                // asked to end, and killed as soon as that is allowed (a
                // step that must not be cut short is respected).
                Due::TooLong => {
                    log(
                        WHO,
                        format_args!(
                            "THE SESSION WORKER (pid {pid}) DID NOT EXIT WITHIN {} SECONDS OF ITS DESKTOP ENDING; ENDING IT. Its PAM session may not be closed.",
                            attempt::CLOSE_WITHIN.as_secs()
                        ),
                    );
                    self.end_worker(Why::TooLong)
                }
                Due::Kill { held } => {
                    log(
                        WHO,
                        format_args!(
                            "THE SESSION WORKER (pid {pid}) DID NOT END WITHIN {} SECONDS OF BEING ASKED; KILLING IT. Its PAM session may not be closed.",
                            if held { attempt::HOLD_MOST } else { attempt::END_WAIT }.as_secs()
                        ),
                    );
                    if let Some(w) = self.login.worker.as_mut() {
                        let _ = w.child.kill();
                    }
                    Next::Continue
                }
                Due::KillLeft => {
                    if let Progress::LeftBehind {
                        groups, console, ..
                    } = &self.login.progress
                    {
                        log(
                            WHO,
                            format_args!(
                                "the session on console {console} did not end; killing it"
                            ),
                        );
                        attempt::signal_groups(groups, libc::SIGKILL);
                    }
                    Next::Continue
                }
                Due::AllGone { console } => {
                    self.holder = self.holder.session_over(console);
                    log(
                        WHO,
                        format_args!("the session on console {console} has ended"),
                    );
                    reset_console(console);
                    self.maybe_return_to_login()
                }
            };
            if let Next::Stop = said {
                return Next::Stop;
            }
        }
        if let Next::Stop = self.login_reap() {
            return Next::Stop;
        }
        // The login console shown, no greeter, and no session starting (a
        // session's console that never came, a worker still closing): a
        // greeter starts now, whatever the worker is doing.
        if self.holder.is_session()
            && self.login.session_console().is_none()
            && matches!(vt_state(), Ok(s) if u32::from(s.v_active) == self.console.number)
        {
            log(
                WHO,
                "the login console is shown with nobody on it; starting the login screen",
            );
            return self.return_to_login();
        }
        Next::Continue
    }

    /// reclogind is stopping. A login not yet running is asked to end and
    /// waited for (killed after `END_WAIT`). A running session is left to
    /// its worker, which outlives reclogind and closes it by itself; so is
    /// one whose desktop has just ended. Desktops left behind by a dead
    /// worker are killed now.
    pub(crate) fn end_login(&mut self) {
        let progress = std::mem::take(&mut self.login.progress);
        match progress {
            Progress::NoLogin { .. } => return,
            Progress::LeftBehind {
                groups, console, ..
            } => {
                attempt::signal_groups(&groups, libc::SIGKILL);
                reset_console(console);
                return;
            }
            Progress::Running { .. }
            | Progress::Closing {
                over: Over::Noticed,
                ..
            } => {
                log(
                    WHO,
                    format_args!(
                        "the session on console {} goes on without reclogind",
                        self.login.worker.as_ref().map_or(0, |w| w.console)
                    ),
                );
                return;
            }
            Progress::Asking { .. }
            | Progress::Opening
            | Progress::Showing { .. }
            | Progress::Closing { .. }
            | Progress::Ending { .. }
            | Progress::Killed { .. } => {}
        }
        let (mut progress, told) = progress.end(Why::Cancelled, Instant::now());
        let Some(mut w) = self.login.worker.take() else {
            return;
        };
        if told != Told::Ignored {
            w.send(&ToWorker::Cancel);
        }
        let deadline = Instant::now() + attempt::END_WAIT;
        while !w.exited() {
            if Instant::now() >= deadline {
                log(
                    WHO,
                    format_args!(
                        "THE SESSION WORKER (pid {}) DID NOT END WITHIN {} SECONDS; KILLING IT",
                        w.child.id(),
                        attempt::END_WAIT.as_secs()
                    ),
                );
                let _ = w.child.kill();
                let _ = w.child.wait();
                progress = progress.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let (left, _, give_back) = progress.gone(w.console, Instant::now());
        if let Progress::LeftBehind { groups, .. } = &left {
            attempt::signal_groups(groups, libc::SIGKILL);
            reset_console(w.console);
        } else if give_back {
            reset_console(w.console);
        }
    }
}
