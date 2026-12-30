//! The screens: mode setting on the display reclogind handed over, two
//! kernel buffers per screen drawn into in turn, and the pointer.
//!
//! Every connected screen gets a mode and buffers. One of them is the
//! primary: the first built-in panel (eDP, LVDS, DSI) if there is one, else
//! the first connected screen in the kernel's order. While the lid is closed
//! ([`Screen::set_lid`]) it is the first screen that is not built in, if one
//! is connected. It shows the login and gets the pointer. The others show a picture drawn once ([`Screen::show_other`]).
//!
//! The kernel reports a plugged or removed screen by a uevent on a netlink
//! socket, which the greeter cannot open (its lock-down refuses every new
//! socket), and not on the display handle (that carries only page-flip
//! events). So [`Screen::rescan`] asks the kernel for the connectors again
//! every few seconds, without probing the hardware: the kernel's own hotplug
//! handling keeps whether each one is connected. It does not keep the list of
//! modes while we are the display's master, so a connector is probed when
//! something about it is new: it has no screen of ours yet, its screen had
//! gone, or its EDID (the monitor's description of itself) changed. Such a
//! screen gets its mode and buffers anew. A connector that could not be used
//! is left alone until it was unplugged or its EDID changed.
//!
//! A screen is connected when its connector says so; one that is connected
//! and takes no mode is a failure ([`Screen::rescan`] returns an error). No
//! connected screen at all is not: at the start it is [`NoScreen`], and later
//! the screens are kept, marked lost, until one is back or `watch.rs` ends
//! the greeter so that reclogind waits for one.
//!
//! Power: the connector's `DPMS` property (the legacy property every driver
//! keeps, atomic ones too) is set to Off and back to On. A connector without
//! it has its pipeline switched off instead and the mode is set again on
//! waking.

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use drm::buffer::{Buffer, DrmFourcc};
use drm::control::{
    connector, crtc, dumbbuffer::DumbBuffer, framebuffer, property, Device as ControlDevice, Event,
    Mode, ModeTypeFlags, PageFlipFlags,
};
use drm::Device;
use reclogin::log;
use reclogin::ui::paint::zoom;
use tiny_skia::Pixmap;

const WHO: &str = "reclogin-greeter";
const CURSOR_SIZE: u32 = 64;
/// `DRM_MODE_DPMS_ON` and `DRM_MODE_DPMS_OFF`.
const DPMS_ON: u64 = 0;
const DPMS_OFF: u64 = 3;

/// No connector has a screen: the exit status says so
/// (`GREETER_EXIT_NO_SCREEN`), and reclogind waits for one.
#[derive(Debug)]
pub struct NoScreen;

impl std::fmt::Display for NoScreen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no connected screen")
    }
}

impl std::error::Error for NoScreen {}

pub struct Card(File);

impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl Device for Card {}
impl ControlDevice for Card {}

struct Target {
    buffer: DumbBuffer,
    framebuffer: framebuffer::Handle,
}

/// What a secondary screen shows: the brand's name, the size it was drawn
/// at, and the active Agent Page fingerprint (`""` for the built-in fallback).
pub type Drawn = (String, u32, u32, String);

struct Output {
    connector: connector::Handle,
    interface: connector::Interface,
    /// Position among the kernel's connectors (the order the primary is
    /// chosen in).
    order: usize,
    crtc: crtc::Handle,
    mode: Mode,
    targets: [Target; 2],
    /// The buffer on the screen.
    front: usize,
    /// A page flip is queued and not done.
    flipping: bool,
    /// The mode has been set since the last pause or power-off.
    shown: bool,
    /// The pointer as a hardware cursor, when the driver has one.
    cursor: Option<DumbBuffer>,
    cursor_tried: bool,
    /// The connector's `DPMS` property.
    dpms: Option<property::Handle>,
    /// What the buffer on the screen holds while this is not the primary.
    drawn: Option<Drawn>,
    /// The monitor this was set up for.
    edid: Edid,
    /// No screen at all was connected at a scan since this was set up: it is
    /// set up anew when its connector has a screen again.
    lost: bool,
}

