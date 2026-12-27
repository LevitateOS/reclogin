//! Logging in, on `reclogind`'s side: one login at a time.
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
//! Every `begin` gets exactly one `auth_result`; a `cancel` that ends a
//! login gets it when the worker is gone, and so does an attempt whose
//! worker ended before the greeter was let go without saying `failed`.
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

use crate::supervise::FALLBACK_CONSOLE;
use crate::worker::{self, FromWorker, SessionRef, ToWorker};
use crate::{guest, last, session, sessions, users, Daemon, Next, WHO};

const NO_SESSION: &str = "No desktop session is installed.";
const SESSION_GONE: &str = "The chosen session is no longer installed.";
const NO_CONSOLE: &str = "There is no free console for the session.";
const BROKEN: &str = "The login could not be completed.";
const TRY_AGAIN: &str = "Try again in a moment.";
const NOT_SHOWN: &str = "The desktop's screen could not be shown.";
const NOT_STARTED: &str = "The session could not be started.";

/// How long a worker asked to end has before it is killed.
const END_WAIT: Duration = Duration::from_secs(15);
/// How long a desktop left behind has after `SIGTERM` before `SIGKILL`.
const DESKTOP_END: Duration = Duration::from_secs(10);
/// How long the session's console has to become the one shown.
const SHOW_WITHIN: Duration = Duration::from_secs(5);
/// No new worker this soon after a failed or cancelled attempt.
const FAILURE_PAUSE: Duration = Duration::from_secs(1);
/// How long a worker whose desktop has ended has to close and exit.
const CLOSE_WITHIN: Duration = Duration::from_secs(60);
/// How long a step the worker announced as not to be cut short (`hold`)
/// keeps it from being killed.
const HOLD_MOST: Duration = Duration::from_secs(120);
/// How often a running session's desktop is looked at (has it ended?). Short, so
/// a worker that hangs after its desktop ended is noticed within seconds.
const DESKTOP_LOOK_MS: libc::c_int = 5000;
const KDGETMODE: libc::c_ulong = 0x4B3B;
const KDSETMODE: libc::c_ulong = 0x4B3A;

/// The environment a worker starts with; PAM's modules read nothing else.
const WORKER_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

const VT_OPENQRY: libc::c_ulong = 0x5600;
const VT_GETSTATE: libc::c_ulong = 0x5603;

/// The login under way.
#[derive(Default)]
pub struct Login {
    /// The session the greeter chose (`choose_session`), checked at `begin`.
    chosen: Option<String>,
    worker: Option<Worker>,
    next_prompt: u64,
    /// The greeter was let go for a session; a fresh one starts when the
    /// session has ended.
    greeter_away: bool,
    /// The greeter sent `answer` for this prompt: its next packet is the
    /// secret, raw.
    raw_answer: Option<u64>,
    /// The greeter generation `raw_answer` belongs to.
    seen_generation: u64,
    /// When the last attempt failed or was cancelled.
    last_failure: Option<Instant>,
    /// Desktops left by a worker that went away, being ended.
    orphans: Vec<Orphan>,
    /// A line for the next greeter's screen, sent once it has its state.
    notice: Option<String>,
    /// The console of the session that ended last, until the login screen
    /// came back: only from that console is the display taken (`console.rs`,
    /// `Daemon::login_console_wanted`).
    ended_console: Option<u32>,
    /// The login console (console 1 while waiting for a screen) was asked for
    /// from this ended session's console: asked again until that console is
    /// left (`Daemon::login_ask_again`).
    returning: Option<(u32, Instant)>,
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

struct Worker {
    child: Child,
    /// `None` once the worker closed it.
    channel: Option<Channel>,
    phase: Phase,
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
    /// The id of the question the greeter may answer now.
    prompt: Option<u64>,
    /// Asked to end (by the greeter, or by reclogind): what it still says
    /// is not passed on.
    cancelled: bool,
    /// The greeter's `cancel` ended this login: it gets its `auth_result`
    /// (with no text) when the worker is gone.
    owe_answer: bool,
    /// This attempt's `auth_result` was sent (a failure, the greeter let
    /// go, a refusal). One not sent when the worker is gone is sent then.
    answered: bool,
    /// Since when the worker is in a step it announced as not to be cut
    /// short (`hold`).
    hold_since: Option<Instant>,
    /// PAM accepted the person: the console may have been handed over.
    accepted: bool,
    /// When it was asked to end; killed `END_WAIT` later.
    ending_since: Option<Instant>,
    killed: bool,
    /// `Supervisor::generation` of the greeter that began this login; a
    /// replaced greeter cannot answer its questions.
    generation: u64,
    /// Process groups to end if the worker goes away without closing them.
    x_server: Option<Group>,
    desktop: Option<Group>,
    /// By when the session's console must be shown (after `ready_to_start`).
    show_by: Option<Instant>,
    /// Since when its desktop is known to have ended (or it said `failed`
    /// or `ended`): it has `CLOSE_WITHIN` to exit.
    closing_since: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// PAM's conversation and the account check.
    Asking,
    /// Accepted; the console is handed over and the PAM session opened.
    Opening,
    /// The session's console is being shown; the desktop starts.
    Starting,
    Running,
    /// The worker said `failed` or `ended`; it exits now.
    Done,
}

/// A process group the worker started (the X server's, the desktop's): its
/// number and its leader's process descriptor.
struct Group {
    pgid: libc::pid_t,
    leader: Option<OwnedFd>,
}

impl Group {
    fn new(pgid: libc::pid_t, handles: &mut Vec<OwnedFd>, sent: bool) -> Group {
        Group {
            pgid,
            leader: if sent { handles.pop() } else { None },
        }
    }

