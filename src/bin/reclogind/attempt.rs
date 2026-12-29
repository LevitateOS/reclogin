//! How far the login is: one state at a time (`docs/states.md`, part 2, A0
//! to A8).
//!
//! `login.rs` holds one [`Progress`] and does what follows from it; here is
//! only what may follow what. Each event has one function that takes the
//! state and gives the next one, with what the person is told ([`Told`]).
//! What is true in one state only is inside it: the number of PAM's open
//! question, why a login is being ended and whether the login screen still
//! waits for its answer, and the processes of a session that may be left.
//!
//! The answer to the login screen follows from the state: it is owed in A1
//! and A2, and in A6 and A7 when they came from there (`owed`). Every way out
//! of those gives it once.

use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

/// How long a worker asked to end has before it is killed.
pub const END_WAIT: Duration = Duration::from_secs(15);
/// How long a desktop left behind has after `SIGTERM` before `SIGKILL`.
pub const DESKTOP_END: Duration = Duration::from_secs(10);
/// How long the session's console has to become the one shown.
pub const SHOW_WITHIN: Duration = Duration::from_secs(5);
/// No new worker this soon after a failed or cancelled attempt.
pub const FAILURE_PAUSE: Duration = Duration::from_secs(1);
/// How long a worker whose desktop has ended has to close and exit.
pub const CLOSE_WITHIN: Duration = Duration::from_secs(60);
/// How long a step the worker announced as not to be cut short (`hold`)
/// keeps it from being killed.
pub const HOLD_MOST: Duration = Duration::from_secs(120);
/// A desktop that ends with an error this soon stopped "right after it
/// started".
pub const RIGHT_AFTER: Duration = Duration::from_secs(10);

pub const BROKEN: &str = "The login could not be completed.";
pub const NOT_SHOWN: &str = "The desktop's screen could not be shown.";
pub const NOT_STARTED: &str = "The session could not be started.";
pub const STOPPED_EARLY: &str = "The desktop stopped right after it started.";
pub const WORKER_GONE: &str = "The desktop was ended, because the program behind it stopped.";
pub const SCREEN_AGAIN: &str = "The login screen had to start again.";

/// A process group the worker started (the X server's, the desktop's): its
/// number and its leader's process descriptor.
pub struct Group {
    pgid: libc::pid_t,
    leader: Option<OwnedFd>,
}

impl Group {
    /// `sent`: the leader's process descriptor came with the message.
    pub fn new(pgid: libc::pid_t, handles: &mut Vec<OwnedFd>, sent: bool) -> Group {
        Group {
            pgid,
            leader: if sent { handles.pop() } else { None },
        }
    }

    pub fn leader_fd(&self) -> Option<RawFd> {
        self.leader.as_ref().map(|fd| fd.as_raw_fd())
    }

