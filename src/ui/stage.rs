//! What the login screen is doing: one state at a time (`docs/states.md`,
//! part 1, S1 to S9), and one thing that may lie over it (L1 to L3).
//!
//! Each event has one function that takes the state and gives the next one,
//! with what the greeter must do about it. They touch no device and send
//! nothing. An event for another attempt, or one without a row in the table,
//! leaves the state as it was and says so ([`Effect::Ignored`]).
//!
//! What belongs to a state is inside it: the password on its way to PAM's
//! first question, the number of the question being typed, what PAM said.
//! Leaving the state drops it, and a [`Secret`] is overwritten when dropped.

use crate::protocol::{LoggedIn, MessageKind, PowerAction, PromptKind, Secret, State, AUTOMATIC};

/// A line and what kind it is.
pub type Said = (MessageKind, String);

/// What PAM said and asked during the login attempt under way.
#[derive(Default)]
pub struct Talk {
    /// Messages (PAM's, and reclogind's own `Success` line), word for word,
    /// in order, since the attempt began.
    pub messages: Vec<Said>,
    /// Questions after the first password, in order; the last one without
    /// an answer is the one being typed (into `Form::password`).
    pub fields: Vec<Field>,
    /// How many of `messages` there were at the last answer.
    pub answered_at: usize,
    /// reclogind said the current password was accepted (`Success`): the
    /// questions after it change the password.
    pub changing: bool,
}

pub struct Field {
    /// PAM's prompt, word for word.
    pub label: String,
    pub answer: Option<Answered>,
}

/// What an answered question still shows. A secret answer keeps only its
/// length: the text itself was sent and overwritten.
pub enum Answered {
    Hidden(usize),
    Shown(String),
}

impl Talk {
    /// A new question. One asked before is a new try: that field, those after
    /// it and the messages from before the last answer go (the ones since say
    /// why it is asked again).
    fn ask(&mut self, label: String) {
        if let Some(at) = self.fields.iter().position(|f| f.label == label) {
            self.fields.truncate(at);
            let old = self.answered_at.min(self.messages.len());
            self.messages.drain(..old);
            self.answered_at = 0;
        }
        self.fields.push(Field {
            label,
            answer: None,
        });
    }

    /// The question being typed was answered: keep what it may still show.
    fn answered(&mut self, answer: Answered) {
        self.answered_at = self.messages.len();
        if let Some(field) = self.fields.iter_mut().rev().find(|f| f.answer.is_none()) {
            field.answer = Some(answer);
        }
    }

    fn hear(&mut self, kind: MessageKind, text: String) {
        self.changing |= kind == MessageKind::Success;
        self.messages.push((kind, text));
    }
}

/// The states S1 to S9.
pub enum Stage {
    /// S1: waits for the person. Which page that is follows from the chosen
    /// row (`Form::screen`), and is never stored.
    Ready,
    /// S2: the automatic login runs. The page stays usable.
    Auto { user: String, messages: Vec<Said> },
    /// S3: PAM checks, or the guest's session is prepared.
    Checking {
        attempt: u64,
        guest: bool,
        /// The typed password, kept from Enter until PAM's first question.
        secret: Option<Secret>,
        talk: Talk,
    },
    /// S4: PAM asked a question of its own; the person types the answer.
    Asked {
        attempt: u64,
        id: u64,
        kind: PromptKind,
        talk: Talk,
    },
    /// S5: the person was accepted, the desktop comes.
    Starting { attempt: u64, talk: Talk },
    /// S6: "Cancel" was sent; the attempt is being ended.
    Cancelling { attempt: u64, talk: Talk },
    /// S7: back to this person's running session.
    Returning { attempt: u64, user: String },
    /// S8: the guest's session is being ended.
    EndingGuest { attempt: u64 },
    /// S9: the login service accepted a restart or shut down.
    GoingDown { action: PowerAction },
}

/// What the greeter must do about an event.
pub enum Effect {
    /// No row of the table: nothing changed.
    Ignored,
    /// The new state says it all.
    Done,
    /// Send this secret as the answer to this question.
    Answer { id: u64, secret: Secret },
    /// A new field to type into: an empty one, with the focus on it.
    Question,
    /// Back on S1. `erase`: what is typed belonged to the attempt and goes.
    Back {
        messages: Vec<Said>,
        notice: Option<Said>,
        erase: bool,
    },
}

type Step = (Stage, Effect);

fn back(messages: Vec<Said>, text: String, erase: bool) -> Step {
    let notice = (!text.is_empty()).then_some((MessageKind::Error, text));
    (
        Stage::Ready,
        Effect::Back {
            messages,
            notice,
            erase,
        },
    )
}