/// A connector's `EDID` property: the blob's id and its bytes.
struct Edid {
    blob: u64,
    bytes: Option<Vec<u8>>,
}

impl Edid {
    fn read(card: &Card, connector: connector::Handle) -> Edid {
        let blob = find_property(card, connector, b"EDID").map_or(0, |(_, value)| value);
        Edid {
            blob,
            bytes: (blob != 0)
                .then(|| card.get_property_blob(blob).ok())
                .flatten(),
        }
    }

    /// Whether another monitor's description is there now. The kernel makes a
    /// new blob at every probe, so a new id with the same bytes is not one.
    fn changed(&mut self, card: &Card, connector: connector::Handle) -> bool {
        match find_property(card, connector, b"EDID") {
            Some((_, blob)) if blob != self.blob => {}
            _ => return false,
        }
        let now = Edid::read(card, connector);
        if now.bytes != self.bytes {
            return true;
        }
        self.blob = now.blob;
        false
    }
}

impl Output {
    fn internal(&self) -> bool {
        is_internal(self.interface)
    }

    fn size(&self) -> (u32, u32) {
        let (w, h) = self.mode.size();
        (u32::from(w), u32::from(h))
    }
}

fn is_internal(interface: connector::Interface) -> bool {
    matches!(
        interface,
        connector::Interface::EmbeddedDisplayPort
            | connector::Interface::LVDS
            | connector::Interface::DSI
    )
}

/// What a [`Screen::rescan`] changed.
#[derive(Default, Clone, Copy)]
pub struct Changes {
    /// Another screen is the primary now (or the first one appeared): the
    /// frame has another size and the pointer another box.
    pub primary: bool,
    /// A secondary screen came or went (or the primary changed).
    pub others: bool,
    /// A screen was brought up.
    pub appeared: bool,
    /// No screen is connected at all, since this moment.
    pub gone: Option<Instant>,
}

pub struct Screen {
    card: Card,
    outputs: Vec<Output>,
    primary: usize,
    /// The screens are switched off (idle).
    asleep: bool,
    /// The laptop lid is closed, as last heard.
    lid_closed: bool,
    /// Connected connectors that could not be used.
    failed: Vec<(connector::Handle, Edid)>,
    /// Since when no screen is connected.
    gone_since: Option<Instant>,
}

impl Screen {
    pub fn new(fd: OwnedFd) -> Result<Screen> {
        let mut screen = Screen {
            card: Card(File::from(fd)),
            outputs: Vec::new(),
            primary: 0,
            asleep: false,
            lid_closed: false,
            failed: Vec::new(),
            gone_since: None,
        };
        // Probed: the kernel may not know yet, or no longer, what is plugged in.
        if screen.rescan(true)?.gone.is_some() {
            return Err(NoScreen.into());
        }
        Ok(screen)
    }

    /// The lid closed or opened; the next [`Screen::rescan`] chooses the
    /// primary by it.
    pub fn set_lid(&mut self, closed: bool) {
        self.lid_closed = closed;
    }

    /// Whether no connected screen could be used (after a failed scan).
    pub fn unusable(&self) -> bool {
        self.outputs.is_empty()
    }