    /// Whether the leader still exists (a zombie counts: its number is not
    /// free yet), asked through its process descriptor
    /// (`pidfd_send_signal` with signal 0). Without a descriptor: unknown,
    /// so no.
    pub fn leader_alive(&self) -> bool {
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
    pub fn leader_exited(&self) -> bool {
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
    pub fn signal(&self, signal: libc::c_int) {
        if self.leader_alive() {
            unsafe {
                libc::kill(-self.pgid, signal);
            }
        }
    }
}

/// Whether process `pid` still exists.
fn process_exists(pid: libc::pid_t) -> bool {
    pid > 1
        && (unsafe { libc::kill(pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH))
}

pub fn signal_groups(groups: &[Group], signal: libc::c_int) {
    for group in groups {
        group.signal(signal);
    }
}

/// What the worker had opened, for tidying up after one that does not.
#[derive(Default)]
pub struct Opened {
    /// PAM accepted the person: the console may have been handed over.
    pub accepted: bool,
    pub x_server: Option<Group>,
    pub desktop: Option<Group>,
}

impl Opened {
    fn accepted() -> Opened {
        Opened {
            accepted: true,
            ..Opened::default()
        }
    }

    /// The process groups whose leader still lives.
    fn left(self) -> Vec<Group> {
        [self.desktop, self.x_server]
            .into_iter()
            .flatten()
            .filter(Group::leader_alive)
            .collect()
    }

    fn desktop_ended(&self) -> bool {
        self.desktop.as_ref().is_some_and(Group::leader_exited)
    }
}

/// Why a login is ended by reclogind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// The person cancelled.
    Cancelled,
    /// The login screen that began it was replaced, or none can be shown.
    ScreenReplaced,
    /// The worker said something that cannot be.
    Impossible,
    /// The desktop's console did not come to the front.
    NotShown,
    /// Tidying up after the desktop took too long.
    TooLong,
    /// The computer restarts or shuts down.
    GoingDown,
}

/// How a login came to its closing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Over {
    /// The worker said the login failed.
    Failed,
    /// The worker said the session ended.
    Said,
    /// The desktop's process ended; the worker has not said so yet.
    Noticed,
}

/// The states A0 to A8.
pub enum Progress {
    /// A0: no login, and nothing left of the last one.
    NoLogin { pause_until: Option<Instant> },
    /// A1: PAM checks the person. `question`: the one that may be answered.
    Asking { question: Option<u64> },
    /// A2: accepted; the console, the PAM session and the X server are
    /// being prepared.
    Opening,
    /// A3: the login screen was let go; the desktop's console is coming to
    /// the front, `by` then (`None` once it is there).
    Showing { by: Option<Instant>, opened: Opened },
    /// A4: the desktop runs.
    Running { since: Instant, opened: Opened },
    /// A5: the desktop has ended after `ran`, or the login failed; the
    /// worker tidies up.
    Closing {
        since: Instant,
        over: Over,
        ran: Duration,
        opened: Opened,
    },
    /// A6: the worker was asked to end. `owed`: the login screen waits for
    /// the answer. `said`: the worker told that it is done, so what it opened
    /// is closed.
    Ending {
        why: Why,
        since: Instant,
        owed: bool,
        said: bool,
        opened: Opened,
    },
    /// A7: it did not end and was killed.
    Killed {
        why: Why,
        owed: bool,
        opened: Opened,
    },
    /// A8: the worker has gone, and these processes of its session run on.
    LeftBehind {
        groups: Vec<Group>,
        console: u32,
        since: Instant,
        killed: bool,
    },
}

impl Default for Progress {
    fn default() -> Self {
        Progress::NoLogin { pause_until: None }
    }
}

/// What the person is told about a change.
#[derive(Debug, PartialEq, Eq)]
pub enum Told {
    Nothing,
    /// The event has no row for this state: nothing changed.
    Ignored,
    /// The answer to the login screen: it did not work, for this reason.
    Answer(String),
    /// The answer to the login screen: ended, and nothing to say.
    AnswerEnded,
    /// A line on the login screen: the login did not work, for this reason.
    Line(String),
    /// A line on the login screen about a desktop that had started.
    AboutDesktop(&'static str),
}

/// What is due now (`Progress::tick`).
#[derive(Debug, PartialEq, Eq)]
pub enum Due {
    Nothing,
    /// The desktop has ended: its worker has a minute.
    Closing,
    /// The desktop's console is in front.
    Shown,
    /// It is not: ask the worker to end.
    NotShown,
    /// The worker took too long to tidy up: ask it to end.
    TooLong,
    /// Kill the worker. `held`: in a step that must not be cut short.
    Kill {
        held: bool,
    },
    /// Kill what is left of the session.
    KillLeft,
    /// Nothing is left of the session on this console.
    AllGone {
        console: u32,
    },
}

type Step = (Progress, Told);

impl Progress {
    pub fn name(&self) -> &'static str {
        match self {
            Progress::NoLogin { .. } => "none",
            Progress::Asking { .. } => "asking",
            Progress::Opening => "opening",
            Progress::Showing { .. } => "showing",
            Progress::Running { .. } => "running",
            Progress::Closing { .. } => "closing",
            Progress::Ending { .. } => "ending",
            Progress::Killed { .. } => "killed",
            Progress::LeftBehind { .. } => "left_behind",
        }
    }

