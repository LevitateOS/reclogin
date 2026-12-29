//! Who has the computer's screen: one state at a time (`docs/states.md`,
//! part 3, H1 to H7).
//!
//! The daemon holds one [`Holder`]. As in `attempt.rs`, each event has one
//! function that takes the state and gives the next one; the system calls,
//! and their order, are in `console.rs`, `login.rs`, `logind.rs` and
//! `waiting.rs`. How the login screen's program is stands in `greeter.rs`
//! ([`crate::greeter::Program`]).

use std::time::{Duration, Instant};

/// After a return was accepted: how long the login console may stay shown
/// before the greeter takes the display back.
pub const RETURN_WITHIN: Duration = Duration::from_secs(5);
/// How long the login console is asked for again after a session.
pub const ASK_AGAIN: Duration = Duration::from_secs(10);
/// How often a screen is looked for.
pub const LOOK_EVERY: Duration = Duration::from_secs(2);

/// The states H1 to H7.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Holder {
    /// H1: the login console is shown; the display and the inputs are ours.
    Login,
    /// H2: a desktop from here starts, runs or closes; the greeter was let
    /// go. `ended`: the console of the session that is over.
    Session { ended: Option<u32> },
    /// H3: another console is shown. `front`: a user session's, watched so
    /// that the login console comes back when it ends.
    Elsewhere { front: Option<u32> },
    /// H4: the login service brings the session on `console` to the front,
    /// and the display is given up for it. The greeter's `attempt` waits.
    HandingOver {
        console: u32,
        attempt: u64,
        until: Instant,
    },
    /// H5: the session on console `from` ended, and the login console was
    /// asked for.
    ComingBack { from: u32, since: Instant },
    /// H6: no screen is connected; looked for again at `look_at`. `back`:
    /// console 1 was asked for from this ended session's console.
    NoMonitor {
        look_at: Instant,
        back: Option<(u32, Instant)>,
    },
    /// H7: the greeter failed three times; reclogind exits.
    GaveUp,
}

/// What is due now (`Holder::tick`).
#[derive(Debug, PartialEq, Eq)]
pub enum Due {
    Nothing,
    /// The session's console is still shown: ask for ours (console 1 while
    /// there is no screen) again.
    AskAgain,
    /// Look for a screen.
    Look,
    /// The session returned to is not in front, and ours still is: take the
    /// display back and answer.
    NotHandedOver,
    /// It is in front: answer.
    HandedOver {
        attempt: u64,
    },
}