impl Stage {
    /// The number of the attempt this state waits for, if it waits for one.
    pub fn attempt(&self) -> Option<u64> {
        match self {
            Stage::Auto { .. } => Some(AUTOMATIC),
            Stage::Checking { attempt, .. }
            | Stage::Asked { attempt, .. }
            | Stage::Starting { attempt, .. }
            | Stage::Cancelling { attempt, .. }
            | Stage::Returning { attempt, .. }
            | Stage::EndingGuest { attempt } => Some(*attempt),
            Stage::Ready | Stage::GoingDown { .. } => None,
        }
    }

    /// Its name for Agent Pages (`data-state`) and logs.
    pub fn name(&self) -> &'static str {
        match self {
            Stage::Ready => "ready",
            Stage::Auto { .. } => "auto",
            Stage::Checking { .. } => "checking",
            Stage::Asked { .. } => "asked",
            Stage::Starting { .. } => "starting",
            Stage::Cancelling { .. } => "cancelling",
            Stage::Returning { .. } => "returning",
            Stage::EndingGuest { .. } => "ending-guest",
            Stage::GoingDown { .. } => "going-down",
        }
    }

    /// What it says while it waits, in the place of the line under the field
    /// or the button. S1 and S4 wait for the person and say nothing.
    pub fn words(&self, state: &State) -> Option<String> {
        match self {
            Stage::Ready | Stage::Asked { .. } => None,
            Stage::Auto { user, .. } => Some(format!(
                "Logging in {} automatically",
                first_name(state, user)
            )),
            Stage::Checking { guest: true, .. } => Some("Preparing the guest session…".into()),
            Stage::Checking { guest: false, .. } => Some("Checking the password…".into()),
            Stage::Starting { .. } => Some("Starting the desktop…".into()),
            Stage::Cancelling { .. } => Some("Cancelling…".into()),
            Stage::Returning { user, .. } if user == GUEST => {
                Some("Going back to the guest session…".into())
            }
            Stage::Returning { user, .. } => Some(format!(
                "Going back to {}'s desktop…",
                first_name(state, user)
            )),
            Stage::EndingGuest { .. } => Some("Ending the guest session…".into()),
            Stage::GoingDown { action } => Some(
                match action {
                    PowerAction::Restart => "Restarting…",
                    PowerAction::ShutDown => "Shutting down…",
                    PowerAction::Sleep => "Going to sleep…",
                }
                .into(),
            ),
        }
    }

    /// The person can choose someone or a session (S1, S2).
    pub fn can_choose(&self) -> bool {
        match self {
            Stage::Ready | Stage::Auto { .. } => true,
            Stage::Checking { .. }
            | Stage::Asked { .. }
            | Stage::Starting { .. }
            | Stage::Cancelling { .. }
            | Stage::Returning { .. }
            | Stage::EndingGuest { .. }
            | Stage::GoingDown { .. } => false,
        }
    }

    /// The fields take typing, and the footer's power actions work (S1, S2,
    /// S4).
    pub fn listens(&self) -> bool {
        self.can_choose() || matches!(self, Stage::Asked { .. })
    }

    /// There is something to cancel (S2 to S5).
    pub fn can_cancel(&self) -> bool {
        match self {
            Stage::Auto { .. }
            | Stage::Checking { .. }
            | Stage::Asked { .. }
            | Stage::Starting { .. } => true,
            Stage::Ready
            | Stage::Cancelling { .. }
            | Stage::Returning { .. }
            | Stage::EndingGuest { .. }
            | Stage::GoingDown { .. } => false,
        }
    }

    pub fn talk(&self) -> Option<&Talk> {
        match self {
            Stage::Checking { talk, .. }
            | Stage::Asked { talk, .. }
            | Stage::Starting { talk, .. }
            | Stage::Cancelling { talk, .. } => Some(talk),
            Stage::Ready
            | Stage::Auto { .. }
            | Stage::Returning { .. }
            | Stage::EndingGuest { .. }
            | Stage::GoingDown { .. } => None,
        }
    }

    // -- events from the person ---------------------------------------------

    /// "Log in" or "Start the guest session" on S1.
    pub fn begin(self, attempt: u64, guest: bool, secret: Option<Secret>) -> Step {
        match self {
            Stage::Ready => (
                Stage::Checking {
                    attempt,
                    guest,
                    secret,
                    talk: Talk::default(),
                },
                Effect::Done,
            ),
            other => (other, Effect::Ignored),
        }
    }

    /// The typed answer to PAM's question.
    pub fn answer(self, shown: Answered, secret: Secret) -> Step {
        match self {
            Stage::Asked {
                attempt,
                id,
                kind: _,
                mut talk,
            } => {
                talk.answered(shown);
                (
                    Stage::Checking {
                        attempt,
                        guest: false,
                        secret: None,
                        talk,
                    },
                    Effect::Answer { id, secret },
                )
            }
            other => (other, Effect::Ignored),
        }
    }

    /// "Cancel". Once: S6 has no such button.
    pub fn cancel(self) -> Step {
        match self {
            Stage::Auto { messages, .. } => (
                Stage::Cancelling {
                    attempt: AUTOMATIC,
                    talk: Talk {
                        messages,
                        ..Talk::default()
                    },
                },
                Effect::Done,
            ),
            Stage::Checking { attempt, talk, .. }
            | Stage::Asked { attempt, talk, .. }
            | Stage::Starting { attempt, talk } => {
                (Stage::Cancelling { attempt, talk }, Effect::Done)
            }
            other @ (Stage::Ready
            | Stage::Cancelling { .. }
            | Stage::Returning { .. }
            | Stage::EndingGuest { .. }
            | Stage::GoingDown { .. }) => (other, Effect::Ignored),
        }
    }

    /// "Return to …'s desktop".
    pub fn return_to(self, attempt: u64, user: String) -> Step {
        match self {
            Stage::Ready => (Stage::Returning { attempt, user }, Effect::Done),
            other => (other, Effect::Ignored),
        }
    }

    /// "End the guest session".
    pub fn end_guest(self, attempt: u64) -> Step {
        match self {
            Stage::Ready => (Stage::EndingGuest { attempt }, Effect::Done),
            other => (other, Effect::Ignored),
        }
    }

    // -- events from reclogind ----------------------------------------------

    /// The automatic login runs. A login begun in the same moment is refused
    /// by reclogind, so what is under way here is the automatic one.
    pub fn auto_login(self, user: String) -> Step {
        match self {
            Stage::Ready | Stage::Auto { .. } | Stage::Checking { .. } => (
                Stage::Auto {
                    user,
                    messages: Vec::new(),
                },
                Effect::Done,
            ),
            other @ (Stage::Asked { .. }
            | Stage::Starting { .. }
            | Stage::Cancelling { .. }
            | Stage::Returning { .. }
            | Stage::EndingGuest { .. }
            | Stage::GoingDown { .. }) => (other, Effect::Ignored),
        }
    }

    /// PAM asks. Its first question, when it is a secret one, takes the
    /// password typed on the login screen. Any other question is shown as a
    /// field of its own; a password still waiting is overwritten as it is
    /// dropped here, so it can never answer a later question (a new password,
    /// say).
    pub fn prompt(self, from: u64, id: u64, kind: PromptKind, label: String) -> Step {
        match self {
            Stage::Checking {
                attempt,
                guest,
                secret,
                mut talk,
            } if attempt == from => match (secret, kind) {
                (Some(secret), PromptKind::Secret) => (
                    Stage::Checking {
                        attempt,
                        guest,
                        secret: None,
                        talk,
                    },
                    Effect::Answer { id, secret },
                ),
                (Some(_) | None, PromptKind::Visible) | (None, PromptKind::Secret) => {
                    talk.ask(label);
                    (
                        Stage::Asked {
                            attempt,
                            id,
                            kind,
                            talk,
                        },
                        Effect::Question,
                    )
                }
            },
            other => (other, Effect::Ignored),
        }
    }

    /// PAM, or reclogind, says something about the attempt.
    pub fn message(mut self, from: u64, kind: MessageKind, text: String) -> Step {
        if self.attempt() != Some(from) {
            return (self, Effect::Ignored);
        }
        match &mut self {
            Stage::Auto { messages, .. } => messages.push((kind, text)),
            Stage::Checking { talk, .. }
            | Stage::Asked { talk, .. }
            | Stage::Starting { talk, .. } => talk.hear(kind, text),
            // Sent before reclogind saw the cancel: the attempt is ending.
            Stage::Cancelling { .. }
            | Stage::Returning { .. }
            | Stage::EndingGuest { .. }
            | Stage::Ready
            | Stage::GoingDown { .. } => return (self, Effect::Ignored),
        }
        (self, Effect::Done)
    }

    /// PAM accepted the person.
    pub fn accepted(self, from: u64) -> Step {
        if self.attempt() != Some(from) {
            return (self, Effect::Ignored);
        }
        match self {
            Stage::Auto { messages, .. } => (
                Stage::Starting {
                    attempt: AUTOMATIC,
                    talk: Talk {
                        messages,
                        ..Talk::default()
                    },
                },
                Effect::Done,
            ),
            Stage::Checking { attempt, talk, .. } | Stage::Asked { attempt, talk, .. } => {
                (Stage::Starting { attempt, talk }, Effect::Done)
            }
            other @ (Stage::Ready
            | Stage::Starting { .. }
            | Stage::Cancelling { .. }
            | Stage::Returning { .. }
            | Stage::EndingGuest { .. }
            | Stage::GoingDown { .. }) => (other, Effect::Ignored),
        }
    }

    /// The end of attempt `from`. When it is `ok` the screen goes to a
    /// desktop (or the guest's session is gone); else S1 with the reason,
    /// and with what PAM said, which explains it. A cancelled attempt says
    /// nothing. What was typed during an automatic login was not for it and
    /// stays.
    pub fn auth_result(self, from: u64, ok: bool, text: String) -> Step {
        if self.attempt() != Some(from) {
            return (self, Effect::Ignored);
        }
        match self {
            Stage::Auto { .. } | Stage::Checking { .. } | Stage::Asked { .. } if ok => {
                self.accepted(from)
            }
            Stage::Auto { messages, .. } => back(messages, text, false),
            Stage::Checking { talk, .. } | Stage::Asked { talk, .. } => {
                back(talk.messages, text, true)
            }
            other @ (Stage::Starting { .. } | Stage::Cancelling { .. }) if ok => {
                (other, Effect::Done)
            }
            Stage::Starting { talk, attempt } => back(talk.messages, text, attempt != AUTOMATIC),
            Stage::Cancelling { attempt, .. } => {
                back(Vec::new(), String::new(), attempt != AUTOMATIC)
            }
            Stage::Returning { .. } | Stage::EndingGuest { .. } => back(Vec::new(), text, false),
            other @ (Stage::Ready | Stage::GoingDown { .. }) => (other, Effect::Ignored),
        }
    }

    /// The login service accepted a restart or shut down. A login under way
    /// is ended by reclogind; an answer half typed goes.
    pub fn going_down(self, action: PowerAction) -> Step {
        let effect = match &self {
            Stage::Asked { .. } => Effect::Question,
            Stage::Ready
            | Stage::Auto { .. }
            | Stage::Checking { .. }
            | Stage::Starting { .. }
            | Stage::Cancelling { .. }
            | Stage::Returning { .. }
            | Stage::EndingGuest { .. }
            | Stage::GoingDown { .. } => Effect::Done,
        };
        (Stage::GoingDown { action }, effect)
    }

    /// A power action was refused, failed, or did not happen in time.
    pub fn power_refused(self, text: String) -> Step {
        match self {
            Stage::GoingDown { .. } => back(Vec::new(), text, false),
            other => (other, Effect::Ignored),
        }
    }
}