    /// Whether a login can begin now.
    pub fn free(&self, now: Instant) -> bool {
        match self {
            Progress::NoLogin { pause_until } => pause_until.is_none_or(|t| now >= t),
            Progress::Asking { .. }
            | Progress::Opening
            | Progress::Showing { .. }
            | Progress::Running { .. }
            | Progress::Closing { .. }
            | Progress::Ending { .. }
            | Progress::Killed { .. }
            | Progress::LeftBehind { .. } => false,
        }
    }

    /// Whether a login, the end of one, or a desktop left behind goes on.
    pub fn busy(&self) -> bool {
        !matches!(self, Progress::NoLogin { .. })
    }

    /// A1 or A2: the login screen that began it is there and waits.
    pub fn with_screen(&self) -> bool {
        matches!(self, Progress::Asking { .. } | Progress::Opening)
    }

    /// A3 or A4: the desktop's console belongs in front.
    pub fn with_desktop(&self) -> bool {
        matches!(self, Progress::Showing { .. } | Progress::Running { .. })
    }

    /// Whether something here is timed, so the main loop wakes up often.
    pub fn timed(&self) -> bool {
        match self {
            Progress::NoLogin { .. }
            | Progress::Asking { .. }
            | Progress::Opening
            | Progress::Running { .. } => false,
            Progress::Showing { by, .. } => by.is_some(),
            Progress::Closing { .. }
            | Progress::Ending { .. }
            | Progress::Killed { .. }
            | Progress::LeftBehind { .. } => true,
        }
    }

    /// A0, a login begins.
    pub fn begin(self) -> Step {
        match self {
            Progress::NoLogin { .. } => (Progress::Asking { question: None }, Told::Nothing),
            other @ (Progress::Asking { .. }
            | Progress::Opening
            | Progress::Showing { .. }
            | Progress::Running { .. }
            | Progress::Closing { .. }
            | Progress::Ending { .. }
            | Progress::Killed { .. }
            | Progress::LeftBehind { .. }) => (other, Told::Ignored),
        }
    }

    /// PAM asks question `id`. `false`: only A1 has questions.
    pub fn question(&mut self, id: u64) -> bool {
        match self {
            Progress::Asking { question } => {
                *question = Some(id);
                true
            }
            Progress::NoLogin { .. }
            | Progress::Opening
            | Progress::Showing { .. }
            | Progress::Running { .. }
            | Progress::Closing { .. }
            | Progress::Ending { .. }
            | Progress::Killed { .. }
            | Progress::LeftBehind { .. } => false,
        }
    }

    /// The answer to question `id` came. `true`, once: it is the open one,
    /// and the answer goes to the worker.
    pub fn answer(&mut self, id: u64) -> bool {
        match self {
            Progress::Asking { question } if *question == Some(id) => {
                *question = None;
                true
            }
            Progress::Asking { .. }
            | Progress::NoLogin { .. }
            | Progress::Opening
            | Progress::Showing { .. }
            | Progress::Running { .. }
            | Progress::Closing { .. }
            | Progress::Ending { .. }
            | Progress::Killed { .. }
            | Progress::LeftBehind { .. } => false,
        }
    }

    /// PAM accepted the person.
    pub fn accepted(self) -> Step {
        match self {
            Progress::Asking { .. } => (Progress::Opening, Told::Nothing),
            Progress::Ending {
                why,
                since,
                owed,
                said,
                mut opened,
            } => {
                opened.accepted = true;
                (
                    Progress::Ending {
                        why,
                        since,
                        owed,
                        said,
                        opened,
                    },
                    Told::Ignored,
                )
            }
            Progress::Killed {
                why,
                owed,
                mut opened,
            } => {
                opened.accepted = true;
                (Progress::Killed { why, owed, opened }, Told::Ignored)
            }
            other @ (Progress::NoLogin { .. }
            | Progress::Opening
            | Progress::Showing { .. }
            | Progress::Running { .. }
            | Progress::Closing { .. }
            | Progress::LeftBehind { .. }) => (other, Told::Ignored),
        }
    }

    /// The worker is ready on its console: the login screen may go. Only
    /// from A2; `Ignored` keeps what must be tidied up.
    pub fn ready(mut self, x_server: Option<Group>, now: Instant) -> Step {
        if matches!(self, Progress::Opening) {
            return (
                Progress::Showing {
                    by: Some(now + SHOW_WITHIN),
                    opened: Opened {
                        x_server,
                        ..Opened::accepted()
                    },
                },
                Told::Nothing,
            );
        }
        if let Some(opened) = self.opened() {
            opened.x_server = x_server;
        }
        (self, Told::Ignored)
    }