impl Holder {
    pub fn name(&self) -> &'static str {
        match self {
            Holder::Login => "login",
            Holder::Session { .. } => "session",
            Holder::Elsewhere { .. } => "elsewhere",
            Holder::HandingOver { .. } => "handing_over",
            Holder::ComingBack { .. } => "coming_back",
            Holder::NoMonitor { .. } => "no_monitor",
            Holder::GaveUp => "gave_up",
        }
    }

    /// H1: the display and the inputs are ours.
    pub fn is_login(&self) -> bool {
        matches!(self, Holder::Login)
    }

    /// H2: no greeter runs; its socket is not read and its exit is expected.
    pub fn is_session(&self) -> bool {
        matches!(self, Holder::Session { .. })
    }

    /// H6.
    pub fn is_no_monitor(&self) -> bool {
        matches!(self, Holder::NoMonitor { .. })
    }

    /// The console was taken for a greeter: H1, and the attempt of H4 that
    /// did not get its session.
    pub fn shown(self) -> (Holder, Option<u64>) {
        match self {
            Holder::HandingOver { attempt, .. } => (Holder::Login, Some(attempt)),
            Holder::Login
            | Holder::Session { .. }
            | Holder::Elsewhere { .. }
            | Holder::ComingBack { .. }
            | Holder::NoMonitor { .. } => (Holder::Login, None),
            Holder::GaveUp => (Holder::GaveUp, None),
        }
    }

    /// Another console is shown than the login console; `desktop` is its
    /// number when a user's desktop runs there. H3, and the attempt of H4,
    /// whose session is in front now.
    pub fn left(self, desktop: Option<u32>) -> (Holder, Option<u64>) {
        match self {
            Holder::Login | Holder::ComingBack { .. } => {
                (Holder::Elsewhere { front: desktop }, None)
            }
            Holder::Elsewhere { front } => {
                let front = desktop.or(front);
                (Holder::Elsewhere { front }, None)
            }
            Holder::HandingOver {
                console, attempt, ..
            } => {
                let front = Some(desktop.unwrap_or(console));
                (Holder::Elsewhere { front }, Some(attempt))
            }
            Holder::Session { .. } | Holder::NoMonitor { .. } | Holder::GaveUp => (self, None),
        }
    }

    /// A login is ready to show its desktop: H2, from the login console or
    /// from another one the person went to meanwhile. `None`: not from here.
    pub fn let_go(self) -> Option<Holder> {
        match self {
            Holder::Login | Holder::Elsewhere { .. } => Some(Holder::Session { ended: None }),
            Holder::Session { .. }
            | Holder::HandingOver { .. }
            | Holder::ComingBack { .. }
            | Holder::NoMonitor { .. }
            | Holder::GaveUp => None,
        }
    }

    /// The session of H2 on `console` is over.
    pub fn session_over(self, console: u32) -> Holder {
        match self {
            Holder::Session { .. } => Holder::Session {
                ended: Some(console),
            },
            Holder::Login
            | Holder::Elsewhere { .. }
            | Holder::HandingOver { .. }
            | Holder::ComingBack { .. }
            | Holder::NoMonitor { .. }
            | Holder::GaveUp => self,
        }
    }

    /// The login service accepted to show the session on `console`. H4 from
    /// H1. When the kernel asked for the console before the service answered
    /// it is H3 already, and the attempt is answered now (`true`).
    pub fn accepted(self, console: u32, attempt: u64, now: Instant) -> (Holder, bool) {
        match self {
            Holder::Login => {
                let handing = Holder::HandingOver {
                    console,
                    attempt,
                    until: now + RETURN_WITHIN,
                };
                (handing, false)
            }
            Holder::Elsewhere { .. } => {
                let front = Some(console);
                (Holder::Elsewhere { front }, true)
            }
            Holder::Session { .. }
            | Holder::HandingOver { .. }
            | Holder::ComingBack { .. }
            | Holder::NoMonitor { .. }
            | Holder::GaveUp => (self, true),
        }
    }

    /// The session watched in H3 ended. `active` is the console shown: H5
    /// when it is still that session's (`true`: ask for the login console),
    /// else the person is somewhere else and stays.
    pub fn front_ended(self, active: Option<u32>, now: Instant) -> (Holder, bool) {
        match self {
            Holder::Elsewhere { front: Some(from) } if active == Some(from) => {
                (Holder::ComingBack { from, since: now }, true)
            }
            Holder::Elsewhere { .. } => (Holder::Elsewhere { front: None }, false),
            Holder::Login
            | Holder::Session { .. }
            | Holder::HandingOver { .. }
            | Holder::ComingBack { .. }
            | Holder::NoMonitor { .. }
            | Holder::GaveUp => (self, false),
        }
    }

    /// What time brings. `own` is the login console, `active` the one shown.
    pub fn tick(self, now: Instant, own: u32, active: Option<u32>) -> (Holder, Due) {
        match self {
            Holder::Login | Holder::Session { .. } | Holder::Elsewhere { .. } | Holder::GaveUp => {
                (self, Due::Nothing)
            }
            Holder::HandingOver {
                console,
                attempt,
                until,
            } => {
                if now < until {
                    (self, Due::Nothing)
                } else if active == Some(own) {
                    (self, Due::NotHandedOver)
                } else {
                    let front = Some(console);
                    (Holder::Elsewhere { front }, Due::HandedOver { attempt })
                }
            }
            Holder::ComingBack { from, since } => {
                if now.duration_since(since) >= ASK_AGAIN
                    || (active != Some(from) && active != Some(own))
                {
                    (Holder::Elsewhere { front: None }, Due::Nothing)
                } else if active == Some(from) {
                    (self, Due::AskAgain)
                } else {
                    // Ours is shown: the kernel's signal is on its way.
                    (self, Due::Nothing)
                }
            }
            Holder::NoMonitor { look_at, back } => {
                let back = back.filter(|(from, since)| {
                    active == Some(*from) && now.duration_since(*since) < ASK_AGAIN
                });
                if now >= look_at {
                    let look_at = now + LOOK_EVERY;
                    (Holder::NoMonitor { look_at, back }, Due::Look)
                } else if back.is_some() {
                    (Holder::NoMonitor { look_at, back }, Due::AskAgain)
                } else {
                    (Holder::NoMonitor { look_at, back }, Due::Nothing)
                }
            }
        }
    }

    /// When `tick` has something to do next.
    pub fn next_at(&self) -> Option<Instant> {
        match self {
            Holder::Login | Holder::Session { .. } | Holder::Elsewhere { .. } | Holder::GaveUp => {
                None
            }
            Holder::HandingOver { until, .. } => Some(*until),
            Holder::ComingBack { .. } => Some(Instant::now() + Duration::from_millis(250)),
            Holder::NoMonitor {
                look_at,
                back: None,
            } => Some(*look_at),
            Holder::NoMonitor {
                look_at,
                back: Some(_),
            } => Some((*look_at).min(Instant::now() + Duration::from_millis(250))),
        }
    }
}
