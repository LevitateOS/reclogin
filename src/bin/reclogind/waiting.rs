//! Waiting for a screen.
//!
//! With no screen connected there is nothing to show a login on, and that is
//! not a failure. reclogind then holds neither the console nor the display:
//! console 1 is in text mode, text logins and SSH work, and a greeter is
//! started that only has `hello` (as for a console that is not shown). The
//! log says once that it waits, without a time limit. Every two seconds the
//! kernel's connector states are read (`display::screen_plugged_in`); once
//! one is connected, on any card, the console is taken as at start-up and the
//! greeter gets the display. An automatic login put off at start runs then.
//! Nothing here sleeps, so stopping reclogind stays quick.
//!
//! The wait begins at start-up, after a session (`login.rs`), or when the
//! greeter ends for want of a screen (`supervise.rs`).

use std::time::Instant;

use reclogin::log;

use crate::display::{self, Display};
use crate::holder::{Holder, LOOK_EVERY};
use crate::supervise::FALLBACK_CONSOLE;
use crate::{console, Daemon, Next, SESSION_IN_FRONT, WHO};

impl Daemon {
    /// Say that we wait (once per wait), and look again later.
    pub(crate) fn start_waiting(&mut self) {
        if !self.holder.is_no_monitor() {
            log(
                WHO,
                "no screen is connected; the login screen waits until one is (text logins go on)",
            );
        }
        self.holder = Holder::NoMonitor {
            look_at: Instant::now() + LOOK_EVERY,
            back: None,
        };
    }

    /// Let go of the display and the console, and wait. The caller starts
    /// the greeter that waits with us, or already has.
    pub(crate) fn wait_for_screen(&mut self) {
        self.inputs.revoke_all();
        self.display.give_up_quietly();
        self.logind.refresh();
        self.console.previous = FALLBACK_CONSOLE;
        self.console.restore();
        self.start_waiting();
    }

    /// Whether there is a screen for the next greeter: on the card held, else
    /// on another one, which is then the display (not taken).
    pub(crate) fn find_screen(&mut self) -> bool {
        if self.display.has_screen() {
            return true;
        }
        match Display::open() {
            Ok(display) if display.has_screen() => {
                display.give_up_quietly();
                self.display = display;
                true
            }
            _ => false,
        }
    }

    /// A look is due (`Daemon::holder_tick`): when a screen is there, show
    /// the login screen.
    pub(crate) fn look_for_screen(&mut self) -> Next {
        if !display::screen_plugged_in() {
            return Next::Continue;
        }
        let display = match Display::open() {
            Ok(display) if display.has_screen() => display,
            _ => return Next::Continue,
        };
        self.display = display;
        log(
            WHO,
            format_args!(
                "a screen is connected ({}); showing the login screen",
                self.display.path
            ),
        );
        // As at start-up: a user session in front keeps its console.
        let active = console::active_console();
        let take_over = !active.is_some_and(|n| self.logind.session_on(n));
        if let Err(e) = self.console.hold(take_over) {
            self.display.give_up_quietly();
            let what = format!("could not be shown: {e:#}");
            if let Some(reason) = self.supervisor.record(&what) {
                self.give_up(&reason);
            }
            return Next::Continue;
        }
        if take_over {
            if let Next::Stop = self.show_greeter() {
                return Next::Stop;
            }
        } else {
            self.display.give_up_quietly();
            self.holder = Holder::Elsewhere { front: active };
            log(WHO, SESSION_IN_FRONT);
        }
        if let Some(config) = self.autologin.take() {
            self.start_autologin(&config, take_over);
        }
        Next::Continue
    }
}
