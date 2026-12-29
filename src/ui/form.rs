//! What the person has chosen, typed and focused on the login screen, and
//! how keys, clicks and reclogind's messages change it. What the screen is
//! doing is its [`Stage`], what lies over that its [`Over`]
//! ([`super::stage`]); this part gives the events to them and keeps the
//! fields and the focus in line. No drawing and no devices here: what must be
//! sent comes back as [`Outgoing`].

use super::stage::{Answered, Effect, Over, Said, Stage, GUEST};
use crate::protocol::{
    Framed, LoggedIn, MessageKind, PowerAction, PromptKind, Secret, State, ToDaemon, ToGreeter,
    User, Who,
};
use zeroize::{Zeroize, Zeroizing};

const WHO: &str = "reclogin-greeter";

/// The longest password accepted, in characters. With at most four bytes a
/// character it fits the storage reserved up front, so it is never moved.
const PASSWORD_MAX_CHARS: usize = 256;
const PASSWORD_CAPACITY: usize = PASSWORD_MAX_CHARS * 4;

/// The longest typed user name, in characters.
pub const USER_NAME_MAX_CHARS: usize = 128;

/// Whether `c` may be part of a typed user name: no control characters, no
/// white space, no `/` and no `:` (the daemon refuses the same).
fn name_char(c: char, first: bool) -> bool {
    !c.is_control() && !c.is_whitespace() && c != '/' && c != ':' && !(first && c == '-')
}

/// A user name as it may be sent: only what a login name can be.
pub fn clean_user_name(text: &str) -> String {
    let mut out = String::new();
    for c in text.trim().chars() {
        if out.chars().count() >= USER_NAME_MAX_CHARS {
            break;
        }
        if name_char(c, out.is_empty()) {
            out.push(c);
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Users,
    UserName,
    Password,
    Session,
    Layout,
    LogIn,
    /// "End the guest session", under "Return to the guest session".
    EndGuest,
    /// "Cancel" while there is a login to cancel, and on the power question.
    Cancel,
    /// Nothing: the screen waits for reclogind. A second Enter, or one held
    /// down, must not press "Cancel".
    Nowhere,
    /// A power action of the footer (Tab reaches them after "Log in").
    Power(PowerAction),
    /// "… anyway" on the power question.
    Confirm,
    /// A summary or link of the Agent Page (`Element::uid`), after all else.
    Page(usize),
}

/// A key, as the keyboard layout produced it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Backspace,
    Enter,
    Tab,
    BackTab,
    Up,
    Down,
    Escape,
    /// Ctrl+Alt+F1 to F12.
    Console(u32),
    /// F1: toggle between personalized Agent Page and built-in login screen.
    ToggleFallback,
}

/// What a key or click asks the program to do beyond changing the form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Do what the screen's main button does: log the chosen person in with
    /// the typed password, start the guest, return to a running session, or
    /// answer PAM's question with what is typed.
    Submit,
    /// End the running guest session.
    EndGuest,
    /// Abandon the login attempt.
    Cancel,
    SwitchConsole(u32),
    /// The person picked this session (`Session::id`).
    ChooseSession(String),
    /// Open or close a fold of the Agent Page, or follow a link in it
    /// (`Element::uid`). It stays inside the greeter.
    Page(usize),
    /// Switch to the next keyboard layout.
    NextLayout,
    /// Ask for a power action; `confirmed` once the person has been told
    /// who else is logged in and agreed.
    Power {
        action: PowerAction,
        confirmed: bool,
    },
}

/// The row of the list that is chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row {
    /// A user of the list, by account name.
    User(String),
    Guest,
    /// "Other user…".
    Other,
}

/// Which screen the form is on while no further PAM questions are asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    /// A user who is not logged in: password.
    Login,
    /// A user with a running session: the button returns to it.
    Return,
    Guest,
    /// "Other user…": a user name and a password.
    Other,
    /// No account is listed: the same form, with a note in place of the list.
    NoUsers,
}

impl Screen {
    pub fn has_password(self) -> bool {
        matches!(self, Screen::Login | Screen::Other | Screen::NoUsers)
    }

    pub fn has_user_name(self) -> bool {
        matches!(self, Screen::Other | Screen::NoUsers)
    }
}

/// What the main button starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Goal {
    Begin(Who),
    Return(String),
}

/// What the greeter must send.
pub enum Outgoing {
    Message(ToDaemon),
    /// `answer`, then the raw secret.
    Answer {
        prompt_id: u64,
        secret: Secret,
    },
}

