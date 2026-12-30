//! Keyboard, pointer, touch and the lid switch through libinput, with every
//! device opened by reclogind; keys through libxkbcommon with the system's
//! layout, and two-press characters through its compose table for the
//! system's language (`LC_CTYPE`, which reclogind sets).
//!
//! libinput runs on its path back-end: the greeter lists `/dev/input/event*`
//! (listing needs no rights) and adds each one; libinput's open requests go
//! to reclogind as `OpenDevice`. A device that comes later is taken when its
//! node appears (`Arrivals`). The devices are opened read-only, so the keyboard lights (Caps Lock)
//! are not switched.

use std::cell::RefCell;
use std::collections::HashSet;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use input::event::keyboard::{KeyState, KeyboardEventTrait};
use input::event::pointer::{ButtonState, PointerEvent};
use input::event::switch::{Switch, SwitchState};
use input::event::touch::{TouchEvent, TouchEventPosition, TouchEventSlot};
use input::event::{DeviceEvent, Event, EventTrait, KeyboardEvent, SwitchEvent};
use input::{Libinput, LibinputInterface};
use reclogin::log;
use reclogin::protocol::Layout;
use xkbcommon::xkb;

use crate::link::Link;
use reclogin::ui::form::Key;
use reclogin::ui::osk::Table;

const WHO: &str = "reclogin-greeter";
const BTN_LEFT: u32 = 0x110;
const REPEAT_DELAY: Duration = Duration::from_millis(600);
const REPEAT_INTERVAL: Duration = Duration::from_millis(40);