    /// Look at the connectors again: bring up screens that appeared, let go
    /// of those that went, and choose the primary again. `force` probes every
    /// connector (at start); later scans probe only where something is new.
    /// When no screen is connected any more the last ones are kept (there
    /// is nothing to move the login to). An error with [`Screen::unusable`]
    /// means a screen is connected and none could be set up.
    pub fn rescan(&mut self, force: bool) -> Result<Changes> {
        let resources = self
            .card
            .resource_handles()
            .context("reading the display's resources")?;
        let mut connected = false;
        // The connectors whose screens stay as they are, and those to bring up.
        let mut staying = Vec::new();
        let mut fresh = Vec::new();
        for (order, handle) in resources.connectors().iter().enumerate() {
            let handle = *handle;
            let Ok(mut info) = self.card.get_connector(handle, force) else {
                continue;
            };
            if info.state() != connector::State::Connected {
                self.failed.retain(|(c, _)| *c != handle);
                continue;
            }
            if let Some(o) = self.outputs.iter_mut().find(|o| o.connector == handle) {
                if !o.lost && !o.edid.changed(&self.card, handle) {
                    connected = true;
                    staying.push(handle);
                    continue;
                }
            } else if let Some(i) = self.failed.iter().position(|(c, _)| *c == handle) {
                if !self.failed[i].1.changed(&self.card, handle) {
                    connected = true;
                    continue;
                }
                self.failed.remove(i);
            }
            if !force {
                match self.card.get_connector(handle, true) {
                    Ok(probed) if probed.state() == connector::State::Connected => info = probed,
                    _ => continue,
                }
            }
            connected = true;
            fresh.push((order, info));
        }
        if !connected {
            for o in &mut self.outputs {
                o.lost = true;
            }
            return Ok(Changes {
                gone: Some(*self.gone_since.get_or_insert_with(Instant::now)),
                ..Changes::default()
            });
        }
        self.gone_since = None;
        let before: Vec<connector::Handle> = self.outputs.iter().map(|o| o.connector).collect();
        let old_primary = self.outputs.get(self.primary).map(|o| o.connector);

        // Let go of what is gone, and of what is set up anew.
        let mut kept = Vec::new();
        for output in std::mem::take(&mut self.outputs) {
            if staying.contains(&output.connector) {
                kept.push(output);
            } else {
                if !fresh.iter().any(|(_, i)| i.handle() == output.connector) {
                    log(WHO, format_args!("screen {:?} removed", output.interface));
                }
                self.release(output);
            }
        }
        self.outputs = kept;

        // Bring up what is new.
        let mut brought_up = Vec::new();
        for (order, info) in &fresh {
            match self.bring_up(&resources, info, *order) {
                Ok(output) => {
                    brought_up.push(output.connector);
                    self.outputs.push(output);
                }
                Err(e) => {
                    log(
                        WHO,
                        format_args!("screen {:?} not used: {e:#}", info.interface()),
                    );
                    self.failed
                        .push((info.handle(), Edid::read(&self.card, info.handle())));
                }
            }
        }
        if self.outputs.is_empty() {
            bail!("no connected screen could be used");
        }
        self.outputs.sort_by_key(|o| o.order);

        // The primary: the first built-in panel (with the lid closed, the
        // first screen that is not one), else the first in order.
        let primary = self
            .outputs
            .iter()
            .position(|o| o.internal() != self.lid_closed)
            .unwrap_or(0);
        let new_primary = self.outputs[primary].connector;
        // Set up anew on the same connector it may have another size.
        let primary_changed = old_primary != Some(new_primary) || brought_up.contains(&new_primary);
        if primary_changed {
            // The old primary (if it is still here) no longer shows the
            // pointer; the new one starts clean.
            if let Some(old) = old_primary {
                let card = &self.card;
                if let Some(o) = self.outputs.iter_mut().find(|o| o.connector == old) {
                    hide_cursor(card, o);
                    o.drawn = None;
                    o.shown = false;
                }
            }
            let o = &mut self.outputs[primary];
            o.cursor_tried = false;
            o.flipping = false;
            log(
                WHO,
                format_args!(
                    "the login is on screen {:?} ({}x{})",
                    o.interface,
                    o.size().0,
                    o.size().1
                ),
            );
        }
        self.primary = primary;
        let after: Vec<connector::Handle> = self.outputs.iter().map(|o| o.connector).collect();
        let mut sorted_before = before;
        let mut sorted_after = after;
        sorted_before.sort_by_key(|h| u32::from(*h));
        sorted_after.sort_by_key(|h| u32::from(*h));
        let appeared = !brought_up.is_empty();
        Ok(Changes {
            primary: primary_changed,
            others: primary_changed || appeared || sorted_before != sorted_after,
            appeared,
            gone: None,
        })
    }