/// Which screen is drawn. The built-in screens and Agent Pages both ask
/// [`Form::shown`], so they cannot differ about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    /// "Shut down for everyone?".
    PowerQuestion(PowerAction),
    /// The login (or a question) with the on-screen keyboard under it.
    Keyboard,
    /// PAM's further questions.
    Conversation,
    /// The page of who is chosen.
    Page(Screen),
}

pub struct Form {
    /// The chosen row of the list.
    pub row: Row,
    pub focus: Focus,
    pub password: Zeroizing<String>,
    pub show_password: bool,
    /// The typed user name ("Other user…"); not a secret.
    pub user_name: String,
    pub caps_lock: bool,
    /// The last message, shown under the password field.
    pub notice: Option<Said>,
    /// PAM's messages of the attempt that failed last: they say why.
    pub said: Vec<Said>,
    /// `Session::id` of the session to start.
    pub session: Option<String>,
    /// What the screen is doing.
    pub stage: Stage,
    /// What lies over it.
    pub over: Over,
    /// The number of the next attempt this greeter starts; the first one
    /// comes from reclogind's `hello`.
    pub next_attempt: u64,
    /// The on-screen keyboard's keys (whether it is open is in `over`).
    pub keyboard: super::osk::Osk,
    /// The summaries and links of the Agent Page on the screen.
    page_stops: Vec<usize>,
}

impl Form {
    pub fn new(state: &State) -> Form {
        let mut form = Form {
            row: Row::Other,
            focus: Focus::Password,
            password: Zeroizing::new(String::with_capacity(PASSWORD_CAPACITY)),
            show_password: false,
            user_name: String::new(),
            caps_lock: false,
            notice: None,
            said: Vec::new(),
            session: None,
            stage: Stage::Ready,
            over: Over::Nothing,
            next_attempt: 1,
            keyboard: super::osk::Osk::default(),
            page_stops: Vec::new(),
        };
        form.row = form.first_row(state);
        form.session = form.default_session(state);
        form.focus = form.entry_focus(state);
        form
    }

    /// The row chosen when nothing was: the last user who logged in, else the
    /// first, else "Other user…".
    fn first_row(&self, state: &State) -> Row {
        state
            .last_user
            .as_ref()
            .and_then(|name| state.users.iter().find(|u| &u.name == name))
            .or(state.users.first())
            .map_or(Row::Other, |u| Row::User(u.name.clone()))
    }

    /// Bring the choices in line with a new `State`: keep the chosen row and
    /// session where they still exist.
    pub fn adopt(&mut self, state: &State) {
        let still = match &self.row {
            Row::User(name) => state.users.iter().any(|u| &u.name == name),
            Row::Guest => state.guest_offered && !state.users.is_empty(),
            Row::Other => true,
        };
        let before = self.row.clone();
        if !still || (state.users.is_empty() && self.row != Row::Other) {
            self.row = self.first_row(state);
        }
        if self.row != before
            || !self
                .session
                .as_ref()
                .is_some_and(|id| state.sessions.iter().any(|s| &s.id == id))
        {
            self.session = self.default_session(state);
        }
        if self.row != before {
            self.focus = self.entry_focus(state);
        }
        // A power action that is gone: its question closes. (Whether it is
        // still needed is reclogind's to say, when it is answered.)
        if self.question().is_some_and(|a| !power_allowed(state, a)) {
            self.over = self.over.closed();
            self.focus = self.entry_focus(state);
        }
        if let Focus::Power(action) = self.focus {
            if !power_allowed(state, action) {
                self.focus = self.entry_focus(state);
            }
        }
        if self.focus == Focus::EndGuest && !guest_running(state) {
            self.focus = self.entry_focus(state);
        }
        // The chosen person got a session (or lost it) while the screen was
        // shown: the screen changes (password field, or the return button),
        // and focus must not stay on a field that is gone.
        let screen = self.screen(state);
        if !self.talking()
            && ((self.focus == Focus::Password && !screen.has_password())
                || (self.focus == Focus::UserName && !screen.has_user_name()))
        {
            self.focus = self.entry_focus(state);
        }
        self.close_menu();
    }

    /// The session a person starts unless they pick another: the one they
    /// used last, else the first.
    fn default_session(&self, state: &State) -> Option<String> {
        let user = match &self.row {
            Row::User(name) => Some(name),
            _ => None,
        };
        user.and_then(|name| state.last_session_for.get(name))
            .filter(|id| state.sessions.iter().any(|s| &s.id == *id))
            .cloned()
            .or_else(|| state.sessions.first().map(|s| s.id.clone()))
    }

