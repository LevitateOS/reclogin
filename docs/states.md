# The states of the login screen

Three small state machines, each with one state at a time: what the person sees, how far the login is, and who has
the computer's screen. For every state: when it is there, what it says, what the person can do, and what may follow.

This is the plan. The code does not have these states yet; the last part says what is different today.

## Rules

1. **One value each.** The login screen program (`reclogin-greeter`) holds the first machine, `reclogind` the other
   two. A thing that is only true in one state is kept inside that state, so it cannot be left over in another: the
   id of PAM's question lives in "asked", the moment a login was told to end lives in "ending".
2. **Every state is handled.** A state without a row does not compile: no "all the others" branch over a state.
3. **Every change is in a table below.** A message that has no row for the state it arrives in changes nothing, and
   the log says so.
4. **Waiting is always said.** In no state does the screen look ready while keys do nothing.
5. **Every way back says why**, unless the person did it themselves.
6. **reclogind decides, the screen draws.** The screen never concludes from silence that something was accepted.
7. **No new refusals, settings or automatic actions.** What is allowed today stays allowed.
8. **What keeps other people out stays as it is**: a password goes to PAM's first secret question only, a secret is
   overwritten once it is sent, a new login screen cannot answer an old one's questions, and a program is only
   killed while its number is certainly still its own.

## 1. What the person sees

### The states

| | State | When | It says | Main button | Also possible |
|---|---|---|---|---|---|
| S1 | `ready` | nothing is under way | the page of who is chosen (below), and the last error if there is one | as on that page | everything on the page, power |
| S2 | `auto` | the automatic login runs | Logging in Anna automatically, above the page of who is chosen | as on that page, but it waits | Cancel, everything on the page, power |
| S3 | `checking` | the login was sent, or an answer was, and PAM has not decided | Checking the password… | none | Cancel |
| S4 | `asked` | PAM waits for an answer | "One more question", or "Choose a new password" once the old one was accepted; PAM's own words | LOG IN, or CHANGE AND LOG IN | Cancel, power |
| S5 | `starting` | PAM accepted the person; the desktop is being prepared | Starting the desktop… | none | Cancel |
| S6 | `cancelling` | Cancel was pressed; the login is being ended | Cancelling… | none | |
| S7 | `returning` | a running session is being brought to the front | Going back to Anna's desktop… | none | |
| S8 | `ending_guest` | the guest session is being ended | Ending the guest session… | none | |
| S9 | `going_down` | the system accepted the restart or shut down | Restarting… or Shutting down… | none | |

- For the guest, S3 says "Preparing the guest session…". No password is checked there.
- In S3 the words come at once. Everything typed so far is gone from the field, because it was sent.
- Switching to another console with Ctrl+Alt+F1 to F12 works in every state, and so do the keyboard layout and F1
  (the built-in screen).
- Sleep has no state: the computer sleeps, and afterwards the screen is as it was.

### The pages of S1

| Who is chosen | Page | Main button | Typing goes to |
|---|---|---|---|
| a user who is not logged in | `login` | LOG IN | the password |
| a user with a running session | `return` | RETURN TO ANNA'S DESKTOP | nowhere |
| Guest, none running | `guest` | START GUEST SESSION | nowhere |
| Guest, one running | `guest_running` | RETURN TO THE GUEST SESSION | nowhere; "End the guest session" is there |
| "Other user…" | `other` | LOG IN | the user name, then the password |
| no account is listed | `no_users` | LOG IN | the user name, then the password |

The page is worked out from who is chosen and who is logged in. It is not kept, so it cannot be out of date.

### What can lie over a state

At most one of these at a time. Opening one closes the other; a change to a state that cannot have it closes it.

| | Over it | Only in | Keys go to | Closes with |
|---|---|---|---|---|
| L1 | `power_question`: "Restart while Anna is logged in?" | S1, S2, S4 | the question; the focus starts on Cancel | CANCEL, Escape, "RESTART ANYWAY", leaving the screen |
| L2 | `session_menu`: the installed desktops | S1, S2 | the menu | a choice, Escape, a click beside it |
| L3 | `keyboard`: the on-screen keyboard | S1 and S2 with a field, S4 | the field, through the keyboard | its own button |

L3 comes back after L1 or L2 has closed, when it was open before. In S3 it stays drawn, without working keys,
so the screen does not jump when a password is wrong.

### What stands beside a state

These change no state: who is chosen, the desktop to start, the keyboard layout, Caps Lock, who is logged in,
which root is running, whether the monitor sleeps, and the last error. The error goes when the person sends
something, chooses someone else or opens the power question.

### What follows