/// What the person did, in the greeter's terms.
pub enum Happening {
    Key(Key),
    CapsLock(bool),
    /// The pointer moved to a spot (device pixels).
    Pointer(f32, f32),
    /// A click at a spot.
    Press(f32, f32),
    /// The button of a click was let go.
    Release,
    /// One finger on a touch screen: down, moved, up. The spot is in device
    /// pixels of the primary screen; for `Up` it is where the finger was.
    Touch(TouchPhase, f32, f32),
    /// The laptop lid closed (true) or opened.
    Lid(bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchPhase {
    Down,
    Move,
    Up,
}

/// libinput's device opener: asks reclogind.
struct Opener(Rc<RefCell<Link>>);

impl LibinputInterface for Opener {
    fn open_restricted(&mut self, path: &Path, _flags: i32) -> Result<OwnedFd, i32> {
        self.0.borrow_mut().open_device(path)
    }

    fn close_restricted(&mut self, fd: OwnedFd) {
        self.0.borrow_mut().close_device(fd);
    }
}

struct Keyboard {
    context: xkb::Context,
    state: xkb::State,
    caps: bool,
    /// Characters made with two presses (an accent, then a letter). None
    /// when the system has no compose table.
    compose: Option<xkb::compose::State>,
}

impl Keyboard {
    fn new(layout: Option<&Layout>) -> Result<Keyboard> {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        // A layout that does not exist must not take the login screen away.
        let keymap = Keyboard::keymap(&context, layout).or_else(|e| {
            log(WHO, format_args!("{e:#}; using us"));
            Keyboard::keymap(&context, None)
        })?;
        let state = xkb::State::new(&keymap);
        let compose = Keyboard::compose(&context);
        Ok(Keyboard {
            context,
            state,
            caps: false,
            compose,
        })
    }

    fn compose(context: &xkb::Context) -> Option<xkb::compose::State> {
        const FALLBACK: &str = "en_US.UTF-8";
        let table = |locale: &str| {
            xkb::compose::Table::new_from_locale(
                context,
                locale.as_ref(),
                xkb::compose::COMPILE_NO_FLAGS,
            )
        };
        let locale = std::env::var("LC_CTYPE").unwrap_or_default();
        let lower = locale.to_ascii_lowercase();
        let utf8 = lower.contains("utf-8") || lower.contains("utf8");
        let found = table(if utf8 { &locale } else { FALLBACK }).or_else(|()| table(FALLBACK));
        match found {
            Ok(table) => Some(xkb::compose::State::new(
                &table,
                xkb::compose::STATE_NO_FLAGS,
            )),
            Err(()) => {
                log(WHO, "no compose table: accent keys do not combine");
                None
            }
        }
    }

    /// Forget a half-typed two-press character.
    fn reset_compose(&mut self) {
        if let Some(compose) = &mut self.compose {
            compose.reset();
        }
    }

    fn keymap(context: &xkb::Context, layout: Option<&Layout>) -> Result<xkb::Keymap> {
        let (l, v, m, o) = match layout {
            Some(l) => (
                l.xkb_layout.as_str(),
                l.xkb_variant.as_str(),
                l.xkb_model.as_str(),
                l.xkb_options.as_str(),
            ),
            None => ("us", "", "", ""),
        };
        let options = (!o.is_empty()).then(|| o.to_string());
        xkb::Keymap::new_from_names(
            context,
            "evdev",
            m,
            l,
            v,
            options,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .with_context(|| format!("compiling the keyboard layout {l}({v})"))
    }

    /// False, and the old layout stays, when this one cannot be loaded.
    /// Caps Lock stays as it was.
    fn set_layout(&mut self, layout: &Layout) -> bool {
        match Keyboard::keymap(&self.context, Some(layout)) {
            Ok(keymap) => {
                self.state = xkb::State::new(&keymap);
                if self.caps {
                    let lock = 1 << keymap.mod_get_index(xkb::MOD_NAME_CAPS);
                    self.state.update_mask(0, 0, lock, 0, 0, 0);
                }
                self.reset_compose();
                true
            }
            Err(e) => {
                log(WHO, format_args!("{e:#}"));
                false
            }
        }
    }

    /// Update the state for a key; on a press, what the key means.
    fn key(&mut self, code: u32, pressed: bool) -> (Option<Key>, bool) {
        let keycode = xkb::Keycode::new(code + 8);
        let direction = if pressed {
            xkb::KeyDirection::Down
        } else {
            xkb::KeyDirection::Up
        };
        self.state.update_key(keycode, direction);
        if !pressed {
            return (None, false);
        }
        let sym = self.state.key_get_one_sym(keycode).raw();
        let ctrl = self
            .state
            .mod_name_is_active(xkb::MOD_NAME_CTRL, xkb::STATE_MODS_EFFECTIVE);
        if let Some(compose) = self.compose.as_mut().filter(|_| !ctrl) {
            // Modifiers are ignored by the table: Shift between the two
            // presses does not end the sequence.
            if compose.feed(sym.into()) == xkb::compose::FeedResult::Accepted {
                match compose.status() {
                    xkb::compose::Status::Composing => return (None, false),
                    xkb::compose::Status::Composed => {
                        let text = compose.utf8();
                        compose.reset();
                        let key = text.and_then(|t| t.chars().next()).map(Key::Char);
                        return (key, false);
                    }
                    // No such character: both presses are dropped, as in
                    // the desktop.
                    xkb::compose::Status::Cancelled => {
                        compose.reset();
                        return (None, false);
                    }
                    xkb::compose::Status::Nothing => {}
                }
            }
        }
        let key = match sym {
            xkb::keysyms::KEY_Return | xkb::keysyms::KEY_KP_Enter => Some(Key::Enter),
            xkb::keysyms::KEY_Tab => Some(Key::Tab),
            xkb::keysyms::KEY_ISO_Left_Tab => Some(Key::BackTab),
            xkb::keysyms::KEY_BackSpace => Some(Key::Backspace),
            xkb::keysyms::KEY_Escape => Some(Key::Escape),
            xkb::keysyms::KEY_Up => Some(Key::Up),
            xkb::keysyms::KEY_Down => Some(Key::Down),
            xkb::keysyms::KEY_F1 => Some(Key::ToggleFallback),
            s if (xkb::keysyms::KEY_XF86Switch_VT_1..=xkb::keysyms::KEY_XF86Switch_VT_12)
                .contains(&s) =>
            {
                Some(Key::Console(s - xkb::keysyms::KEY_XF86Switch_VT_1 + 1))
            }
            _ if ctrl => None,
            _ => char::from_u32(self.state.key_get_utf32(keycode))
                .filter(|c| *c != '\0' && !c.is_control())
                .map(Key::Char),
        };
        let repeats = key.is_some() && self.state.get_keymap().key_repeats(keycode);
        (key, repeats)
    }

    /// Caps Lock, if it changed.
    fn caps_changed(&mut self) -> Option<bool> {
        let caps = self
            .state
            .mod_name_is_active(xkb::MOD_NAME_CAPS, xkb::STATE_MODS_LOCKED);
        (caps != self.caps).then(|| {
            self.caps = caps;
            caps
        })
    }
}

/// Extract an on-screen keyboard [`Table`] from a compiled `xkb::Keymap`.
pub fn table_from_keymap(keymap: &xkb::Keymap) -> Table {
    use reclogin::ui::osk::{Cell, ROW_LEN, ROW_START};
    let level = |code: u32, level: u32| -> Option<char> {
        let key = xkb::Keycode::new(code + 8);
        if level >= keymap.num_levels_for_key(key, 0) {
            return None;
        }
        let sym = *keymap.key_get_syms_by_level(key, 0, level).first()?;
        let text = xkb::keysym_to_utf8(sym);
        let mut chars = text.chars();
        let c = chars.next()?;
        (chars.next().is_none() && !c.is_control() && c != '\0').then_some(c)
    };
    let (mut third, mut symbols) = (0, 0);
    let rows: [Vec<Cell>; 4] = std::array::from_fn(|r| {
        (0..ROW_LEN[r])
            .map(|i| {
                let code = ROW_START[r] + i as u32;
                let mut cell = Cell {
                    levels: [
                        level(code, 0),
                        level(code, 1),
                        level(code, 2),
                        level(code, 3),
                    ],
                };
                if r == 0 {
                    let digit = char::from_digit((i as u32 + 1) % 10, 10);
                    let is_digit = |c: Option<char>| c.is_some_and(|c| c.is_ascii_digit());
                    if !is_digit(cell.levels[0]) && is_digit(cell.levels[1]) {
                        cell.levels = [
                            cell.levels[1],
                            cell.levels[0],
                            cell.levels[2],
                            cell.levels[3],
                        ];
                    } else if cell.levels[0].is_none() {
                        cell.levels[0] = digit;
                    }
                } else if let Some(c) = cell.levels[2] {
                    third += 1;
                    symbols += usize::from(!c.is_alphabetic());
                }
                cell
            })
            .collect()
    });
    Table::from_cells(rows, symbols >= 14 && symbols * 4 >= third * 3)
}

/// The keys of a layout for the on-screen keyboard, from a keymap compiled
/// here (for `--render-png`, which has no input). The plain US keys when the
/// layout does not compile.
pub fn table_for(layout: Option<&Layout>) -> Table {
    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    match Keyboard::keymap(&context, layout) {
        Ok(keymap) => table_from_keymap(&keymap),
        Err(_) => Table::plain_us(),
    }
}

struct Repeat {
    code: u32,
    key: Key,
    next: Instant,
}

pub struct Input {
    libinput: Libinput,
    keyboard: Keyboard,
    size: (f32, f32),
    pointer: (f32, f32),
    repeat: Option<Repeat>,
    /// The finger being followed (the first one down); others are ignored
    /// until it is lifted.
    touch: Option<(u32, (f32, f32))>,
    /// Counts layout changes, so the on-screen keyboard knows when to read
    /// the keymap again.
    layout_serial: u32,
    /// The nodes in /dev/input already tried, in use or not: the others are
    /// new, such as a Bluetooth keyboard that connected after the start.
    known: HashSet<String>,
    /// None when the kernel gives no word: the look every few seconds is left.
    arrivals: Option<Arrivals>,
}

/// The kernel's word that a node came to /dev/input. A Bluetooth keyboard
/// connects when a key is pressed, so the person is typing by then: waiting
/// for the next look at the folder would lose what they type.
struct Arrivals(OwnedFd);

impl Arrivals {
    fn new() -> std::io::Result<Arrivals> {
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let events = libc::IN_CREATE | libc::IN_MOVED_TO;
        let folder = c"/dev/input";
        if unsafe { libc::inotify_add_watch(fd.as_raw_fd(), folder.as_ptr(), events) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Arrivals(fd))
    }

    /// Take every waiting word; which node it was is not read, `add_new`
    /// looks for itself.
    fn drain(&self) {
        let mut words = [0u8; 4096];
        while unsafe { libc::read(self.0.as_raw_fd(), words.as_mut_ptr().cast(), words.len()) } > 0
        {
        }
    }
}

/// The event nodes in /dev/input, sorted.
fn event_nodes() -> Result<Vec<String>> {
    let mut paths: Vec<String> = std::fs::read_dir("/dev/input")
        .context("listing /dev/input")?
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| name.starts_with("event"))
        .map(|name| format!("/dev/input/{name}"))
        .collect();
    paths.sort();
    Ok(paths)
}

impl Input {
    pub fn new(
        link: Rc<RefCell<Link>>,
        layout: Option<&Layout>,
        size: (u32, u32),
    ) -> Result<Input> {
        let keyboard = Keyboard::new(layout)?;
        let mut libinput = Libinput::new_from_path(Opener(link));
        // Before the first look, so that nothing comes in between unseen.
        let arrivals = Arrivals::new()
            .inspect_err(|e| log(WHO, format_args!("watching /dev/input: {e}")))
            .ok();
        let paths = event_nodes()?;
        let mut added = 0;
        for path in &paths {
            if libinput.path_add_device(path).is_some() {
                added += 1;
            }
        }
        log(
            WHO,
            format_args!("{added} of {} input devices in use", paths.len()),
        );
        let size = (size.0 as f32, size.1 as f32);
        Ok(Input {
            libinput,
            keyboard,
            size,
            pointer: (size.0 / 2.0, size.1 / 2.0),
            repeat: None,
            touch: None,
            layout_serial: 0,
            known: paths.into_iter().collect(),
            arrivals,
        })
    }

    /// Take the input devices that came since the last look: a Bluetooth
    /// keyboard connects seconds after the greeter started, a USB one may be
    /// plugged in at any time. A node that went is forgotten, so that one that
    /// comes back under its name is taken again.
    pub fn add_new(&mut self) {
        if let Some(arrivals) = &self.arrivals {
            arrivals.drain();
        }
        let Ok(paths) = event_nodes() else {
            return;
        };
        self.known.retain(|known| paths.contains(known));
        let mut added = 0;
        for path in paths {
            if self.known.contains(&path) {
                continue;
            }
            if self.libinput.path_add_device(&path).is_some() {
                added += 1;
            }
            self.known.insert(path);
        }
        if added > 0 {
            log(WHO, format_args!("{added} more input devices in use"));
        }
    }

    /// The primary screen changed size: the pointer stays inside it, and
    /// absolute devices map onto it.
    pub fn set_size(&mut self, size: (u32, u32)) {
        self.size = (size.0 as f32, size.1 as f32);
        self.pointer.0 = self.pointer.0.clamp(0.0, self.size.0 - 1.0);
        self.pointer.1 = self.pointer.1.clamp(0.0, self.size.1 - 1.0);
    }

    /// Forget a held key's repeat (the key woke the screen and is not typed).
    pub fn cancel_repeat(&mut self) {
        self.repeat = None;
    }

    /// Changes whenever the keyboard layout does.
    pub fn layout_serial(&self) -> u32 {
        self.layout_serial
    }

    /// What the keys of the current layout give, for the on-screen keyboard.
    pub fn key_table(&self) -> Table {
        table_from_keymap(&self.keyboard.state.get_keymap())
    }

    pub fn fd(&self) -> RawFd {
        self.libinput.as_raw_fd()
    }

    /// Readable when a node came to /dev/input: time for `add_new`. -1, which
    /// poll passes over, when there is no such word.
    pub fn arrivals_fd(&self) -> RawFd {
        self.arrivals.as_ref().map_or(-1, |a| a.0.as_raw_fd())
    }

    /// False, and the old layout stays, when this one cannot be loaded.
    pub fn set_layout(&mut self, layout: &Layout) -> bool {
        let set = self.keyboard.set_layout(layout);
        self.layout_serial = self.layout_serial.wrapping_add(1);
        set
    }

    /// The display left: let go of every device (reclogind has revoked them).
    pub fn suspend(&mut self) {
        self.libinput.suspend();
        // What libinput says about this is taken in now: the keys still held
        // (Ctrl+Alt of a console switch) are released in the keyboard state,
        // and the devices are no longer `known`, so `add_new` takes those
        // that `resume` could not bring back.
        let _ = self.read();
        self.keyboard.reset_compose();
        self.repeat = None;
        self.touch = None;
    }

    /// The display is back: open the devices again. libinput says again that
    /// the lid is closed, if it is.
    pub fn resume(&mut self) {
        if self.libinput.resume().is_err() {
            log(WHO, "reopening the input devices failed");
        }
    }

    /// When the held key repeats next.
    pub fn repeat_due(&self) -> Option<Instant> {
        self.repeat.as_ref().map(|r| r.next)
    }

    /// The held key's repeat, if it is due.
    pub fn repeat_now(&mut self, now: Instant) -> Option<Happening> {
        let repeat = self.repeat.as_mut()?;
        if now < repeat.next {
            return None;
        }
        repeat.next = now + REPEAT_INTERVAL;
        Some(Happening::Key(repeat.key))
    }

    /// Read what libinput has.
    pub fn read(&mut self) -> Vec<Happening> {
        let mut out = Vec::new();
        if let Err(e) = self.libinput.dispatch() {
            log(WHO, format_args!("reading input: {e}"));
            return out;
        }
        let events: Vec<Event> = self.libinput.by_ref().collect();
        for event in events {
            match event {
                Event::Device(DeviceEvent::Removed(removed)) => {
                    let node = format!("/dev/input/{}", removed.device().sysname());
                    self.known.remove(&node);
                }
                Event::Keyboard(KeyboardEvent::Key(key)) => {
                    let code = key.key();
                    let pressed = key.key_state() == KeyState::Pressed;
                    let (meaning, repeats) = self.keyboard.key(code, pressed);
                    if let Some(caps) = self.keyboard.caps_changed() {
                        out.push(Happening::CapsLock(caps));
                    }
                    if pressed {
                        if let Some(meaning) = meaning {
                            out.push(Happening::Key(meaning));
                            self.repeat = repeats.then(|| Repeat {
                                code,
                                key: meaning,
                                next: Instant::now() + REPEAT_DELAY,
                            });
                        }
                    } else if self.repeat.as_ref().is_some_and(|r| r.code == code) {
                        self.repeat = None;
                    }
                }
                Event::Pointer(PointerEvent::Motion(motion)) => {
                    self.pointer.0 =
                        (self.pointer.0 + motion.dx() as f32).clamp(0.0, self.size.0 - 1.0);
                    self.pointer.1 =
                        (self.pointer.1 + motion.dy() as f32).clamp(0.0, self.size.1 - 1.0);
                    out.push(Happening::Pointer(self.pointer.0, self.pointer.1));
                }
                Event::Pointer(PointerEvent::MotionAbsolute(motion)) => {
                    self.pointer.0 = motion.absolute_x_transformed(self.size.0 as u32) as f32;
                    self.pointer.1 = motion.absolute_y_transformed(self.size.1 as u32) as f32;
                    out.push(Happening::Pointer(self.pointer.0, self.pointer.1));
                }
                Event::Pointer(PointerEvent::Button(button)) => {
                    if button.button() == BTN_LEFT {
                        out.push(match button.button_state() {
                            ButtonState::Pressed => {
                                Happening::Press(self.pointer.0, self.pointer.1)
                            }
                            ButtonState::Released => Happening::Release,
                        });
                    }
                }
                Event::Touch(TouchEvent::Down(down)) => {
                    if self.touch.is_none() {
                        let x = down.x_transformed(self.size.0 as u32) as f32;
                        let y = down.y_transformed(self.size.1 as u32) as f32;
                        self.touch = Some((down.slot().unwrap_or(0), (x, y)));
                        self.pointer = (x, y);
                        out.push(Happening::Touch(TouchPhase::Down, x, y));
                    }
                }
                Event::Touch(TouchEvent::Motion(motion)) => {
                    if let Some((slot, at)) = &mut self.touch {
                        if motion.slot().unwrap_or(0) == *slot {
                            let x = motion.x_transformed(self.size.0 as u32) as f32;
                            let y = motion.y_transformed(self.size.1 as u32) as f32;
                            *at = (x, y);
                            self.pointer = (x, y);
                            out.push(Happening::Touch(TouchPhase::Move, x, y));
                        }
                    }
                }
                Event::Touch(TouchEvent::Up(up)) => {
                    if let Some((slot, (x, y))) = self.touch {
                        if up.slot().unwrap_or(0) == slot {
                            self.touch = None;
                            out.push(Happening::Touch(TouchPhase::Up, x, y));
                        }
                    }
                }
                Event::Touch(TouchEvent::Cancel(_)) => {
                    // Every finger is off: what was under the finger is not pressed.
                    if let Some((_, (x, y))) = self.touch.take() {
                        out.push(Happening::Touch(TouchPhase::Up, x, y));
                    }
                }
                Event::Switch(SwitchEvent::Toggle(toggle))
                    if toggle.switch() == Some(Switch::Lid) =>
                {
                    out.push(Happening::Lid(toggle.switch_state() == SwitchState::On));
                }
                _ => {}
            }
        }
        out
    }
}