    /// Give back a screen's buffers and pipeline.
    fn release(&mut self, mut output: Output) {
        // The kernel keeps the pipeline bound to an unplugged connector
        // until it is told otherwise.
        let _ = self.card.set_crtc(output.crtc, None, (0, 0), &[], None);
        hide_cursor(&self.card, &mut output);
        if let Some(cursor) = output.cursor.take() {
            let _ = self.card.destroy_dumb_buffer(cursor);
        }
        for target in output.targets {
            let _ = self.card.destroy_framebuffer(target.framebuffer);
            let _ = self.card.destroy_dumb_buffer(target.buffer);
        }
    }

    /// A mode, a pipeline of its own and two buffers for a connector.
    fn bring_up(
        &self,
        resources: &drm::control::ResourceHandles,
        info: &connector::Info,
        order: usize,
    ) -> Result<Output> {
        let card = &self.card;
        let mode = info
            .modes()
            .iter()
            .find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
            .or(info.modes().first())
            .copied()
            .context("the screen offers no mode")?;
        let used: Vec<crtc::Handle> = self.outputs.iter().map(|o| o.crtc).collect();
        // The pipeline already driving this connector, else one it can use;
        // never one another screen has.
        let current = info
            .current_encoder()
            .and_then(|e| card.get_encoder(e).ok())
            .and_then(|e| e.crtc())
            .filter(|c| !used.contains(c));
        let crtc = match current {
            Some(crtc) => crtc,
            None => info
                .encoders()
                .iter()
                .filter_map(|e| card.get_encoder(*e).ok())
                .flat_map(|e| resources.filter_crtcs(e.possible_crtcs()))
                .find(|c| !used.contains(c))
                .context("no free display pipeline for the screen")?,
        };
        let (w, h) = mode.size();
        let make = || -> Result<Target> {
            let buffer = card
                .create_dumb_buffer((u32::from(w), u32::from(h)), DrmFourcc::Xrgb8888, 32)
                .context("making a screen buffer")?;
            let framebuffer = card
                .add_framebuffer(&buffer, 24, 32)
                .context("registering a screen buffer")?;
            Ok(Target {
                buffer,
                framebuffer,
            })
        };
        let targets = [make()?, make()?];
        let dpms = find_property(card, info.handle(), b"DPMS").map(|(handle, _)| handle);
        log(
            WHO,
            format_args!(
                "screen {:?} at {}x{} {} Hz{}",
                info.interface(),
                w,
                h,
                mode.vrefresh(),
                if dpms.is_some() {
                    ""
                } else {
                    " (no DPMS property)"
                }
            ),
        );
        Ok(Output {
            connector: info.handle(),
            interface: info.interface(),
            order,
            crtc,
            mode,
            targets,
            front: 0,
            flipping: false,
            shown: false,
            cursor: None,
            cursor_tried: false,
            dpms,
            drawn: None,
            edid: Edid::read(card, info.handle()),
            lost: false,
        })
    }

    /// The primary screen's size: the frame the login is drawn into.
    pub fn size(&self) -> (u32, u32) {
        self.outputs[self.primary].size()
    }

    pub fn fd(&self) -> RawFd {
        self.card.0.as_raw_fd()
    }

    /// A frame can be presented now (no flip waiting).
    pub fn ready(&self) -> bool {
        !self.outputs[self.primary].flipping
    }

    /// The display left: forget flips that will never complete, and set the
    /// modes again on the next frames.
    pub fn pause(&mut self) {
        // Time without a screen is counted anew when the display is back.
        self.gone_since = None;
        for o in &mut self.outputs {
            o.flipping = false;
            o.shown = false;
        }
    }