/// What lies over the state (L1 to L3). The keyboard comes back when the
/// question or the menu over it closes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Over {
    Nothing,
    /// L1: "Shut down for everyone?" for this action. reclogind decides when
    /// it is asked, and says who is logged in.
    PowerQuestion {
        action: PowerAction,
        people: Vec<LoggedIn>,
        keyboard: bool,
    },
    /// L2: the session menu, with this entry (index into `State::sessions`)
    /// highlighted.
    SessionMenu {
        at: usize,
        keyboard: bool,
    },
    /// L3: the on-screen keyboard. Drawn while the page has a field.
    Keyboard,
}

impl Over {
    /// Whether the keyboard is open, here or under what is here.
    pub fn keyboard(&self) -> bool {
        match self {
            Over::Nothing => false,
            Over::PowerQuestion { keyboard, .. } | Over::SessionMenu { keyboard, .. } => *keyboard,
            Over::Keyboard => true,
        }
    }

    /// What is there once a question or menu closes.
    pub fn closed(&self) -> Over {
        if self.keyboard() {
            Over::Keyboard
        } else {
            Over::Nothing
        }
    }

    /// What may still lie there in `stage`: a question about power, or the
    /// session menu, does not wait over a state without them.
    pub fn settled(self, stage: &Stage) -> Over {
        let stays = match &self {
            Over::Nothing | Over::Keyboard => true,
            Over::PowerQuestion { .. } => stage.listens(),
            Over::SessionMenu { .. } => stage.can_choose(),
        };
        if stays {
            self
        } else {
            self.closed()
        }
    }
}

/// The guest's account name, as the login service reports its session.
pub(crate) const GUEST: &str = "guest";

/// A person's name for a sentence, as the greeting has it: the first word of
/// the name in the list, else the account name.
pub fn first_name(state: &State, user: &str) -> String {
    state
        .users
        .iter()
        .find(|u| u.name == user)
        .and_then(|u| u.real_name.split_whitespace().next())
        .unwrap_or(if user == GUEST { "the guest" } else { user })
        .to_string()
}