| From | What happens | To |
|---|---|---|
| S1 | LOG IN, START GUEST SESSION | S3 |
| S1 | LOG IN with an empty field | S1, "Type your password first." or "Type a user name first." |
| S1 | RETURN TO… | S7 |
| S1 | End the guest session | S8 |
| S1 | reclogind starts the automatic login | S2 |
| S1, S2, S4 | Restart or Shut down, nobody logged in | the same state until the system answers, then S9 |
| S1, S2, S4 | Restart or Shut down, someone is logged in | the same state, with L1 over it |
| S2, S3 | PAM accepted the person | S5 |
| S2 | it failed | S1, "Automatic login did not work." and why. **What was typed stays** |
| S3 | PAM asks something | S4 |
| S3 | PAM refused | S1, PAM's words or "Authentication failed."; name and desktop stay, the password is gone |
| S4 | an answer is sent | S3 |
| S2 to S5 | Cancel | S6 |
| S5 | the desktop's console takes over | the screen goes to the session (part 3) |
| S5 | the desktop cannot start | S1, "The session could not be started." |
| S6 | the login has really ended | S1, nothing said |
| S7 | the session is in front | the screen goes to the session |
| S7 | it is not | S1, "The session did not come to the front." or the system's reason |
| S8 | the guest has gone | S1, page `guest` |
| S8 | it could not be ended | S1, why |
| S9 | nothing happened for 90 seconds | S1, "The system did not restart." |
| any | the person goes to another console | the same state. A half-typed password is overwritten and the screen says so; L1 closes |
| any | this program is replaced after a crash | S1, "The login screen had to start again." An automatic login goes on, in S2 |

In S2 the page of S1 is drawn as usual and typing works, so nobody has to wait for an automatic login that fails.
Only LOG IN has to wait: it does nothing until S2 has ended, and the words above say what is going on.

## 2. How far the login is

`reclogind` has at most one login at a time. A login has a separate program, the session worker, which talks to PAM
and holds the session open.

| | State | When | Kept in it | At most |
|---|---|---|---|---|
| A0 | `none` | no login, and nothing left of the last one | the end of the short pause after a failure | |
| A1 | `asking` | PAM checks the person | the open question's id, if there is one | no limit; PAM decides |
| A2 | `opening` | accepted; console, PAM session and X server are being prepared | | no limit; the X server has 30 seconds |
| A3 | `showing` | the login screen has let go; the desktop's console is coming to the front | by when | 5 seconds |
| A4 | `running` | the desktop runs | its process | |
| A5 | `closing` | the desktop has ended, or the worker said it failed; it is tidying up | since when | 60 seconds |
| A6 | `ending` | the worker was asked to stop | why, since when, what it had already opened | 15 seconds |
| A7 | `killed` | it did not stop and was killed | the same | |
| A8 | `left_behind` | the worker has gone, and its desktop is still running | the desktop's processes, since when | 10 seconds, then killed |

- **Why a login is ended** is one of: the person cancelled, the login screen was replaced, the worker said something
  impossible, the console was not shown, tidying up took too long.