    /// Switch every screen off or on (idle). A screen without the `DPMS`
    /// property has its pipeline disabled and its mode set again by the next
    /// frame.
    pub fn set_power(&mut self, on: bool) {
        self.asleep = !on;
        // Waking starts the time without a screen anew: a monitor may say it
        // is unplugged while it gets no signal.
        if on {
            self.gone_since = None;
        }
        let card = &self.card;
        for o in &mut self.outputs {
            o.flipping = false;
            match o.dpms {
                Some(prop) => {
                    let value = if on { DPMS_ON } else { DPMS_OFF };
                    if let Err(e) = card.set_property(o.connector, prop, value) {
                        log(WHO, format_args!("DPMS of {:?}: {e}", o.interface));
                    }
                }
                None if !on => {
                    let _ = card.set_crtc(o.crtc, None, (0, 0), &[], None);
                    o.shown = false;
                }
                None => {}
            }
        }
    }

    /// Show `frame` (the size of the primary screen). A screen that is not
    /// connected is still driven (that may be what brings it back), and what
    /// fails on it is no failure.
    pub fn present(&mut self, frame: &Pixmap) -> Result<()> {
        match self.put(frame) {
            // The display was taken away (a console switch) and reclogind's
            // `Pause` is still on its way: the frame is drawn again on return.
            Err(e) if not_master(&e) => {
                self.pause();
                Ok(())
            }
            Err(_) if self.outputs[self.primary].lost => Ok(()),
            result => result,
        }
    }

    fn put(&mut self, frame: &Pixmap) -> Result<()> {
        let card = &self.card;
        let o = &mut self.outputs[self.primary];
        let back = 1 - o.front;
        let size = o.size();
        write_frame(card, &mut o.targets[back], size, frame)?;
        let framebuffer = o.targets[back].framebuffer;
        if !o.shown {
            card.set_crtc(
                o.crtc,
                Some(framebuffer),
                (0, 0),
                &[o.connector],
                Some(o.mode),
            )
            .context("setting the mode")?;
            powered_on(card, o);
            o.shown = true;
            o.front = back;
            o.cursor_tried = false;
            return Ok(());
        }
        match card.page_flip(o.crtc, framebuffer, PageFlipFlags::EVENT, None) {
            Ok(()) => {
                o.flipping = true;
                o.front = back;
            }
            Err(e) => {
                // Some drivers cannot flip; setting the buffer works on all.
                log(
                    WHO,
                    format_args!("page flip: {e}; setting the buffer instead"),
                );
                card.set_crtc(
                    o.crtc,
                    Some(framebuffer),
                    (0, 0),
                    &[o.connector],
                    Some(o.mode),
                )
                .context("showing the frame")?;
                o.front = back;
            }
        }
        Ok(())
    }