    /// Whether the leader still exists (a zombie counts: its number is not
    /// free yet), asked through its process descriptor
    /// (`pidfd_send_signal` with signal 0). Without a descriptor: unknown,
    /// so no.
    fn leader_alive(&self) -> bool {
        let Some(fd) = &self.leader else {
            return false;
        };
        self.pgid > 1
            && unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    fd.as_raw_fd(),
                    0,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                )
            } == 0
    }

    /// Whether the leader has exited (including as an unreaped zombie): a
    /// process descriptor becomes readable on `poll` as soon as the process
    /// exits, whereas `pidfd_send_signal(..., 0)` still succeeds on a zombie.
    fn leader_exited(&self) -> bool {
        let Some(fd) = &self.leader else {
            return !process_exists(self.pgid);
        };
        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let n = unsafe { libc::poll(&mut pfd, 1, 0) };
        if n > 0
            && pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
        {
            return true;
        }
        !self.leader_alive()
    }

    /// Signal the whole group, only while its leader lives: then its number
    /// cannot belong to anyone else.
    fn signal(&self, signal: libc::c_int) {
        if self.leader_alive() {
            unsafe {
                libc::kill(-self.pgid, signal);
            }
        }
    }
}

/// Process groups of a session whose worker went away, being ended.
struct Orphan {
    groups: Vec<Group>,
    console: u32,
    since: Instant,
    killed: bool,
}

impl Login {
    /// The worker's socket for `poll`, or -1 (ignored by `poll`).
    pub fn fd(&self) -> RawFd {
        self.worker
            .as_ref()
            .and_then(|w| w.channel.as_ref())
            .map_or(-1, |c| c.as_raw_fd())
    }

    /// Whether the greeter was let go for a session: its socket is not
    /// read and its exit is expected.
    pub fn greeter_away(&self) -> bool {
        self.greeter_away
    }

    /// Whether a login (or the end of one, or a desktop left behind) is
    /// still going on: returning to another session waits for it.
    pub fn worker_busy(&self) -> bool {
        self.worker.is_some() || !self.orphans.is_empty()
    }

    /// Whether the greeter's next packet is a raw secret (`answer` came).
    pub fn expects_raw_answer(&self) -> bool {
        self.raw_answer.is_some()
    }