    /// The desktop runs. Only from A3; `Ignored` keeps what must be tidied
    /// up.
    pub fn started(mut self, desktop: Group, now: Instant) -> Step {
        if let Some(opened) = self.opened() {
            opened.desktop = Some(desktop);
        }
        match self {
            Progress::Showing { opened, .. } => {
                (Progress::Running { since: now, opened }, Told::Nothing)
            }
            other @ (Progress::NoLogin { .. }
            | Progress::Asking { .. }
            | Progress::Opening
            | Progress::Running { .. }
            | Progress::Closing { .. }
            | Progress::Ending { .. }
            | Progress::Killed { .. }
            | Progress::LeftBehind { .. }) => (other, Told::Ignored),
        }
    }

    /// What the worker opened, in the states that keep it.
    fn opened(&mut self) -> Option<&mut Opened> {
        match self {
            Progress::Showing { opened, .. }
            | Progress::Running { opened, .. }
            | Progress::Closing { opened, .. }
            | Progress::Ending { opened, .. }
            | Progress::Killed { opened, .. } => Some(opened),
            Progress::NoLogin { .. }
            | Progress::Asking { .. }
            | Progress::Opening
            | Progress::LeftBehind { .. } => None,
        }
    }

    /// The worker says the login failed, and exits.
    pub fn failed(self, text: String, now: Instant) -> Step {
        let closing = |opened| Progress::Closing {
            since: now,
            over: Over::Failed,
            ran: Duration::ZERO,
            opened,
        };
        match self {
            Progress::Asking { .. } => (closing(Opened::default()), Told::Answer(text)),
            Progress::Opening => (closing(Opened::accepted()), Told::Answer(text)),
            Progress::Showing { opened, .. } => {
                let text = if text.is_empty() {
                    NOT_STARTED.to_string()
                } else {
                    text
                };
                (closing(opened), Told::Line(text))
            }
            other @ (Progress::NoLogin { .. }
            | Progress::Running { .. }
            | Progress::Closing { .. }
            | Progress::Ending { .. }
            | Progress::Killed { .. }
            | Progress::LeftBehind { .. }) => (other.done(), Told::Ignored),
        }
    }

    /// The worker says it is over: what it opened is closed.
    fn done(mut self) -> Progress {
        match &mut self {
            Progress::Ending { said, .. } => *said = true,
            Progress::Closing { over, .. } if *over == Over::Noticed => *over = Over::Said,
            Progress::Closing { .. }
            | Progress::NoLogin { .. }
            | Progress::Asking { .. }
            | Progress::Opening
            | Progress::Showing { .. }
            | Progress::Running { .. }
            | Progress::Killed { .. }
            | Progress::LeftBehind { .. } => {}
        }
        self
    }

    /// The worker says the session is over and closed; `status` is the
    /// desktop's wait status, or -1 when it never ran.
    pub fn ended(self, status: i32, now: Instant) -> Step {
        let (ran, opened) = match self {
            // Never let go: the login screen still waits for its answer.
            Progress::Asking { .. } => return self.failed(NOT_STARTED.into(), now),
            Progress::Opening => return self.failed(NOT_STARTED.into(), now),
            Progress::Showing { opened, .. } => (Duration::ZERO, opened),
            Progress::Running { since, opened } => (now.duration_since(since), opened),
            Progress::Closing {
                over: Over::Noticed,
                ran,
                since,
                opened,
            } => {
                return (
                    Progress::Closing {
                        since,
                        over: Over::Said,
                        ran,
                        opened,
                    },
                    how_it_ended(status, ran),
                )
            }
            other @ (Progress::NoLogin { .. }
            | Progress::Closing { .. }
            | Progress::Ending { .. }
            | Progress::Killed { .. }
            | Progress::LeftBehind { .. }) => return (other.done(), Told::Ignored),
        };
        (
            Progress::Closing {
                since: now,
                over: Over::Said,
                ran,
                opened,
            },
            how_it_ended(status, ran),
        )
    }