    /// The secondary screens, by index, with their sizes.
    pub fn secondaries(&self) -> Vec<(usize, (u32, u32))> {
        self.outputs
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != self.primary)
            .map(|(i, o)| (i, o.size()))
            .collect()
    }

    /// Whether secondary `index` shows something else than `drawn`.
    pub fn needs_picture(&self, index: usize, drawn: &Drawn) -> bool {
        self.outputs[index].drawn.as_ref() != Some(drawn)
    }

    /// Put `picture` (the size of the screen) on secondary `index`.
    pub fn show_other(&mut self, index: usize, drawn: Drawn, picture: &Pixmap) {
        let card = &self.card;
        let o = &mut self.outputs[index];
        o.drawn = Some(drawn);
        let front = o.front;
        let size = o.size();
        if let Err(e) = write_frame(card, &mut o.targets[front], size, picture) {
            log(
                WHO,
                format_args!("drawing on screen {:?}: {e:#}", o.interface),
            );
            return;
        }
        o.shown = false;
    }

    /// Set the mode again on every secondary screen that shows a picture
    /// but lost its mode (after a pause or a power-off). Not while asleep.
    pub fn reshow_others(&mut self) {
        if self.asleep {
            return;
        }
        let card = &self.card;
        for (i, o) in self.outputs.iter_mut().enumerate() {
            if i == self.primary || o.shown || o.drawn.is_none() {
                continue;
            }
            let framebuffer = o.targets[o.front].framebuffer;
            if let Err(e) = card.set_crtc(
                o.crtc,
                Some(framebuffer),
                (0, 0),
                &[o.connector],
                Some(o.mode),
            ) {
                log(
                    WHO,
                    format_args!("setting the mode of {:?}: {e}", o.interface),
                );
            } else {
                powered_on(card, o);
            }
            // Not tried again until the next pause or power-off.
            o.shown = true;
        }
    }

    /// Read the display's events (flip done).
    pub fn on_readable(&mut self) {
        match self.card.receive_events() {
            Ok(events) => {
                for event in events {
                    if let Event::PageFlip(done) = event {
                        for o in self.outputs.iter_mut().filter(|o| o.crtc == done.crtc) {
                            o.flipping = false;
                        }
                    }
                }
            }
            Err(e) => log(WHO, format_args!("reading display events: {e}")),
        }
    }

    /// Put the pointer at `(x, y)` on the primary screen. Returns false when
    /// there is no hardware cursor, so the frame must draw it.
    #[allow(deprecated)] // The legacy cursor calls work on every driver that has a cursor.
    pub fn move_pointer(&mut self, x: f32, y: f32) -> bool {
        let o = &mut self.outputs[self.primary];
        if !o.shown {
            return false;
        }
        if !o.cursor_tried {
            o.cursor_tried = true;
            let buffer = match o.cursor.take() {
                Some(buffer) => Some(buffer),
                None => make_cursor(&self.card, o.size()).ok(),
            };
            o.cursor = buffer;
            if let Some(buffer) = &o.cursor {
                if self.card.set_cursor2(o.crtc, Some(buffer), (1, 1)).is_err()
                    && self.card.set_cursor(o.crtc, Some(buffer)).is_err()
                {
                    o.cursor = None;
                }
            }
        }
        if o.cursor.is_none() {
            return false;
        }
        self.card
            .move_cursor(o.crtc, (x as i32 - 1, y as i32 - 1))
            .is_ok()
    }

    /// Take the hardware cursor off the primary screen (a touch is in use);
    /// the next [`Screen::move_pointer`] puts it back.
    pub fn hide_pointer(&mut self) {
        let card = &self.card;
        hide_cursor(card, &mut self.outputs[self.primary]);
    }
}

/// The kernel refuses mode setting to all but the display's master.
fn not_master(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
}

/// Switch a connector's power on after its mode was set (legacy drivers do
/// not do it by themselves after an Off).
fn powered_on(card: &Card, o: &Output) {
    if let Some(prop) = o.dpms {
        let _ = card.set_property(o.connector, prop, DPMS_ON);
    }
}

#[allow(deprecated)]
fn hide_cursor(card: &Card, o: &mut Output) {
    if o.cursor_tried && o.cursor.is_some() {
        let _ = card.set_cursor(o.crtc, None::<&DumbBuffer>);
    }
    // The buffer is kept; the next move puts it back.
    o.cursor_tried = false;
}

/// The connector's property `name` and its value, if it has it. Reading it
/// does not probe the connector.
fn find_property(
    card: &Card,
    connector: connector::Handle,
    name: &[u8],
) -> Option<(property::Handle, u64)> {
    let set = card.get_properties(connector).ok()?;
    let (handles, values) = set.as_props_and_values();
    handles
        .iter()
        .copied()
        .zip(values.iter().copied())
        .find(|(h, _)| {
            card.get_property(*h)
                .is_ok_and(|info| info.name().to_bytes() == name)
        })
}

