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
    SessionKind, State, User,
};
use crate::ui::form::{Answered, Field, Focus, Form, Row};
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
    ];

    /// States verified by `verify_drawn()` across viewports for H16 slot visibility/occlusion.
    pub const VERIFY_STATES: &[PreviewPreset] = &[
        PreviewPreset::Login,
        PreviewPreset::Other,
        PreviewPreset::WrongPassword,
        PreviewPreset::ExpiredPassword,
        PreviewPreset::Shutdown,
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
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "login" => Some(PreviewPreset::Login),
            "wrong-password" => Some(PreviewPreset::WrongPassword),
            "return" => Some(PreviewPreset::Return),
            "guest" => Some(PreviewPreset::Guest),
            "guest-running" => Some(PreviewPreset::GuestRunning),
            "other" => Some(PreviewPreset::Other),
            "no-users" => Some(PreviewPreset::NoUsers),
            "expired-password" => Some(PreviewPreset::ExpiredPassword),
            "shutdown" => Some(PreviewPreset::Shutdown),
            "keyboard" => Some(PreviewPreset::Keyboard),
            "session-menu" => Some(PreviewPreset::SessionMenu),
            "caps-lock" => Some(PreviewPreset::CapsLock),
            "second-screen" => Some(PreviewPreset::SecondScreen),
            _ => None,
        }
    }

    pub fn is_second_screen(self) -> bool {
        self == PreviewPreset::SecondScreen
    }

    pub fn names_csv() -> &'static str {
        "login, wrong-password, return, guest, guest-running, other, no-users, expired-password, shutdown, keyboard, session-menu, caps-lock, second-screen"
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
        };

        let since_ts = |h: u32, m: u32| -> Option<i64> {
            now.date_naive()
                .and_hms_opt(h, m, 0)
                .and_then(|dt| Local.from_local_datetime(&dt).earliest())
                .map(|d| d.timestamp())
        };

        match self {
            PreviewPreset::Return => {
                state.running.push(RunningSession {
                    user: "kai".into(),
                    name: primary_session,
                    console: 8,
                    since: since_ts(19, 10),
                });
            }
            PreviewPreset::GuestRunning => {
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
                    state.last_session_for.insert("noor".into(), "openbox".into());
                } else {
                    state.last_session_for.insert("noor".into(), "plasmax11".into());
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
                form.focus = Focus::Password;
            }
            PreviewPreset::Return => {
                form.select(Row::User("kai".into()), &state);
                form.entered(&state);
            }
            PreviewPreset::Guest | PreviewPreset::GuestRunning => {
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
                push_typed(&mut form, 4);
                form.talk.changing = true;
                form.talk.asked = true;
                form.talk.messages = vec![
                    (MessageKind::Success, "Current password accepted.".into()),
                    (
                        MessageKind::Info,
                        "You are required to change your password immediately (administrator enforced)."
                            .into(),
                    ),
                ];
                form.talk.fields = vec![
                    Field {
                        label: "New password: ".into(),
                        answer: Some(Answered::Hidden(12)),
                    },
                    Field {
                        label: "Retype new password: ".into(),
                        answer: None,
                    },
                ];
                form.talk.asking = Some((2, PromptKind::Secret));
                form.focus = Focus::Password;
            }
            PreviewPreset::Shutdown => {
                form.question = Some(PowerAction::ShutDown);
                form.question_people = vec![
                    LoggedIn {
                        user: "kai".into(),
                        remote: false,
                    },
                    LoggedIn {
                        user: "noor".into(),
                        remote: false,
                    },
                ];
                form.focus = Focus::Cancel;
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
            PreviewPreset::SecondScreen => {}
        }

        (state, form, self.is_second_screen())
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
    typed: Option<usize>,
    notice: Option<(MessageKind, String)>,
    caps_lock: bool,
    messages: Vec<(MessageKind, String)>,
    fields: Vec<SampleField>,
    row: Option<String>,
    user_name: String,
    focus: Option<String>,
    menu: bool,
    question: Option<String>,
    running_since: Option<String>,
    keyboard: bool,
    shift: Option<String>,
    symbols: bool,
}

#[derive(Deserialize)]
struct SampleField {
    label: String,
    kind: PromptKind,
    #[serde(default)]
    answered: Option<usize>,
}

/// Load a custom JSON state file with optional `"sample"` overlay matching
/// `reclogin-greeter --render-png --state FILE`.
pub fn load_state_file(path: &Path) -> Result<(State, Form)> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading {}", path.display()))?;
    let mut state: State =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let overlay: Overlay =
        serde_json::from_str(&text).with_context(|| format!("parsing sample in {}", path.display()))?;
    if let Some(text) = overlay.sample.as_ref().and_then(|s| s.running_since.as_ref()) {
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
    let mut typed = 0usize;
    if let Some(sample) = overlay.sample {
        typed = sample.typed.unwrap_or(0);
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
            form.question = Some(action);
            form.question_people = state
                .others_logged_in
                .iter()
                .map(|user| LoggedIn {
                    user: user.clone(),
                    remote: false,
                })
                .collect();
        }
        form.notice = sample.notice;
        form.caps_lock = sample.caps_lock;
        form.talk.changing = sample
            .messages
            .iter()
            .any(|(kind, _)| *kind == MessageKind::Success);
        form.talk.messages = sample.messages;
        for (i, field) in sample.fields.into_iter().enumerate() {
            if field.answered.is_none() {
                form.talk.asking = Some((i as u64 + 1, field.kind));
            }
            form.talk.fields.push(Field {
                label: field.label,
                answer: field.answered.map(Answered::Hidden),
            });
        }
        form.talk.asked = !form.talk.fields.is_empty();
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
    }
    for _ in 0..typed {
        form.password.push('x');
    }
    Ok((state, form))
}
