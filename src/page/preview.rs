//! Shared multi-state preview presets and `--state` file loader (with optional
//! `"sample"` overlay) used by `verify_drawn()`, `reclogin-page preview`, and
//! `recmcp`'s `login_page_preview`.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone};
use serde::Deserialize;

use crate::protocol::{
    Layout, LoggedIn, MessageKind, Power, PowerAction, PromptKind, RunningSession, Session,
    SessionKind, State, ToGreeter, User,
};
use crate::ui::form::{Action, Focus, Form, Row};
use crate::ui::osk::{self, Shift};

/// Every user-noticeable login screen state supported by multi-state previewing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewPreset {
    Login,
    WrongPassword,
    Return,
    Guest,
    GuestRunning,
    Other,
    NoUsers,
    ExpiredPassword,
    Shutdown,
    Keyboard,
    SessionMenu,
    CapsLock,
    SecondScreen,
    /// The states in which reclogin says what it waits for.
    Auto,
    Checking,
    Starting,
    Cancelling,
    Returning,
    EndingGuest,
    Restarting,
    ShuttingDown,
}

impl PreviewPreset {
    pub const ALL: &[PreviewPreset] = &[
        PreviewPreset::Login,
        PreviewPreset::WrongPassword,
        PreviewPreset::Return,
        PreviewPreset::Guest,
        PreviewPreset::GuestRunning,
        PreviewPreset::Other,
        PreviewPreset::NoUsers,
        PreviewPreset::ExpiredPassword,
        PreviewPreset::Shutdown,
        PreviewPreset::Keyboard,
        PreviewPreset::SessionMenu,
        PreviewPreset::CapsLock,
        PreviewPreset::SecondScreen,
        PreviewPreset::Auto,
        PreviewPreset::Checking,
        PreviewPreset::Starting,
        PreviewPreset::Cancelling,
        PreviewPreset::Returning,
        PreviewPreset::EndingGuest,
        PreviewPreset::Restarting,
        PreviewPreset::ShuttingDown,
    ];

    /// States verified by `verify_drawn()` across viewports for H16 slot visibility/occlusion.
    pub const VERIFY_STATES: &[PreviewPreset] = &[
        PreviewPreset::Login,
        PreviewPreset::Other,
        PreviewPreset::WrongPassword,
        PreviewPreset::ExpiredPassword,
        PreviewPreset::Shutdown,
        PreviewPreset::Auto,
        PreviewPreset::Checking,
        PreviewPreset::Starting,
        PreviewPreset::Cancelling,
        PreviewPreset::Returning,
        PreviewPreset::EndingGuest,
        PreviewPreset::Restarting,
        PreviewPreset::ShuttingDown,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            PreviewPreset::Login => "login",
            PreviewPreset::WrongPassword => "wrong-password",
            PreviewPreset::Return => "return",
            PreviewPreset::Guest => "guest",
            PreviewPreset::GuestRunning => "guest-running",
            PreviewPreset::Other => "other",
            PreviewPreset::NoUsers => "no-users",
            PreviewPreset::ExpiredPassword => "expired-password",
            PreviewPreset::Shutdown => "shutdown",
            PreviewPreset::Keyboard => "keyboard",
            PreviewPreset::SessionMenu => "session-menu",
            PreviewPreset::CapsLock => "caps-lock",
            PreviewPreset::SecondScreen => "second-screen",
            PreviewPreset::Auto => "auto",
            PreviewPreset::Checking => "checking",
            PreviewPreset::Starting => "starting",
            PreviewPreset::Cancelling => "cancelling",
            PreviewPreset::Returning => "returning",
            PreviewPreset::EndingGuest => "ending-guest",
            PreviewPreset::Restarting => "restarting",
            PreviewPreset::ShuttingDown => "shutting-down",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        PreviewPreset::ALL
            .iter()
            .copied()
            .find(|p| p.as_str() == raw)
    }

    pub fn is_second_screen(self) -> bool {
        self == PreviewPreset::SecondScreen
    }