    /// End the login: the worker is asked to. `Ignored`: there is none, or
    /// it was asked before. The reason is told at once when no answer is
    /// owed, else with the answer (`gone`).
    pub fn end(self, why: Why, now: Instant) -> Step {
        let (owed, said, opened) = match self {
            Progress::Asking { .. } => (true, false, Opened::default()),
            Progress::Opening => (true, false, Opened::accepted()),
            Progress::Showing { opened, .. } | Progress::Running { opened, .. } => {
                (false, false, opened)
            }
            Progress::Closing { over, opened, .. } => (false, over != Over::Noticed, opened),
            other @ (Progress::NoLogin { .. }
            | Progress::Ending { .. }
            | Progress::Killed { .. }
            | Progress::LeftBehind { .. }) => return (other, Told::Ignored),
        };
        // The screen that began it has gone: nobody waits for the answer, and
        // the next one says what happened.
        let owed = owed && why != Why::ScreenReplaced;
        let told = match why {
            Why::Cancelled | Why::TooLong | Why::GoingDown => Told::Nothing,
            Why::ScreenReplaced => Told::Line(SCREEN_AGAIN.into()),
            Why::NotShown => Told::Line(NOT_SHOWN.into()),
            Why::Impossible if owed => Told::Nothing,
            Why::Impossible => Told::Line(BROKEN.into()),
        };
        let since = match why {
            // It has had its time: it is killed as soon as that is allowed.
            Why::TooLong => now.checked_sub(END_WAIT).unwrap_or(now),
            Why::Cancelled
            | Why::ScreenReplaced
            | Why::Impossible
            | Why::NotShown
            | Why::GoingDown => now,
        };
        (
            Progress::Ending {
                why,
                since,
                owed,
                said,
                opened,
            },
            told,
        )
    }

    /// The worker is killed: A7.
    pub fn kill(self) -> Progress {
        match self {
            Progress::Ending {
                why, owed, opened, ..
            } => Progress::Killed { why, owed, opened },
            other @ (Progress::NoLogin { .. }
            | Progress::Asking { .. }
            | Progress::Opening
            | Progress::Showing { .. }
            | Progress::Running { .. }
            | Progress::Closing { .. }
            | Progress::Killed { .. }
            | Progress::LeftBehind { .. }) => other,
        }
    }

    /// The worker left a step that must not be cut short: the usual time to
    /// end begins now.
    pub fn hold_over(&mut self, now: Instant) {
        if let Progress::Ending { since, .. } = self {
            *since = now;
        }
    }

    /// The worker has gone. The session's processes that still run are A8's;
    /// else its console is given back by reclogind when the worker had it
    /// and did not say it closed it (the third value).
    pub fn gone(self, console: u32, now: Instant) -> (Progress, Told, bool) {
        let tidy = |opened: Opened, killed: bool| {
            let give_back = opened.accepted || killed;
            let groups = opened.left();
            if groups.is_empty() {
                let pause_until = Some(now + FAILURE_PAUSE);
                (Progress::NoLogin { pause_until }, give_back)
            } else {
                let left = Progress::LeftBehind {
                    groups,
                    console,
                    since: now,
                    killed: false,
                };
                (left, false)
            }
        };
        let answer = |why: Why, owed: bool| match why {
            _ if !owed => Told::Nothing,
            Why::Cancelled | Why::GoingDown => Told::AnswerEnded,
            Why::ScreenReplaced | Why::Impossible | Why::NotShown | Why::TooLong => {
                Told::Answer(BROKEN.into())
            }
        };
        let (next, give_back, told) = match self {
            Progress::Asking { .. } => {
                let (next, give_back) = tidy(Opened::default(), false);
                (next, give_back, Told::Answer(BROKEN.into()))
            }
            Progress::Opening => {
                let (next, give_back) = tidy(Opened::accepted(), false);
                (next, give_back, Told::Answer(BROKEN.into()))
            }
            Progress::Showing { opened, .. } | Progress::Running { opened, .. } => {
                let (next, give_back) = tidy(opened, false);
                (next, give_back, Told::AboutDesktop(WORKER_GONE))
            }
            Progress::Closing {
                since,
                over,
                opened,
                ..
            } => match over {
                Over::Failed => {
                    let pause_until = Some(since + FAILURE_PAUSE);
                    (Progress::NoLogin { pause_until }, false, Told::Nothing)
                }
                Over::Said => (Progress::default(), false, Told::Nothing),
                Over::Noticed => {
                    let (next, give_back) = tidy(opened, false);
                    (next, give_back, Told::Nothing)
                }
            },
            Progress::Ending {
                why,
                owed,
                said,
                opened,
                ..
            } => {
                let (next, give_back) = if said {
                    let pause_until = Some(now + FAILURE_PAUSE);
                    (Progress::NoLogin { pause_until }, false)
                } else {
                    tidy(opened, false)
                };
                (next, give_back, answer(why, owed))
            }
            Progress::Killed { why, owed, opened } => {
                let (next, give_back) = tidy(opened, true);
                (next, give_back, answer(why, owed))
            }
            other @ (Progress::NoLogin { .. } | Progress::LeftBehind { .. }) => {
                (other, false, Told::Ignored)
            }
        };
        (next, told, give_back)
    }