    /// Whether something here is timed, so the main loop wakes up often:
    /// a worker asked to end or exiting, a console switch being checked, a
    /// desktop left behind being ended.
    pub fn wants_tick(&self) -> bool {
        !self.orphans.is_empty()
            || self.returning.is_some()
            || self.worker.as_ref().is_some_and(|w| {
                w.ending_since.is_some()
                    || w.show_by.is_some()
                    || w.channel.is_none()
                    || w.closing_since.is_some()
            })
    }

    /// The running desktop leader's process descriptor for `poll`, or -1
    /// when none is watched (no running session, no pidfd, or already
    /// closing). Polling it avoids periodic wake-ups during an active session.
    pub fn desktop_fd(&self) -> RawFd {
        self.worker
            .as_ref()
            .filter(|w| w.phase == Phase::Running && w.closing_since.is_none())
            .and_then(|w| w.desktop.as_ref())
            .and_then(|g| g.leader.as_ref())
            .map_or(-1, |fd| fd.as_raw_fd())
    }

    /// While a session runs without a pollable desktop `pidfd`: fallback
    /// poll interval so a worker that hangs after its desktop ended is
    /// still noticed.
    pub fn wait_ms(&self) -> Option<libc::c_int> {
        self.worker
            .as_ref()
            .is_some_and(|w| {
                w.phase == Phase::Running
                    && w.closing_since.is_none()
                    && w.desktop.as_ref().is_none_or(|g| g.leader.is_none())
            })
            .then_some(DESKTOP_LOOK_MS)
    }

    /// The console of the session being started or running.
    fn session_console(&self) -> Option<u32> {
        let w = self.worker.as_ref()?;
        match w.phase {
            Phase::Starting | Phase::Running if !w.cancelled => Some(w.console),
            _ => None,
        }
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

    /// Ask the worker to end; it closes what it opened and exits.
    fn cancel(&mut self) {
        if self.cancelled {
            return;
        }
        self.cancelled = true;
        self.prompt = None;
        self.show_by = None;
        self.ending_since = Some(Instant::now());
        self.send(&ToWorker::Cancel);
    }

    /// Whether the process has exited (and is reaped).
    fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    /// Its desktop's and X server's process groups whose leader still
    /// lives.
    fn take_groups_left(&mut self) -> Vec<Group> {
        [self.desktop.take(), self.x_server.take()]
            .into_iter()
            .flatten()
            .filter(Group::leader_alive)
            .collect()
    }

    /// Whether its desktop has ended: through the process descriptor when
    /// there is one (detecting unreaped zombies too), else by number.
    fn desktop_ended(&self) -> bool {
        self.desktop.as_ref().is_some_and(Group::leader_exited)
    }
}

/// Whether process `pid` still exists.
fn process_exists(pid: libc::pid_t) -> bool {
    pid > 1
        && (unsafe { libc::kill(pid, 0) } == 0
            || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH))
}