    pub fn names() -> Vec<&'static str> {
        PreviewPreset::ALL.iter().map(|p| p.as_str()).collect()
    }

    pub fn names_csv() -> String {
        PreviewPreset::names().join(", ")
    }

    /// Build `(State, Form, second_screen)` for this preset.
    pub fn build(self, brand_name: Option<&str>, now: DateTime<Local>) -> (State, Form, bool) {
        let is_acorn = brand_name.is_some_and(|n| n.eq_ignore_ascii_case("acornos"));
        let hostname = if is_acorn { "workbench" } else { "workstation" };
        let sessions = if is_acorn {
            vec![
                Session {
                    id: "lxqt".into(),
                    name: "LXQt".into(),
                    kind: SessionKind::X11,
                },
                Session {
                    id: "openbox".into(),
                    name: "Openbox".into(),
                    kind: SessionKind::X11,
                },
            ]
        } else {
            vec![
                Session {
                    id: "plasma".into(),
                    name: "Plasma (Wayland)".into(),
                    kind: SessionKind::Wayland,
                },
                Session {
                    id: "plasmax11".into(),
                    name: "Plasma (X11)".into(),
                    kind: SessionKind::X11,
                },
            ]
        };
        let primary_session = sessions[0].name.clone();
        let us = Layout {
            name: "us".into(),
            label: "English (US)".into(),
            xkb_layout: "us".into(),
            xkb_variant: String::new(),
            xkb_model: String::new(),
            xkb_options: String::new(),
        };
        let de = Layout {
            name: "de".into(),
            label: "Deutsch".into(),
            xkb_layout: "de".into(),
            xkb_variant: String::new(),
            xkb_model: String::new(),
            xkb_options: String::new(),
        };

        let mut state = State {
            hostname: hostname.into(),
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
            sessions,
            last_session_for: BTreeMap::new(),
            last_user: Some("ada".into()),
            layouts: if self == PreviewPreset::SessionMenu {
                vec![us, de]
            } else {
                vec![us]
            },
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
        };

        let since_ts = |h: u32, m: u32| -> Option<i64> {
            now.date_naive()
                .and_hms_opt(h, m, 0)
                .and_then(|dt| Local.from_local_datetime(&dt).earliest())
                .map(|d| d.timestamp())
        };

        match self {
            PreviewPreset::Return | PreviewPreset::Returning => {
                state.running.push(RunningSession {
                    user: "kai".into(),
                    name: primary_session,
                    console: 8,
                    since: since_ts(19, 10),
                });
            }
            PreviewPreset::GuestRunning | PreviewPreset::EndingGuest => {
                state.running.push(RunningSession {
                    user: "guest".into(),
                    name: primary_session,
                    console: 9,
                    since: since_ts(20, 5),
                });
            }
            PreviewPreset::NoUsers => {
                state.users.clear();
                state.guest_offered = false;
                state.others_logged_in.clear();
                state.last_user = None;
            }
            PreviewPreset::Shutdown => {
                state.users[2].logged_in = true;
                state.others_logged_in = vec!["kai".into(), "noor".into()];
            }
            PreviewPreset::SessionMenu => {
                state.last_user = Some("noor".into());
                if is_acorn {
                    state
                        .last_session_for
                        .insert("noor".into(), "openbox".into());
                } else {
                    state
                        .last_session_for
                        .insert("noor".into(), "plasmax11".into());
                }
            }
            PreviewPreset::WrongPassword => {
                state.root = Some("B".into());
            }
            _ => {}
        }

        let mut form = Form::new(&state);
        let push_typed = |f: &mut Form, n: usize| {
            for _ in 0..n {
                f.password.push('x');
            }
        };

        match self {
            PreviewPreset::Login => push_typed(&mut form, 12),
            PreviewPreset::WrongPassword => {
                form.notice = Some((MessageKind::Error, "Authentication failed.".into()));
            }
            PreviewPreset::Return | PreviewPreset::Returning => {
                form.select(Row::User("kai".into()), &state);
                form.entered(&state);
            }
            PreviewPreset::Guest | PreviewPreset::GuestRunning | PreviewPreset::EndingGuest => {
                form.select(Row::Guest, &state);
                form.entered(&state);
            }
            PreviewPreset::Other => {
                form.select(Row::Other, &state);
                form.user_name = "mira".into();
                form.focus = Focus::Password;
            }
            PreviewPreset::NoUsers => {
                form.focus = Focus::UserName;
            }
            PreviewPreset::ExpiredPassword => {
                converse(
                    &mut form,
                    &state,
                    vec![
                        (MessageKind::Success, "Current password accepted.".into()),
                        (
                            MessageKind::Info,
                            "You are required to change your password immediately (administrator enforced)."
                                .into(),
                        ),
                    ],
                    vec![
                        SampleField {
                            label: "New password: ".into(),
                            kind: PromptKind::Secret,
                            answered: Some(12),
                        },
                        SampleField {
                            label: "Retype new password: ".into(),
                            kind: PromptKind::Secret,
                            answered: None,
                        },
                    ],
                );
                push_typed(&mut form, 4);
            }
            PreviewPreset::Shutdown => {
                let person = |user: &str| LoggedIn {
                    user: user.into(),
                    remote: false,
                };
                form.ask_power(
                    PowerAction::ShutDown,
                    vec![person("kai"), person("noor")],
                    &state,
                );
            }
            PreviewPreset::Keyboard => {
                push_typed(&mut form, 5);
                osk::open(&mut form, &state);
            }
            PreviewPreset::SessionMenu => {
                push_typed(&mut form, 9);
                form.open_menu(&state);
            }
            PreviewPreset::CapsLock => {
                push_typed(&mut form, 6);
                form.caps_lock = true;
            }
            PreviewPreset::Auto => push_typed(&mut form, 5),
            PreviewPreset::SecondScreen
            | PreviewPreset::Checking
            | PreviewPreset::Starting
            | PreviewPreset::Cancelling
            | PreviewPreset::Restarting
            | PreviewPreset::ShuttingDown => {}
        }
        // The waiting states are reached as they are on a computer: by the
        // person's action and reclogind's messages.
        if matches!(
            self,
            PreviewPreset::Auto
                | PreviewPreset::Checking
                | PreviewPreset::Starting
                | PreviewPreset::Cancelling
                | PreviewPreset::Returning
                | PreviewPreset::EndingGuest
                | PreviewPreset::Restarting
                | PreviewPreset::ShuttingDown
        ) {
            bring_to(&mut form, &state, self.as_str());
        }

        (state, form, self.is_second_screen())
    }
}