/// Copy `frame` (opaque RGBA, `size`) into a screen buffer as XRGB8888.
fn write_frame(card: &Card, target: &mut Target, size: (u32, u32), frame: &Pixmap) -> Result<()> {
    let (w, h) = size;
    if frame.width() != w || frame.height() != h {
        bail!(
            "the frame is {}x{}, the screen {w}x{h}",
            frame.width(),
            frame.height()
        );
    }
    let pitch = target.buffer.pitch() as usize;
    let mut map = card
        .map_dumb_buffer(&mut target.buffer)
        .context("writing the screen buffer")?;
    let out = map.as_mut();
    let src = frame.data();
    let row_bytes = w as usize * 4;
    for row in 0..h as usize {
        let line = &mut out[row * pitch..row * pitch + row_bytes];
        let from = &src[row * row_bytes..(row + 1) * row_bytes];
        // Write aligned 32-bit XRGB8888 pixels to minimize WC bus writes.
        for (o, i) in line
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(from.as_chunks::<4>().0)
        {
            let px = u32::from(i[2]) | (u32::from(i[1]) << 8) | (u32::from(i[0]) << 16);
            *o = px.to_ne_bytes();
        }
    }
    Ok(())
}

fn make_cursor(card: &Card, screen: (u32, u32)) -> Result<DumbBuffer> {
    let mut buffer =
        card.create_dumb_buffer((CURSOR_SIZE, CURSOR_SIZE), DrmFourcc::Argb8888, 32)?;
    let mut image = Pixmap::new(CURSOR_SIZE, CURSOR_SIZE).context("cursor image")?;
    draw_arrow(&mut image, 1.0, 1.0, screen);
    let pitch = buffer.pitch() as usize;
    let mut map = card.map_dumb_buffer(&mut buffer)?;
    let out = map.as_mut();
    for row in 0..CURSOR_SIZE as usize {
        for col in 0..CURSOR_SIZE as usize {
            let i = (row * CURSOR_SIZE as usize + col) * 4;
            let o = row * pitch + col * 4;
            let px = &image.data()[i..i + 4];
            // Premultiplied RGBA to premultiplied ARGB8888 (B, G, R, A).
            out[o] = px[2];
            out[o + 1] = px[1];
            out[o + 2] = px[0];
            out[o + 3] = px[3];
        }
    }
    drop(map);
    Ok(buffer)
}

/// The pointer: a light arrow with a dark edge, its tip at `(x, y)`, as large
/// as `screen` asks and [`CURSOR_SIZE`] holds.
pub fn draw_arrow(pixmap: &mut Pixmap, x: f32, y: f32, screen: (u32, u32)) {
    let k = zoom(screen.0 as f32, screen.1 as f32).min(3.0);
    let mut b = tiny_skia::PathBuilder::new();
    let points = [
        (0.0, 0.0),
        (0.0, 17.0),
        (4.2, 13.2),
        (7.0, 19.5),
        (9.6, 18.4),
        (6.9, 12.3),
        (12.5, 12.3),
    ];
    b.move_to(x + points[0].0, y + points[0].1);
    for (px, py) in &points[1..] {
        b.line_to(x + px * k, y + py * k);
    }
    b.close();
    let Some(path) = b.finish() else { return };
    let mut fill = tiny_skia::Paint::default();
    fill.set_color_rgba8(242, 238, 228, 255);
    fill.anti_alias = true;
    let mut edge = fill.clone();
    edge.set_color_rgba8(20, 20, 20, 255);
    let identity = tiny_skia::Transform::identity();
    pixmap.fill_path(&path, &fill, tiny_skia::FillRule::Winding, identity, None);
    let stroke = tiny_skia::Stroke {
        width: 1.2 * k,
        line_join: tiny_skia::LineJoin::Round,
        ..Default::default()
    };
    pixmap.stroke_path(&path, &edge, &stroke, identity, None);
}