    /// The chosen user of the list, with the index of its row.
    pub fn chosen<'a>(&self, state: &'a State) -> Option<(usize, &'a User)> {
        match &self.row {
            Row::User(name) => state
                .users
                .iter()
                .enumerate()
                .find(|(_, u)| &u.name == name),
            _ => None,
        }
    }

    pub fn screen(&self, state: &State) -> Screen {
        if state.users.is_empty() {
            return Screen::NoUsers;
        }
        match &self.row {
            Row::Guest => Screen::Guest,
            Row::Other => Screen::Other,
            Row::User(_) => match self.chosen(state) {
                Some((_, user)) if user.logged_in => Screen::Return,
                _ => Screen::Login,
            },
        }
    }

    /// Whether the session picker is shown: only when there is a choice.
    pub fn picker(&self, state: &State) -> bool {
        self.stage.can_choose() && self.picker_place(state)
    }

    /// Whether the page has a place for the picker. It stays, empty, while
    /// the screen waits.
    pub fn picker_place(&self, state: &State) -> bool {
        state.sessions.len() > 1
            && !matches!(self.screen(state), Screen::Return)
            && !(self.screen(state) == Screen::Guest && guest_running(state))
    }

    /// Which screen is drawn now.
    pub fn shown(&self, state: &State) -> Shown {
        if let Over::PowerQuestion { action, .. } = &self.over {
            Shown::PowerQuestion(*action)
        } else if self.over.keyboard() && super::osk::eligible(self, state) {
            Shown::Keyboard
        } else if self.talking() {
            Shown::Conversation
        } else {
            Shown::Page(self.screen(state))
        }
    }

    /// The action of the power question, while it is shown.
    pub fn question(&self) -> Option<PowerAction> {
        match &self.over {
            Over::PowerQuestion { action, .. } => Some(*action),
            Over::Nothing | Over::SessionMenu { .. } | Over::Keyboard => None,
        }
    }

    /// Who reclogind said is logged in, for the power question.
    pub fn question_people(&self) -> &[LoggedIn] {
        match &self.over {
            Over::PowerQuestion { people, .. } => people,
            Over::Nothing | Over::SessionMenu { .. } | Over::Keyboard => &[],
        }
    }

    /// The highlighted entry of the session menu, while it is open.
    pub fn menu(&self) -> Option<usize> {
        match &self.over {
            Over::SessionMenu { at, .. } => Some(*at),
            Over::Nothing | Over::PowerQuestion { .. } | Over::Keyboard => None,
        }
    }

    pub fn close_menu(&mut self) {
        if self.menu().is_some() {
            self.over = self.over.closed();
        }
    }

    /// PAM's messages: those of the attempt under way, else those of the one
    /// that failed last.
    pub fn messages(&self) -> &[Said] {
        match (&self.stage, self.stage.talk()) {
            (Stage::Auto { messages, .. }, _) => messages,
            (_, Some(talk)) => &talk.messages,
            (_, None) => &self.said,
        }
    }

    /// PAM's further questions, answered and open.
    pub fn fields(&self) -> &[super::stage::Field] {
        self.stage.talk().map_or(&[], |talk| &talk.fields)
    }

    /// The questions change an expired password.
    pub fn changing(&self) -> bool {
        self.stage.talk().is_some_and(|talk| talk.changing)
    }

    /// The kind of the question being typed.
    pub fn asking(&self) -> Option<PromptKind> {
        match &self.stage {
            Stage::Asked { kind, .. } => Some(*kind),
            Stage::Ready
            | Stage::Auto { .. }
            | Stage::Checking { .. }
            | Stage::Starting { .. }
            | Stage::Cancelling { .. }
            | Stage::Returning { .. }
            | Stage::EndingGuest { .. }
            | Stage::GoingDown { .. } => None,
        }
    }

    /// Where focus starts on the screen: where the person types first, and
    /// nowhere while the screen waits.
    fn entry_focus(&self, state: &State) -> Focus {
        if !self.stage.listens() {
            return Focus::Nowhere;
        }
        if self.talking() {
            return Focus::Password;
        }
        match self.screen(state) {
            Screen::Login => Focus::Password,
            Screen::Other | Screen::NoUsers => Focus::UserName,
            Screen::Guest | Screen::Return => Focus::LogIn,
        }
    }

    /// A row was chosen by pointer or by Enter: focus goes where typing
    /// starts.
    pub fn entered(&mut self, state: &State) {
        self.focus = self.entry_focus(state);
    }

    /// Whether PAM asked further questions: the screen shows them instead of
    /// the user list and the password.
    pub fn talking(&self) -> bool {
        !self.fields().is_empty()
    }

    /// Give an event to the stage and bring the rest of the form in line.
    /// `None`: it has no row in the table, and nothing changed.
    fn step(
        &mut self,
        state: &State,
        event: impl FnOnce(Stage) -> (Stage, Effect),
    ) -> Option<Vec<Outgoing>> {
        let (stage, effect) = event(std::mem::replace(&mut self.stage, Stage::Ready));
        self.stage = stage;
        let mut out = Vec::new();
        match effect {
            Effect::Ignored => return None,
            Effect::Done => {}
            Effect::Answer { id, secret } => out.push(Outgoing::Answer {
                prompt_id: id,
                secret,
            }),
            Effect::Question => {
                self.clear_password();
                self.show_password = false;
                self.notice = None;
                self.close_menu();
                self.focus = self.entry_focus(state);
            }
            Effect::Back {
                messages,
                notice,
                erase,
            } => {
                self.said = messages;
                self.notice = notice;
                if erase {
                    self.clear_password();
                    self.show_password = false;
                }
                // The user (or typed name) and session are kept. Focus goes
                // to the password (the button where there is none), unless
                // the person was at work on the page meanwhile.
                if self.question().is_none()
                    && (erase || matches!(self.focus, Focus::Nowhere | Focus::Cancel))
                {
                    self.focus = if self.screen(state).has_password() {
                        Focus::Password
                    } else {
                        Focus::LogIn
                    };
                }
            }
        }
        if !self.stage.listens() {
            self.focus = Focus::Nowhere;
        }
        self.over = std::mem::replace(&mut self.over, Over::Nothing).settled(&self.stage);
        Some(out)
    }

    /// Take a message from reclogind that is about the login or about power.
    /// The others are the greeter's own.
    pub fn receive(&mut self, message: ToGreeter, state: &State) -> Vec<Outgoing> {
        let what = message.kind();
        let before = self.stage.name();
        let done = match message {
            ToGreeter::AutoLogin { user } => {
                self.said.clear();
                self.step(state, |s| s.auto_login(user))
            }
            ToGreeter::Prompt {
                attempt,
                id,
                kind,
                text,
            } => self.step(state, |s| s.prompt(attempt, id, kind, text)),
            ToGreeter::Message {
                attempt,
                kind,
                text,
            } => self.step(state, |s| s.message(attempt, kind, text)),
            ToGreeter::Accepted { attempt } => self.step(state, |s| s.accepted(attempt)),
            ToGreeter::AuthResult { attempt, ok, text } => {
                self.step(state, |s| s.auth_result(attempt, ok, text))
            }
            ToGreeter::GoingDown { action } => self.step(state, |s| s.going_down(action)),
            // The service's reason, as the error line. In S9 it ends the
            // state, in any other the question, if open, stays.
            ToGreeter::PowerRefused { text } => {
                if matches!(self.stage, Stage::GoingDown { .. }) {
                    self.step(state, |s| s.power_refused(text))
                } else {
                    self.notice = Some((MessageKind::Error, text));
                    Some(Vec::new())
                }
            }
            ToGreeter::Notice { kind, text } => {
                self.notice = Some((kind, text));
                Some(Vec::new())
            }
            // reclogind's question before a restart or shut down while
            // people are logged in: its list, not the greeter's own idea.
            ToGreeter::PowerQuestion { action, people } => {
                self.ask_power(action, people, state);
                Some(Vec::new())
            }
            ToGreeter::Hello { .. }
            | ToGreeter::Display { .. }
            | ToGreeter::Device { .. }
            | ToGreeter::DeviceRefused { .. }
            | ToGreeter::State(_)
            | ToGreeter::Pause
            | ToGreeter::Resume
            | ToGreeter::Quit
            | ToGreeter::Ping { .. } => None,
        };
        done.unwrap_or_else(|| {
            crate::log(WHO, format_args!("{what} passed over in state {before}"));
            Vec::new()
        })
    }

    /// Another console comes to the front. A typed password does not wait on
    /// a screen nobody sees, and not silently: the screen says so when it is
    /// shown again. One already sent is not affected. Nor does a question
    /// about power wait on it.
    pub fn left(&mut self, state: &State) {
        if !self.password.is_empty() {
            self.clear_password();
            self.notice = Some((
                MessageKind::Info,
                "The password was cleared when you left this screen.".into(),
            ));
        }
        self.close_question(state);
    }

    fn take_attempt(&mut self) -> u64 {
        let attempt = self.next_attempt;
        self.next_attempt += 1;
        attempt
    }

    /// Do what a key or click asked for. [`Action::NextLayout`] and
    /// [`Action::Page`] are the greeter's own: the keymap and the page are not
    /// the form's.
    pub fn apply(&mut self, action: Action, state: &State) -> Vec<Outgoing> {
        let send = |message| vec![Outgoing::Message(message)];
        match action {
            Action::NextLayout | Action::Page(_) => Vec::new(),
            Action::SwitchConsole(number) => send(ToDaemon::SwitchConsole { number }),
            Action::ChooseSession(id) => send(ToDaemon::ChooseSession { id }),
            Action::Power { action, confirmed } => {
                self.over = self.over.closed();
                self.focus = Focus::Power(action);
                self.notice = None;
                send(ToDaemon::Power { action, confirmed })
            }
            Action::EndGuest => {
                if !guest_running(state) || !matches!(self.stage, Stage::Ready) {
                    return Vec::new();
                }
                let attempt = self.take_attempt();
                self.forget();
                match self.step(state, |s| s.end_guest(attempt)) {
                    Some(_) => send(ToDaemon::EndGuest { attempt }),
                    None => Vec::new(),
                }
            }
            Action::Cancel => {
                let Some(attempt) = self.stage.attempt() else {
                    return Vec::new();
                };
                // An answer half typed goes; what was typed during an
                // automatic login was not for it.
                let answer = self.asking().is_some();
                match self.step(state, Stage::cancel) {
                    Some(_) => {
                        if answer {
                            self.clear_password();
                        }
                        self.notice = None;
                        send(ToDaemon::Cancel { attempt })
                    }
                    None => Vec::new(),
                }
            }
            Action::Submit => self.send_form(state),
        }
    }

    /// The last failure is no longer shown: something new was sent.
    fn forget(&mut self) {
        self.notice = None;
        self.said.clear();
    }

    /// Send what is on the screen: the answer to PAM's question, or the
    /// login (or return) the main button stands for.
    fn send_form(&mut self, state: &State) -> Vec<Outgoing> {
        if let Some(kind) = self.asking() {
            let shown = match kind {
                PromptKind::Visible => Answered::Shown(self.password.to_string()),
                PromptKind::Secret => Answered::Hidden(self.password.chars().count()),
            };
            let secret = Secret::copy_from(&self.password);
            self.clear_password();
            self.show_password = false;
            self.notice = None;
            return self
                .step(state, |s| s.answer(shown, secret))
                .unwrap_or_default();
        }
        if !matches!(self.stage, Stage::Ready) {
            return Vec::new();
        }
        let Some(goal) = self.goal(state) else {
            return Vec::new();
        };
        self.forget();
        let attempt = self.take_attempt();
        let who = match goal {
            // reclogind answers with `auth_result`: ok when the session came
            // to the front, else why not.
            Goal::Return(user) => {
                let to = user.clone();
                self.step(state, |s| s.return_to(attempt, to));
                return vec![Outgoing::Message(ToDaemon::ReturnTo { attempt, user })];
            }
            Goal::Begin(who) => who,
        };
        let guest = who == Who::Guest;
        let secret = (!guest).then(|| Secret::copy_from(&self.password));
        self.clear_password();
        self.show_password = false;
        self.step(state, |s| s.begin(attempt, guest, secret));
        let mut out = Vec::new();
        if let Some(id) = &self.session {
            out.push(Outgoing::Message(ToDaemon::ChooseSession {
                id: id.clone(),
            }));
        }
        out.push(Outgoing::Message(ToDaemon::Begin { attempt, who }));
        out
    }

    /// Choose a row of the list. Nothing typed for the other row is kept
    /// except the typed user name.
    pub fn select(&mut self, row: Row, state: &State) {
        if !self.stage.can_choose() {
            return;
        }
        match &row {
            Row::User(name) if !state.users.iter().any(|u| &u.name == name) => return,
            Row::Guest if !state.guest_offered => return,
            _ => {}
        }
        if self.row != row {
            self.row = row;
            self.clear_password();
            self.show_password = false;
            self.notice = None;
            self.said.clear();
            self.session = self.default_session(state);
        }
    }

    /// The rows of the list, in order.
    pub fn rows(state: &State) -> Vec<Row> {
        let mut rows: Vec<Row> = state
            .users
            .iter()
            .map(|u| Row::User(u.name.clone()))
            .collect();
        if state.guest_offered {
            rows.push(Row::Guest);
        }
        rows.push(Row::Other);
        rows
    }

    pub fn clear_password(&mut self) {
        // Zeroize overwrites the whole storage; keep the reserved capacity.
        self.password.zeroize();
        if self.password.capacity() < PASSWORD_CAPACITY {
            self.password.reserve_exact(PASSWORD_CAPACITY);
        }
    }

    fn focus_order(&self, state: &State) -> Vec<Focus> {
        let multiple_layouts = state.layouts.len() > 1;
        if self.question().is_some() {
            let mut order = vec![Focus::Confirm, Focus::Cancel];
            if multiple_layouts {
                order.push(Focus::Layout);
            }
            order.extend(power_focuses(state));
            return order;
        }
        if !self.stage.listens() {
            // While it waits: Cancel, where there is one, and the layout.
            let mut order = Vec::new();
            if self.stage.can_cancel() {
                order.push(Focus::Cancel);
            }
            if multiple_layouts {
                order.push(Focus::Layout);
            }
            return order;
        }
        if self.talking() {
            let mut order = vec![Focus::Password, Focus::LogIn, Focus::Cancel];
            if multiple_layouts {
                order.push(Focus::Layout);
            }
            order.extend(power_focuses(state));
            return order;
        }
        let screen = self.screen(state);
        let mut order = Vec::new();
        if screen != Screen::NoUsers {
            order.push(Focus::Users);
        }
        if screen.has_user_name() {
            order.push(Focus::UserName);
        }
        if screen.has_password() {
            order.push(Focus::Password);
        }
        if self.picker(state) {
            order.push(Focus::Session);
        }
        if multiple_layouts {
            order.push(Focus::Layout);
        }
        order.push(Focus::LogIn);
        if self.stage.can_cancel() {
            order.push(Focus::Cancel);
        }
        if screen == Screen::Guest && guest_running(state) {
            order.push(Focus::EndGuest);
        }
        order.extend(power_focuses(state));
        order.extend(self.page_stops.iter().map(|uid| Focus::Page(*uid)));
        order
    }

    /// What of the Agent Page can have the focus, after it was drawn. A
    /// focus on what is gone goes back to where the person types. `true`: the
    /// focus moved.
    pub fn set_page_stops(&mut self, stops: Vec<usize>, state: &State) -> bool {
        self.page_stops = stops;
        match self.focus {
            Focus::Page(uid) if !self.page_stops.contains(&uid) => {
                self.focus = self.entry_focus(state);
                true
            }
            _ => false,
        }
    }

    fn move_focus(&mut self, state: &State, forward: bool) {
        let order = self.focus_order(state);
        if order.is_empty() {
            return;
        }
        let at = order.iter().position(|f| *f == self.focus);
        let next = match (at, forward) {
            (Some(at), true) => (at + 1) % order.len(),
            (Some(at), false) => (at + order.len() - 1) % order.len(),
            // From nowhere: in at one end.
            (None, true) => 0,
            (None, false) => order.len() - 1,
        };
        self.focus = order[next];
    }

    /// Which field typed characters go to, for a screen: the user name until
    /// there is one (or while it is focused), else the password.
    fn typing_target(&self, state: &State) -> Option<Focus> {
        let screen = self.screen(state);
        if self.talking() {
            return Some(Focus::Password);
        }
        match (screen.has_user_name(), screen.has_password()) {
            (true, _) if self.focus == Focus::UserName => Some(Focus::UserName),
            (true, _) if self.focus != Focus::Password && self.user_name.is_empty() => {
                Some(Focus::UserName)
            }
            (_, true) => Some(Focus::Password),
            _ => None,
        }
    }

    /// Open the session menu on the session in use.
    pub fn open_menu(&mut self, state: &State) {
        if !self.picker(state) || self.question().is_some() {
            return;
        }
        let at = self
            .session
            .as_ref()
            .and_then(|id| state.sessions.iter().position(|s| &s.id == id))
            .unwrap_or(0);
        self.over = Over::SessionMenu {
            at,
            keyboard: self.over.keyboard(),
        };
        self.focus = Focus::Session;
    }

    /// Choose the session at `index` of the menu and close it.
    pub fn pick_session(&mut self, index: usize, state: &State) -> Option<Action> {
        self.close_menu();
        self.focus = Focus::Session;
        let session = state.sessions.get(index)?;
        self.session = Some(session.id.clone());
        Some(Action::ChooseSession(session.id.clone()))
    }

    fn menu_key(&mut self, key: Key, state: &State) -> Option<Action> {
        let Over::SessionMenu { at, .. } = &mut self.over else {
            return None;
        };
        let last = state.sessions.len().saturating_sub(1);
        match key {
            Key::Console(n) => return Some(Action::SwitchConsole(n)),
            Key::Up => *at = at.saturating_sub(1),
            Key::Down => *at = (*at + 1).min(last),
            Key::Enter | Key::Char(' ') => {
                let at = *at;
                return self.pick_session(at, state);
            }
            Key::Escape => self.close_menu(),
            Key::Tab | Key::BackTab => {
                self.close_menu();
                self.move_focus(state, key == Key::Tab);
            }
            _ => {}
        }
        None
    }

    /// A footer power action was chosen (pointer, or Enter or Space on it):
    /// asked for at once, unconfirmed. When people are logged in reclogind
    /// answers a restart or shut down with its question ([`Form::ask_power`]).
    /// Not while a login is under way.
    pub fn press_power(&mut self, action: PowerAction, state: &State) -> Option<Action> {
        if !self.stage.listens() || !power_allowed(state, action) {
            return None;
        }
        self.notice = None;
        self.over = self.over.closed();
        self.focus = Focus::Power(action);
        Some(Action::Power {
            action,
            confirmed: false,
        })
    }

    /// reclogind asks before `action`: `people` are logged in.
    pub fn ask_power(&mut self, action: PowerAction, people: Vec<LoggedIn>, state: &State) {
        if !self.stage.listens() || !power_allowed(state, action) {
            return;
        }
        self.notice = None;
        self.over = Over::PowerQuestion {
            action,
            people,
            keyboard: self.over.keyboard(),
        };
        // Not on "… anyway": Enter must not shut everyone's work down.
        self.focus = Focus::Cancel;
    }

    /// Leave the power question: focus goes back to the footer action it
    /// was opened from.
    pub fn close_question(&mut self, state: &State) {
        let Some(action) = self.question() else {
            return;
        };
        self.over = self.over.closed();
        self.focus = if power_allowed(state, action) {
            Focus::Power(action)
        } else {
            self.entry_focus(state)
        };
    }

    fn question_key(&mut self, key: Key, state: &State) -> Option<Action> {
        let action = self.question()?;
        match key {
            Key::Console(n) => return Some(Action::SwitchConsole(n)),
            Key::Tab => self.move_focus(state, true),
            Key::BackTab => self.move_focus(state, false),
            Key::Escape => self.close_question(state),
            Key::Enter | Key::Char(' ') => match self.focus {
                Focus::Confirm => {
                    return Some(Action::Power {
                        action,
                        confirmed: true,
                    })
                }
                Focus::Cancel => self.close_question(state),
                Focus::Power(other) => return self.press_power(other, state),
                Focus::Layout => return (state.layouts.len() > 1).then_some(Action::NextLayout),
                _ => {}
            },
            _ => {}
        }
        None
    }

    /// Apply a key. Returns what the program must do beyond redrawing.
    pub fn key(&mut self, key: Key, state: &State) -> Option<Action> {
        if self.question().is_some() {
            return self.question_key(key, state);
        }
        if self.menu().is_some() {
            return self.menu_key(key, state);
        }
        match key {
            Key::Console(n) => return Some(Action::SwitchConsole(n)),
            Key::Tab => self.move_focus(state, true),
            Key::BackTab => self.move_focus(state, false),
            Key::Up | Key::Down if self.focus == Focus::Users && !self.talking() => {
                let rows = Form::rows(state);
                if let Some(at) = rows.iter().position(|r| *r == self.row) {
                    let next = if key == Key::Up {
                        at.checked_sub(1)
                    } else {
                        Some(at + 1)
                    };
                    if let Some(row) = next.and_then(|i| rows.get(i)) {
                        // Browsing the list: focus stays on it.
                        self.select(row.clone(), state);
                    }
                }
            }
            Key::Enter => match self.focus {
                Focus::Users => self.entered(state),
                Focus::UserName => self.focus = Focus::Password,
                Focus::Password | Focus::LogIn => return self.submit(state),
                Focus::EndGuest => return Some(Action::EndGuest),
                Focus::Cancel => return Some(Action::Cancel),
                Focus::Session => self.open_menu(state),
                Focus::Layout => return (state.layouts.len() > 1).then_some(Action::NextLayout),
                Focus::Power(action) => return self.press_power(action, state),
                Focus::Page(uid) => return Some(Action::Page(uid)),
                Focus::Confirm | Focus::Nowhere => {}
            },
            Key::Char(' ')
                if matches!(
                    self.focus,
                    Focus::Session
                        | Focus::LogIn
                        | Focus::EndGuest
                        | Focus::Cancel
                        | Focus::Layout
                        | Focus::Power(_)
                        | Focus::Page(_)
                ) =>
            {
                match self.focus {
                    Focus::Power(action) => return self.press_power(action, state),
                    Focus::Session => self.open_menu(state),
                    Focus::Layout => {
                        return (state.layouts.len() > 1).then_some(Action::NextLayout)
                    }
                    Focus::EndGuest => return Some(Action::EndGuest),
                    Focus::Cancel => return Some(Action::Cancel),
                    Focus::Page(uid) => return Some(Action::Page(uid)),
                    _ => return self.submit(state),
                }
            }
            Key::Escape if self.stage.listens() => match self.focus {
                Focus::Password => self.clear_password(),
                Focus::UserName => self.user_name.clear(),
                _ => {}
            },
            Key::Backspace if self.stage.listens() => match self.typing_target(state) {
                Some(Focus::UserName) => {
                    self.focus = Focus::UserName;
                    self.user_name.pop();
                }
                Some(_) => {
                    self.focus = Focus::Password;
                    self.password.pop();
                }
                None => {}
            },
            Key::Char(c) if self.stage.listens() && !c.is_control() => {
                match self.typing_target(state) {
                    Some(Focus::UserName) => {
                        self.focus = Focus::UserName;
                        if self.user_name.chars().count() < USER_NAME_MAX_CHARS
                            && name_char(c, self.user_name.is_empty())
                        {
                            self.user_name.push(c);
                        }
                    }
                    Some(_) => {
                        self.focus = Focus::Password;
                        if self.password.chars().count() < PASSWORD_MAX_CHARS {
                            self.password.push(c);
                        }
                    }
                    None => {}
                }
            }
            _ => {}
        }
        None
    }

    /// What the main button does now, if anything.
    pub fn goal(&self, state: &State) -> Option<Goal> {
        match self.screen(state) {
            Screen::Login => self.chosen(state).map(|(_, u)| {
                Goal::Begin(Who::User {
                    name: u.name.clone(),
                })
            }),
            Screen::Return => self
                .chosen(state)
                .map(|(_, u)| Goal::Return(u.name.clone())),
            // A guest session already runs: back to it, not a second one.
            Screen::Guest if guest_running(state) => Some(Goal::Return(GUEST.into())),
            Screen::Guest => Some(Goal::Begin(Who::Guest)),
            Screen::Other | Screen::NoUsers => {
                let name = clean_user_name(&self.user_name);
                (!name.is_empty()).then_some(Goal::Begin(Who::TypedUser { name }))
            }
        }
    }

    fn submit(&mut self, state: &State) -> Option<Action> {
        // In S2 the button waits until the automatic login has ended.
        if !matches!(self.stage, Stage::Ready | Stage::Asked { .. }) {
            return None;
        }
        let screen = self.screen(state);
        if self.asking().is_none() {
            if screen.has_user_name() && clean_user_name(&self.user_name).is_empty() {
                self.notice = Some((MessageKind::Error, "Type a user name first.".into()));
                self.focus = Focus::UserName;
                return None;
            }
            if !screen.has_password() {
                return self.goal(state).map(|_| Action::Submit);
            }
        }
        // An empty secret never reaches PAM; an empty visible answer may.
        let secret = self.asking() != Some(PromptKind::Visible);
        if secret && self.password.is_empty() {
            self.notice = Some((MessageKind::Error, "Type your password first.".into()));
            self.focus = Focus::Password;
            return None;
        }
        Some(Action::Submit)
    }
}

/// Whether a guest session is running (the guest is not in `State::users`;
/// the login service's list of running sessions has it).
pub fn guest_running(state: &State) -> bool {
    state.running.iter().any(|s| s.user == GUEST)
}

/// Whether the footer offers `action` (the login service allows it).
pub fn power_allowed(state: &State, action: PowerAction) -> bool {
    match action {
        PowerAction::Sleep => state.power.sleep,
        PowerAction::Restart => state.power.restart,
        PowerAction::ShutDown => state.power.shut_down,
    }
}

/// The footer's power actions in the order drawn and tabbed.
fn power_focuses(state: &State) -> Vec<Focus> {
    [
        PowerAction::Sleep,
        PowerAction::Restart,
        PowerAction::ShutDown,
    ]
    .into_iter()
    .filter(|a| power_allowed(state, *a))
    .map(Focus::Power)
    .collect()
}