    /// What time brings, one step at a time: call it until nothing is due.
    /// `held`: since when the worker is in a step that must not be cut
    /// short; `in_front`: whether its console is shown, asked only in A3.
    pub fn tick(
        self,
        now: Instant,
        held: Option<Instant>,
        in_front: impl FnOnce() -> bool,
    ) -> (Progress, Due) {
        match self {
            Progress::NoLogin { .. }
            | Progress::Asking { .. }
            | Progress::Opening
            | Progress::Killed { .. }
            | Progress::Showing { by: None, .. } => (self, Due::Nothing),
            Progress::Showing {
                by: Some(by),
                opened,
            } => {
                if in_front() {
                    (Progress::Showing { by: None, opened }, Due::Shown)
                } else if now >= by {
                    let by = Some(by);
                    (Progress::Showing { by, opened }, Due::NotShown)
                } else {
                    let by = Some(by);
                    (Progress::Showing { by, opened }, Due::Nothing)
                }
            }
            Progress::Running { since, opened } => {
                if opened.desktop_ended() {
                    let closing = Progress::Closing {
                        since: now,
                        over: Over::Noticed,
                        ran: now.duration_since(since),
                        opened,
                    };
                    (closing, Due::Closing)
                } else {
                    (Progress::Running { since, opened }, Due::Nothing)
                }
            }
            Progress::Closing { since, .. } => {
                let due = if now.duration_since(since) >= CLOSE_WITHIN {
                    Due::TooLong
                } else {
                    Due::Nothing
                };
                (self, due)
            }
            Progress::Ending { since, .. } => {
                let due = match held {
                    Some(held) => now.duration_since(held) >= HOLD_MOST,
                    None => now.duration_since(since) >= END_WAIT,
                };
                if due {
                    let held = held.is_some();
                    (self.kill(), Due::Kill { held })
                } else {
                    (self, Due::Nothing)
                }
            }
            Progress::LeftBehind {
                mut groups,
                console,
                since,
                killed,
            } => {
                groups.retain(Group::leader_alive);
                if groups.is_empty() {
                    let pause_until = Some(since + FAILURE_PAUSE);
                    return (Progress::NoLogin { pause_until }, Due::AllGone { console });
                }
                let kill = !killed && now.duration_since(since) >= DESKTOP_END;
                let left = Progress::LeftBehind {
                    groups,
                    console,
                    since,
                    killed: killed || kill,
                };
                (left, if kill { Due::KillLeft } else { Due::Nothing })
            }
        }
    }
}

/// What a desktop's end says to the next person at the login screen. A
/// normal end says nothing, however short the session was.
fn how_it_ended(status: i32, ran: Duration) -> Told {
    // Never run, or the child could not set itself up (126) or start its
    // program (127).
    if status == -1 || (libc::WIFEXITED(status) && matches!(libc::WEXITSTATUS(status), 126 | 127)) {
        return Told::Line(NOT_STARTED.into());
    }
    let normal = libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0;
    if !normal && ran < RIGHT_AFTER {
        return Told::AboutDesktop(STOPPED_EARLY);
    }
    Told::Nothing
}