- **Steps that may not be cut short** (the guest's cleanup, opening and closing the PAM session) hold back A7, for at
  most two minutes. After such a step the 15 seconds begin again.
- **The answer to the login screen** follows from the state: owed in A1 and A2, and in A6 or A7 when they came from
  there. It is given exactly once, on leaving those. An answer names the login it is for, so an old one can never be
  taken for a new one's.
- Beside the state: who, which desktop, which console, a guest or not, typed or automatic. They never change during
  a login.

| From | What happens | To | The person is told |
|---|---|---|---|
| A0 | log in, guest or automatic | A1 | |
| A0 | the same, within a second after a failure | A0 | Try again in a moment. |
| A1 | PAM asks, the person answers | A1 | the question |
| A1 | PAM accepts | A2 | "Starting the desktop…" (S5) |
| A1, A2 | the worker says it failed | A5 | why |
| A1, A2 | Cancel | A6 | "Cancelling…" (S6) |
| A1, A2 | the login screen was replaced | A6; an automatic login goes on | The login screen had to start again. |
| A2 | ready | A3 | the screen goes |
| A3 | the console is shown and the desktop started | A4 | |
| A3 | the console is not shown in time | A6 | The desktop's screen could not be shown. |
| A3 | the desktop cannot be started | A5 | The session could not be started. |
| A4 | the desktop ends | A5 | nothing after a normal logout; see below |
| A5 | the worker exits | A0 | |
| A5 | it takes too long | A6, and killed as soon as that is allowed | |
| A6 | the worker exits | A0 | nothing after Cancel, else why |
| A6 | it does not | A7 | |
| A7 | it is gone | A0, or A8 when its desktop still runs | |
| A1, A2 | the worker is gone without a word | A0; its console is given back | The login could not be completed. |
| A3, A4 | the worker is gone without a word | A8, or A0 when nothing runs any more | The desktop was ended, because the program behind it stopped. |
| A8 | the desktop has ended | A0 | |
| any but A0 | someone tries to log in | the same state | Try again in a moment. |

**When the desktop ends right after it started.** When it stops within 10 seconds with an error, the login screen
says: "The desktop stopped right after it started." A normal logout says nothing, however short the session was.

**When reclogind itself stops.** A4 goes on without it. A1 to A3 and A5 to A7 are ended and waited for, and A8 is
killed at once.

## 3. Who has the screen

| | State | When | Login screen program |
|---|---|---|---|
| H1 | `login` | the login screen's console is in front | drawing |
| H2 | `session` | a desktop from here is starting or running | none; it was let go |
| H3 | `elsewhere` | another console is in front: another person's session, or a text login | runs, paused |
| H4 | `handing_over` | a running session was asked to the front | runs, paused |
| H5 | `coming_back` | a session ended, and the login screen's console was asked for | runs, waits for the screen |
| H6 | `no_monitor` | no monitor is connected; text logins and SSH go on | runs, waits for the screen |
| H7 | `gave_up` | the login screen failed three times within three minutes | none; console 1 says "The login screen stopped" and why |

Beside it stands how the login screen program is: `none`, `starting` (at most a minute), `ready`, or `waiting` for
the screen. One that stops, hangs for ten seconds or is not ready in time is replaced and counted for H7. One that
was asked to go is not counted, and a missing monitor is not a failure.

| From | What happens | To |
|---|---|---|
| start | the login screen's console can be taken | H1 |
| start | someone's session is already in front | H3 |
| start | no monitor | H6 |
| H1, H3 | the login reaches A3 | H2; the desktop comes to the front, also for a person who went to another console meanwhile |
| H1 | the person goes to another console | H3 |
| H1 | the system accepted "return to" | H4 |
| H1, H3 | the monitor is gone when a login screen has to start | H6 |
| H2 | the session is over, and its console or no session is in front | H5, or H1 at once when the console is already there |
| H2 | the session is over, and the person had gone to another session | H3; nobody is pulled away |
| H2 | the session is over, and there is no monitor | H6 |
| H2 | someone goes to the login screen's console while the desktop starts or runs | H2; the desktop's console is shown again |
| H2 | the same, while the session is closing (A5 to A8) | H1, with a new login screen |
| H3 | the login screen's console is shown | H1 |
| H3 | the session in front ends, and nothing took its place | H5 |
| H4 | the session is in front | H3 |
| H4 | it is not after 5 seconds, or the system refused | H1, "The session did not come to the front." |
| H5 | the console is shown | H1 |
| H5 | it is not; asked again for 10 seconds | H3 |
| H6 | a monitor is connected (looked for every 2 seconds) | H1, or H3 when someone's session is in front |
| H1, H3, H5, H6 | the third failure within three minutes | H7 |

An automatic login that found no monitor at the start runs once H6 is over.

## Which pairs can exist

| | H1 login | H2 session | H3 elsewhere | H4 handing over | H5 coming back | H6 no monitor |
|---|---|---|---|---|---|---|
| A0 none | S1, S7, S8, S9 | no | yes | S7 | S1 | S1 |
| A1 asking, A2 opening | S2 to S5 | no | S2 to S5; it goes on | no | no | only until it is ended, when the monitor was unplugged |
| A3 showing, A4 running | no | yes | no | no | no | no |
| A5 to A8 | S1 or S6; a new login has to wait a moment | yes | S1 or S6 | no | no | S1 or S6 |

"no" means the code cannot make that pair. A4 with someone on another console is still H2: the desktop runs, and
no login screen does.

## Pages made by an AI

A page of its own gets the same names on its root element:

- `data-state`: `ready`, `auto`, `checking`, `asked`, `starting`, `cancelling`, `returning`, `ending-guest`, `going-down`
- `data-screen`, `data-busy`, `data-error` and the others stay as they are, so a page made before this keeps working.

The words of S2, S3 and S5 to S9 are drawn by reclogin itself in every page, as PAM's questions are. A page can
give them its colours, and cannot hide them. `reclogin-page` previews every state, and its check covers them.

## What is different today

What a person notices:

1. **S3 and S5 look like S1.** After Enter the built-in screen says nothing and ignores keys until PAM has decided.
2. **S5 does not exist.** The screen is not told that the person was accepted, so preparing a desktop looks like a
   slow password.
3. **S2 does not exist.** An automatic login is not shown, and when it fails, a half-typed password is erased.
4. **A desktop that stops right after it started says nothing.** Only one that never ran does. The same holds when the
   program behind a desktop stops.
5. **S9 does not exist.** After Restart or Shut down the screen looks as before until the computer goes, or for 90
   seconds.
6. **S7 and S8 look like S1** as well.
7. **A replaced login screen says nothing** about the login that was lost.

What only the code notices:

8. The first machine is spread over about eight values (`busy`, `cancelling`, `returning`, `question`, `menu`,
   `asking`, `asked`, `changing`), and two places work out the same order of screens (`ui/screens/mod.rs` and
   `page/render.rs`).
9. The second has five named steps and ten values beside them, such as `cancelled`, `answered`, `owe_answer` and
   `killed`.
10. The third has no name. It is worked out from `shown`, `waiting`, `greeter_away`, `handshake_pending`,
    `returning` and `foreground`, in five files.
11. An answer does not say which login it is for. The order of the messages keeps them apart.

## To decide

- **Cancel during an automatic login (S2).** `reclogind` can already do it; the screen has no button for it. The
  table has the button.
- **The 10 seconds** within which a desktop that stops is said to have stopped "right after it started".