/// The attempt the form started last.
fn current(form: &Form) -> u64 {
    form.stage.attempt().unwrap_or_default()
}

/// Press the main button, with something in the password field.
fn press(form: &mut Form, state: &State) {
    if form.password.is_empty() {
        form.password.push('x');
    }
    form.apply(Action::Submit, state);
}

/// Bring the form to a waiting state by the events that lead there. `false`:
/// there is no state of that name, or none from this page.
fn bring_to(form: &mut Form, state: &State, name: &str) -> bool {
    match name {
        "ready" | "asked" => {}
        "auto" => {
            let user = state.last_user.clone().or_else(|| match &form.row {
                Row::User(name) => Some(name.clone()),
                Row::Guest | Row::Other => None,
            });
            let user = user.unwrap_or_else(|| "guest".into());
            form.receive(ToGreeter::AutoLogin { user }, state);
        }
        "checking" | "returning" => press(form, state),
        "starting" => {
            press(form, state);
            let attempt = current(form);
            form.receive(ToGreeter::Accepted { attempt }, state);
        }
        "cancelling" => {
            press(form, state);
            form.apply(Action::Cancel, state);
        }
        "ending-guest" => {
            form.apply(Action::EndGuest, state);
        }
        "restarting" | "shutting-down" => {
            let action = if name == "restarting" {
                PowerAction::Restart
            } else {
                PowerAction::ShutDown
            };
            form.receive(ToGreeter::GoingDown { action }, state);
            return true;
        }
        _ => return false,
    }
    form.stage.name() == name
}