fn signal_groups(groups: &[Group], signal: libc::c_int) {
    for group in groups {
        group.signal(signal);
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
            ToDaemon::Begin { who } => self.begin(who),
            ToDaemon::Answer { prompt_id } => {
                // The secret is the next packet (`on_raw_answer`).
                self.login.raw_answer = Some(prompt_id);
                Next::Continue
            }
            ToDaemon::Cancel => {
                if let Some(w) = self.login.worker.as_mut() {
                    if matches!(w.phase, Phase::Asking | Phase::Opening) && !w.cancelled {
                        w.owe_answer = true;
                        w.cancel();
                    }
                }
                // Otherwise the attempt's `auth_result` was sent already
                // (or is on its way): it is the answer.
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
                    if w.phase == Phase::Asking && !w.cancelled && w.prompt == Some(prompt_id) {
                        w.prompt = None;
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

    pub(crate) fn refuse(&mut self, text: &str) -> Next {
        self.send(&ToGreeter::AuthResult {
            ok: false,
            text: text.into(),
        })
    }

    /// A login cannot start now (the last one is still ending, or failed a
    /// moment ago): said, and the attempt answered.
    fn try_again(&mut self) -> Next {
        if let Next::Stop = self.send(&ToGreeter::Message {
            kind: MessageKind::Error,
            text: TRY_AGAIN.into(),
        }) {
            return Next::Stop;
        }
        self.send(&ToGreeter::AuthResult {
            ok: false,
            text: String::new(),
        })
    }

    fn begin(&mut self, who: Who) -> Next {
        let recently_failed = self
            .login
            .last_failure
            .is_some_and(|t| t.elapsed() < FAILURE_PAUSE);
        if self.login.worker.is_some() || !self.login.orphans.is_empty() || recently_failed {
            log(WHO, "begin while the last login is still ending; try again");
            return self.try_again();
        }
        let (user, guest) = match who {
            Who::User { name } => {
                let listed = users::listable(Path::new("/etc/passwd"), Path::new("/etc/shells"))
                    .iter()
                    .any(|u| u.name == name);
                if !listed {
                    log(WHO, "begin for a user not in the list refused");
                    return self.refuse(worker::AUTH_FAILED);
                }
                (name, false)
            }
            Who::TypedUser { name } => {
                // Typing `guest` never starts a guest session, and fails
                // like a wrong password (docs/reclogin-guest.md, point 4).
                if !valid_name(&name) || name == guest::NAME {
                    return self.refuse(worker::AUTH_FAILED);
                }
                (name, false)
            }
            Who::Guest => {
                if let Some(text) = self.login.guest.refusal() {
                    log(WHO, format_args!("guest refused ({:?})", self.login.guest));
                    return self.refuse(text);
                }
                // A cleanup runs or failed (the screen should not have
                // offered Guest then).
                if let Some(text) = guest::not_ready() {
                    log(
                        WHO,
                        "guest refused: the guest's cleanup has not finished clean",
                    );
                    return self.refuse(text);
                }
                (guest::NAME.to_string(), true)
            }
        };
        self.start_login(user, guest, Entry::Typed, None)
    }

    /// The rest of a login once it is known who: the session (`wanted`, else
    /// the one the greeter chose, else the first installed), a console and
    /// a worker. Every refusal is answered to the greeter.
    pub(crate) fn start_login(
        &mut self,
        user: String,
        guest: bool,
        entry: Entry,
        wanted: Option<String>,
    ) -> Next {
        let installed = sessions::installed(
            Path::new(sessions::WAYLAND_DIR),
            Path::new(sessions::X11_DIR),
        );
        let id = wanted.or_else(|| self.login.chosen.clone());
        let session = match &id {
            Some(id) => match installed.iter().find(|s| &s.id == id) {
                Some(s) => s,
                None => return self.refuse(&entry.line(SESSION_GONE)),
            },
            None => match installed.first() {
                Some(s) => s,
                None => return self.refuse(&entry.line(NO_SESSION)),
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
                return self.refuse(&entry.line(NO_CONSOLE));
            }
        };
        let (child, channel) = match spawn_worker() {
            Ok(pair) => pair,
            Err(e) => {
                log(WHO, format_args!("starting the session worker: {e}"));
                return self.refuse(&entry.line(BROKEN));
            }
        };
        let mut w = Worker {
            child,
            channel: Some(channel),
            phase: Phase::Asking,
            console,
            user: user.clone(),
            session: session.id.clone(),
            entry,
            guest,
            prompt: None,
            cancelled: false,
            owe_answer: false,
            answered: false,
            hold_since: None,
            accepted: false,
            ending_since: None,
            killed: false,
            generation: self.supervisor.generation,
            x_server: None,
            desktop: None,
            show_by: None,
            closing_since: None,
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
                user,
                session,
                console,
            });
        } else {
            w.send(&ToWorker::Start {
                user,
                session,
                console,
            });
        }
        self.login.worker = Some(w);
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
                w.cancel();
                Next::Continue
            }
        }
    }

    fn on_worker_message(&mut self, message: FromWorker, mut handles: Vec<OwnedFd>) -> Next {
        let Some(w) = self.login.worker.as_mut() else {
            return Next::Continue;
        };
        if let FromWorker::Hold { on } = message {
            if on {
                w.hold_since.get_or_insert_with(Instant::now);
            } else if w.hold_since.take().is_some() && w.ending_since.is_some() {
                // Out of the step: the usual time to end begins now.
                w.ending_since = Some(Instant::now());
            }
            return Next::Continue;
        }
        if w.cancelled {
            // Not passed on; only what is needed to clean up after it.
            match message {
                FromWorker::Accepted => w.accepted = true,
                FromWorker::ReadyToStart {
                    x_server, x_pidfd, ..
                } => {
                    w.x_server = x_server.map(|g| Group::new(g, &mut handles, x_pidfd));
                }
                FromWorker::Started { desktop, pidfd, .. } => {
                    w.desktop = Some(Group::new(desktop, &mut handles, pidfd));
                }
                FromWorker::Failed { .. } | FromWorker::Ended { .. } => w.phase = Phase::Done,
                _ => {}
            }
            return Next::Continue;
        }
        match message {
            FromWorker::Prompt { kind, text } => {
                if w.phase != Phase::Asking {
                    log(WHO, "a question from the worker after the account check");
                    w.cancel();
                    return Next::Continue;
                }
                self.login.next_prompt += 1;
                let id = self.login.next_prompt;
                w.prompt = Some(id);
                self.send(&ToGreeter::Prompt { id, kind, text })
            }
            FromWorker::Message { kind, text } => self.send(&ToGreeter::Message { kind, text }),
            FromWorker::Failed { text } => {
                w.phase = Phase::Done;
                w.answered = true;
                let text = w.entry.line(&text);
                self.login.last_failure = Some(Instant::now());
                self.send(&ToGreeter::AuthResult { ok: false, text })
            }
            FromWorker::Accepted => {
                w.accepted = true;
                if w.phase == Phase::Asking {
                    w.phase = Phase::Opening;
                }
                Next::Continue
            }
            FromWorker::ReadyToStart {
                console,
                x_server,
                x_pidfd,
            } => {
                w.x_server = x_server.map(|g| Group::new(g, &mut handles, x_pidfd));
                w.answered = true;
                if w.phase != Phase::Opening || console != w.console {
                    log(
                        WHO,
                        format_args!(
                            "the worker is ready on console {console}, not its own {}",
                            w.console
                        ),
                    );
                    w.cancel();
                    return self.refuse(BROKEN);
                }
                w.phase = Phase::Starting;
                w.show_by = Some(Instant::now() + SHOW_WITHIN);
                self.let_greeter_go();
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
                w.desktop = Some(Group::new(desktop, &mut handles, pidfd));
                if w.phase == Phase::Starting && console == w.console {
                    w.phase = Phase::Running;
                    w.show_by = None;
                    // Remembered only now that a session really started;
                    // never the guest, who is not in the list.
                    if !w.guest {
                        let (user, session) = (w.user.clone(), w.session.clone());
                        last::session_started(&user, &session);
                    }
                }
                Next::Continue
            }
            FromWorker::Ended { status } => {
                log(
                    WHO,
                    format_args!("the session ended: {}", describe_status(status)),
                );
                w.phase = Phase::Done;
                // Never run, or the child could not set itself up (126) or
                // start its program (127): the next screen says so.
                let never_ran = status == -1
                    || (libc::WIFEXITED(status) && matches!(libc::WEXITSTATUS(status), 126 | 127));
                if never_ran && self.login.greeter_away {
                    self.login.notice = Some(w.entry.line(NOT_STARTED));
                }
                Next::Continue
            }
            FromWorker::Hold { .. } => Next::Continue,
        }
    }

    /// The greeter is told it succeeded, paused and stopped; the display
    /// and the input devices are given up. Its exit is marked as expected
    /// before anything is sent, so that one dying right then is not counted.
    fn let_greeter_go(&mut self) {
        self.login.greeter_away = true;
        self.logind.set_paused(true);
        self.supervisor.stopping(self.greeter.child.id());
        let _ = self.send(&ToGreeter::AuthResult {
            ok: true,
            text: String::new(),
        });
        let _ = self.send(&ToGreeter::Pause);
        self.inputs.revoke_all();
        self.display.give_up();
        self.shown = false;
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

    fn worker_exited(&mut self, mut w: Worker) -> Next {
        let clean = w.phase == Phase::Done && !w.killed;
        if self.login.greeter_away {
            self.login.ended_console = Some(w.console);
        }
        // Answers owed to a greeter that was replaced meanwhile are dropped.
        let same_greeter = w.generation == self.supervisor.generation;
        // After every guest worker, however it ended (killed too), the
        // cleanup child runs, with the login service's `TerminateUser`, which
        // the worker must not ask for itself (`guest.rs`); Guest is not
        // offered until it finished clean.
        if w.guest {
            self.start_guest_cleanup("after the guest's worker");
        }
        if !clean {
            let left = w.take_groups_left();
            if !left.is_empty() {
                // Its desktop runs on, unlocked, on another console: end it
                // before the login screen comes back.
                log(
                    WHO,
                    format_args!(
                        "the session worker went away while its session ran; ending the session on console {}",
                        w.console
                    ),
                );
                signal_groups(&left, libc::SIGTERM);
                self.login.orphans.push(Orphan {
                    groups: left,
                    console: w.console,
                    since: Instant::now(),
                    killed: false,
                });
            } else if w.accepted || w.killed {
                reset_console(w.console);
            }
        }
        if w.cancelled || !clean {
            self.login.last_failure = Some(Instant::now());
        }
        // Exactly one `auth_result` per attempt: one not yet sent goes now,
        // empty after the greeter's own cancel, else why it did not work.
        if !w.answered && !self.login.greeter_away && same_greeter {
            let text = if w.owe_answer {
                String::new()
            } else {
                log(WHO, "the session worker ended in the middle of a login");
                w.entry.line(BROKEN)
            };
            if let Next::Stop = self.send(&ToGreeter::AuthResult { ok: false, text }) {
                return Next::Stop;
            }
        }
        self.maybe_return_to_login()
    }

    /// Back to the login screen once nothing of the last session is left.
    fn maybe_return_to_login(&mut self) -> Next {
        if self.login.worker.is_none() && self.login.orphans.is_empty() {
            self.return_to_login()
        } else {
            Next::Continue
        }
    }

    /// After a session: a fresh greeter, started through the supervisor
    /// (which counts a greeter that fails to start), and the login console
    /// shown. A greeter started while the console is not yet shown gets the
    /// display and the state when it is (`Daemon::finish_handshake`). With
    /// no screen connected reclogind waits for one (`waiting.rs`), and
    /// console 1 takes the login console's place.
    fn return_to_login(&mut self) -> Next {
        if !self.login.greeter_away {
            return Next::Continue;
        }
        // While the greeter still counts as away: who is logged in, read
        // again, decides below and goes to the new greeter.
        if let Next::Stop = self.logind_resume() {
            return Next::Stop;
        }
        self.login.greeter_away = false;
        self.login.chosen = None;
        let ended = self.login.ended_console.take();
        let screen = self.find_screen();
        let mut shown_now =
            screen && matches!(vt_state(), Ok(s) if u32::from(s.v_active) == self.console.number);
        if shown_now {
            // Reopened once on failure, and checked to be still shown
            // (`console.rs`).
            shown_now = self.take_display_for_greeter().is_some();
            self.shown = shown_now;
        }
        if !screen {
            self.shown = false;
        }
        match self.supervisor.launch_until_up(&self.display, self.shown) {
            Ok(fresh) => self.greeter = fresh,
            Err(reason) => self.give_up(&reason),
        }
        if !self.supervisor.handshake_pending {
            if let Next::Stop = self.login_after_handshake() {
                return Next::Stop;
            }
        }
        if !screen {
            // Asked before the console is given back, which leaves ours.
            let wanted = self.login_console_wanted(ended);
            self.wait_for_screen();
            if wanted {
                if let Err(e) = self.console.switch_to(FALLBACK_CONSOLE) {
                    log(WHO, format_args!("showing console {FALLBACK_CONSOLE}: {e}"));
                }
                self.login.returning = ended.map(|console| (console, Instant::now()));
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
                self.login.returning = ended.map(|console| (console, Instant::now()));
            } else {
                log(
                    WHO,
                    "another session is shown; the login screen waits until its console is",
                );
            }
        }
        Next::Continue
    }

    /// The greeter has its display and state: a line kept for its screen
    /// (why the last session did not start) is shown now.
    pub(crate) fn login_after_handshake(&mut self) -> Next {
        match self.login.notice.take() {
            Some(text) => self.send(&ToGreeter::AuthResult { ok: false, text }),
            None => Next::Continue,
        }
    }

    /// Called on `ACQUIRE_SIGNAL` once acknowledged. While a session is
    /// being started or runs, no greeter runs to draw on the login console
    /// (and with the console's keyboard off nobody could switch away from
    /// it), so the session's console is shown again. `None`: the usual
    /// handling applies.
    pub(crate) fn login_on_acquire(&mut self) -> Option<Next> {
        if !self.login.greeter_away {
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
    pub(crate) fn login_check_greeter(&mut self) {
        let generation = self.supervisor.generation;
        if self.login.seen_generation != generation {
            self.login.seen_generation = generation;
            self.login.raw_answer = None;
        }
        if let Some(w) = self.login.worker.as_mut() {
            if matches!(w.phase, Phase::Asking | Phase::Opening)
                && !w.cancelled
                && w.generation != generation
            {
                if w.entry == Entry::Automatic && self.waiting.is_none() {
                    w.generation = generation;
                } else {
                    log(WHO, "the greeter was replaced; the login attempt ends");
                    w.cancel();
                }
            }
        }
    }

    /// The kernel forgets a switch away from a console whose session has not
    /// given it back yet (a session ended from outside, whose desktop still
    /// runs): ask again, for ten seconds, while that console is still shown.
    /// While waiting for a screen (`waiting.rs`) console 1 is asked for, else
    /// the login console.
    fn login_ask_again(&mut self) {
        let Some((ended, since)) = self.login.returning else {
            return;
        };
        if self.login.worker.is_some()
            || self.console.active() != Some(ended)
            || since.elapsed() >= Duration::from_secs(10)
        {
            self.login.returning = None;
            return;
        }
        let wanted = match self.waiting {
            Some(_) => FALLBACK_CONSOLE,
            None => self.console.number,
        };
        if let Err(e) = self.console.switch_to(wanted) {
            log(WHO, format_args!("showing console {wanted} again: {e}"));
        }
    }

    /// The timed part, run on every turn of the main loop: a worker asked
    /// to end that has not is killed; the session's console must be shown
    /// within `SHOW_WITHIN`; desktops left behind are ended.
    pub(crate) fn login_tick(&mut self) -> Next {
        let now = Instant::now();
        self.login_ask_again();
        if let Some(w) = self.login.worker.as_mut() {
            // A worker whose desktop ended has a minute to close; then it is
            // asked to end and killed at once by the step below (which is
            // where a step that must not be cut short is respected).
            if w.closing_since.is_none()
                && (w.phase == Phase::Done || (w.phase == Phase::Running && w.desktop_ended()))
            {
                w.closing_since = Some(now);
            }
            if let Some(since) = w.closing_since {
                if w.ending_since.is_none()
                    && !w.killed
                    && now.duration_since(since) >= CLOSE_WITHIN
                {
                    log(
                        WHO,
                        format_args!(
                            "THE SESSION WORKER (pid {}) DID NOT EXIT WITHIN {} SECONDS OF ITS DESKTOP ENDING; ENDING IT. Its PAM session may not be closed.",
                            w.child.id(),
                            CLOSE_WITHIN.as_secs()
                        ),
                    );
                    w.cancel();
                    w.ending_since = now.checked_sub(END_WAIT);
                }
            }
            // The kill step, for both timers above. A step the worker
            // announced as not to be cut short (`hold`) holds it off, for up
            // to `HOLD_MOST`; after the step it gets `END_WAIT` again.
            if let Some(since) = w.ending_since {
                let due = match w.hold_since {
                    Some(held) => now.duration_since(held) >= HOLD_MOST,
                    None => now.duration_since(since) >= END_WAIT,
                };
                if !w.killed && due {
                    log(
                        WHO,
                        format_args!(
                            "THE SESSION WORKER (pid {}) DID NOT END WITHIN {} SECONDS OF BEING ASKED; KILLING IT. Its PAM session may not be closed.",
                            w.child.id(),
                            if w.hold_since.is_some() { HOLD_MOST } else { END_WAIT }.as_secs()
                        ),
                    );
                    let _ = w.child.kill();
                    w.killed = true;
                }
            }
            if let Some(by) = w.show_by {
                let active = vt_state().ok().map(|s| u32::from(s.v_active));
                if active == Some(w.console) {
                    w.show_by = None;
                } else if now >= by {
                    log(
                        WHO,
                        format_args!(
                            "console {} was not shown within {} seconds; the session is cancelled",
                            w.console,
                            SHOW_WITHIN.as_secs()
                        ),
                    );
                    self.login.notice = Some(NOT_SHOWN.into());
                    w.cancel();
                }
            }
        }
        if let Next::Stop = self.login_reap() {
            return Next::Stop;
        }
        // The login console shown, no greeter, and no session starting (a
        // session's console that never came, a worker still closing): a
        // greeter starts now, whatever the worker is doing.
        if self.login.greeter_away
            && self.login.session_console().is_none()
            && matches!(vt_state(), Ok(s) if u32::from(s.v_active) == self.console.number)
        {
            log(
                WHO,
                "the login console is shown with nobody on it; starting the login screen",
            );
            return self.return_to_login();
        }

        let mut finished = false;
        let mut i = 0;
        while i < self.login.orphans.len() {
            let orphan = &mut self.login.orphans[i];
            orphan.groups.retain(Group::leader_alive);
            if orphan.groups.is_empty() {
                let console = orphan.console;
                self.login.orphans.remove(i);
                if self.login.greeter_away {
                    self.login.ended_console = Some(console);
                }
                log(
                    WHO,
                    format_args!("the session on console {console} has ended"),
                );
                reset_console(console);
                finished = true;
                continue;
            }
            if !orphan.killed && now.duration_since(orphan.since) >= DESKTOP_END {
                log(
                    WHO,
                    format_args!(
                        "the session on console {} did not end; killing it",
                        orphan.console
                    ),
                );
                signal_groups(&orphan.groups, libc::SIGKILL);
                orphan.killed = true;
            }
            i += 1;
        }
        if finished {
            return self.maybe_return_to_login();
        }
        Next::Continue
    }

    /// reclogind is stopping. A login not yet running is asked to end and
    /// waited for (killed after `END_WAIT`). A running session is left to
    /// its worker, which outlives reclogind and closes it by itself.
    /// Desktops left behind by a dead worker are killed now.
    pub(crate) fn end_login(&mut self) {
        for orphan in self.login.orphans.drain(..) {
            signal_groups(&orphan.groups, libc::SIGKILL);
            reset_console(orphan.console);
        }
        let Some(mut w) = self.login.worker.take() else {
            return;
        };
        if w.phase == Phase::Running && !w.cancelled {
            log(
                WHO,
                format_args!(
                    "the session on console {} goes on without reclogind",
                    w.console
                ),
            );
            return;
        }
        w.cancel();
        let deadline = Instant::now() + END_WAIT;
        while !w.exited() {
            if Instant::now() >= deadline {
                log(
                    WHO,
                    format_args!(
                        "THE SESSION WORKER (pid {}) DID NOT END WITHIN {} SECONDS; KILLING IT",
                        w.child.id(),
                        END_WAIT.as_secs()
                    ),
                );
                let _ = w.child.kill();
                let _ = w.child.wait();
                w.killed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if w.killed || w.phase != Phase::Done {
            let left = w.take_groups_left();
            signal_groups(&left, libc::SIGKILL);
            if w.accepted || w.killed {
                reset_console(w.console);
            }
        }
    }
}