/// A login in which PAM says `messages` and asks `fields`; those with an
/// answer are answered.
fn converse(
    form: &mut Form,
    state: &State,
    messages: Vec<(MessageKind, String)>,
    fields: Vec<SampleField>,
) {
    press(form, state);
    let attempt = current(form);
    let ask = |form: &mut Form, id: u64, kind, text: String| {
        form.receive(
            ToGreeter::Prompt {
                attempt,
                id,
                kind,
                text,
            },
            state,
        )
    };
    ask(form, 1, PromptKind::Secret, "Password: ".into());
    for (kind, text) in messages {
        form.receive(
            ToGreeter::Message {
                attempt,
                kind,
                text,
            },
            state,
        );
    }
    for (id, field) in (2u64..).zip(fields) {
        ask(form, id, field.kind, field.label);
        if let Some(n) = field.answered {
            for _ in 0..n {
                form.password.push('x');
            }
            form.apply(Action::Submit, state);
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Overlay {
    sample: Option<Sample>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Sample {
    /// Characters in the field being typed.
    typed: Option<usize>,
    notice: Option<(MessageKind, String)>,
    caps_lock: bool,
    messages: Vec<(MessageKind, String)>,
    fields: Vec<SampleField>,
    /// The chosen row: `guest`, `other`, or a user name.
    row: Option<String>,
    /// The typed user name.
    user_name: String,
    /// `users`, `user_name`, `password`, `session`, `layout`, `log_in`, …
    focus: Option<String>,
    /// The session menu is open.
    menu: bool,
    /// The power question is open for this action: `restart` or `shut_down`.
    question: Option<String>,
    /// What the screen is doing: a name of `data-state`, with `restarting`
    /// and `shutting-down` for `going-down`.
    state: Option<String>,
    /// Every running session started at this local time, `YYYY-MM-DD HH:MM`
    /// (the file's `since` would depend on the machine's time zone).
    running_since: Option<String>,
    /// The on-screen keyboard is open.
    keyboard: bool,
    /// Shift on the keyboard: `once` or `lock`.
    shift: Option<String>,
    /// The symbols key is down.
    symbols: bool,
}

#[derive(Deserialize)]
struct SampleField {
    label: String,
    kind: PromptKind,
    /// Length of a secret answer already sent; none: being typed.
    #[serde(default)]
    answered: Option<usize>,
}

/// Load a custom JSON state file with optional `"sample"` overlay matching
/// `reclogin-greeter --render-png --state FILE`. The field being typed holds
/// `typed` characters unless the sample says how many.
pub fn load_state_file(path: &Path, typed: usize) -> Result<(State, Form)> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut state: State =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let overlay: Overlay = serde_json::from_str(&text)
        .with_context(|| format!("parsing sample in {}", path.display()))?;
    if let Some(text) = overlay
        .sample
        .as_ref()
        .and_then(|s| s.running_since.as_ref())
    {
        let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M")
            .context("sample.running_since must be YYYY-MM-DD HH:MM")?;
        let at = Local
            .from_local_datetime(&naive)
            .earliest()
            .context("sample.running_since is not a valid local time")?;
        for running in &mut state.running {
            running.since = Some(at.timestamp());
        }
    }
    let mut form = Form::new(&state);
    let mut typed = typed;
    if let Some(sample) = overlay.sample {
        typed = sample.typed.unwrap_or(typed);
        if let Some(row) = &sample.row {
            let row = match row.as_str() {
                "guest" => Row::Guest,
                "other" => Row::Other,
                name => Row::User(name.to_string()),
            };
            form.select(row, &state);
            form.entered(&state);
        }
        form.user_name = sample.user_name;
        if !sample.fields.is_empty() {
            converse(&mut form, &state, sample.messages, sample.fields);
        } else {
            form.said = sample.messages;
        }
        if sample.keyboard {
            osk::open(&mut form, &state);
            form.keyboard.shift = match sample.shift.as_deref() {
                Some("once") => Shift::Once,
                Some("lock") => Shift::Lock,
                Some(other) => bail!("sample.shift {other:?} must be once or lock"),
                None => Shift::Off,
            };
            form.keyboard.symbols = sample.symbols;
        }
        if let Some(name) = &sample.state {
            if form.asking().is_some() && name != "asked" {
                for _ in 0..typed {
                    form.password.push('x');
                }
            }
            if !bring_to(&mut form, &state, name) {
                bail!("sample.state {name:?} cannot be reached from this page");
            }
        }
        if sample.menu {
            form.open_menu(&state);
        }
        if let Some(focus) = &sample.focus {
            form.focus = match focus.as_str() {
                "users" => Focus::Users,
                "user_name" => Focus::UserName,
                "password" => Focus::Password,
                "session" => Focus::Session,
                "layout" => Focus::Layout,
                "log_in" => Focus::LogIn,
                "confirm" => Focus::Confirm,
                "cancel" => Focus::Cancel,
                "sleep" => Focus::Power(PowerAction::Sleep),
                "restart" => Focus::Power(PowerAction::Restart),
                "shut_down" => Focus::Power(PowerAction::ShutDown),
                other => bail!("invalid sample.focus {other:?}"),
            };
        }
        if let Some(question) = &sample.question {
            let action = match question.as_str() {
                "restart" => PowerAction::Restart,
                "shut_down" => PowerAction::ShutDown,
                other => bail!("sample.question {other:?} must be restart or shut_down"),
            };
            // What reclogind's `power_question` would list.
            let people = state
                .others_logged_in
                .iter()
                .map(|user| LoggedIn {
                    user: user.clone(),
                    remote: false,
                })
                .collect();
            let focus = form.focus;
            form.ask_power(action, people, &state);
            if sample.focus.is_some() {
                form.focus = focus;
            }
        }
        if sample.notice.is_some() {
            form.notice = sample.notice;
        }
        form.caps_lock = sample.caps_lock;
    }
    if form.stage.listens() {
        for _ in 0..typed {
            form.password.push('x');
        }
    }
    Ok((state, form))
}
