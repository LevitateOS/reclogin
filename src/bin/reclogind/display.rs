//! The kernel's display device: finding it, and being its master while the
//! login console is shown.
//!
//! - At start-up its driver may still be loading: [`Display::open_waiting`]
//!   keeps looking for up to 30 seconds before it gives up, and nothing
//!   counts as a greeter failure meanwhile. The firmware's framebuffer is
//!   only a stand-in until the graphics driver has loaded, which takes that
//!   device away: it is used when no driver came within five seconds.
//! - A card with a connected screen is preferred. A connector nobody probed
//!   yet reads as neither connected nor not, so when no card has one the
//!   connectors are probed before a card without one is settled for.
//! - With no screen connected reclogind waits (`waiting.rs`):
//!   [`screen_plugged_in`] tells when to look at the cards again.
//! - Opening the device while nobody is its master makes the opener the
//!   master. When reclogind starts behind a user's console it lets go at
//!   once ([`Display::give_up_quietly`]), so that a desktop started from that
//!   console can still have the display.
//! - When taking the display fails while the login console is shown, the
//!   device is closed and opened once more ([`Display::reopen`]) before the
//!   greeter is started or resumed (`console.rs`).

use std::fs::{File, OpenOptions};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use drm::control::{connector, Device as ControlDevice};
use drm::Device;
use reclogin::log;

pub struct Display {
    file: File,
    pub path: String,
}

impl AsFd for Display {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

impl Device for Display {}
impl ControlDevice for Display {}

/// How long start-up waits for a display device to appear, in seconds.
const APPEAR_WITHIN: u64 = 30;
/// How long it waits for a graphics card's own driver, or for a device that
/// is there but cannot be used (one just being taken away).
const DRIVER_WITHIN: Duration = Duration::from_secs(5);
/// The drivers of the framebuffer the firmware set up.
const FIRMWARE_DRIVERS: [&str; 4] = ["simpledrm", "efidrm", "vesadrm", "ofdrm"];

/// Whether the computer has a graphics card on PCI (class 03).
fn has_graphics_card() -> bool {
    std::fs::read_dir("/sys/bus/pci/devices").is_ok_and(|devices| {
        devices.flatten().any(|device| {
            std::fs::read_to_string(device.path().join("class"))
                .is_ok_and(|class| class.starts_with("0x03"))
        })
    })
}

/// Whether a signal that asks `reclogind` to stop waits to be read (they are
/// blocked while it runs).
fn stop_pending() -> bool {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigpending(&mut set) == 0
            && [libc::SIGTERM, libc::SIGINT, libc::SIGHUP]
                .iter()
                .any(|&signal| libc::sigismember(&set, signal) == 1)
    }
}

/// Why no display could be opened.
enum Missing {
    /// No `/dev/dri/card*` at all (yet).
    NoDevice,
    Unusable(String),
}

impl Display {
    /// [`Display::open`], but when there is no display device at all yet
    /// (its driver still loading at boot), keep looking for up to 30
    /// seconds, and up to five for more than the firmware's framebuffer.
    pub fn open_waiting() -> Result<Display> {
        let start = std::time::Instant::now();
        let deadline = start + Duration::from_secs(APPEAR_WITHIN);
        let mut backoff_ms = 10u64;
        let mut warned = false;
        let mut stand_in = false;
        loop {
            let driver_time = start.elapsed() < DRIVER_WITHIN;
            match Display::find() {
                Ok(display) if driver_time && display.is_firmware() && has_graphics_card() => {
                    if !stand_in {
                        stand_in = true;
                        log(
                            "reclogind",
                            "only the firmware's framebuffer yet; waiting up to 5 seconds for the graphics driver",
                        );
                    }
                    // Closed, or the driver could not take the device over.
                    drop(display);
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(Missing::Unusable(_)) if driver_time => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Ok(display) => {
                    if warned {
                        log(
                            "reclogind",
                            format_args!(
                                "{} appeared after {:.2} s",
                                display.path,
                                start.elapsed().as_secs_f32()
                            ),
                        );
                    }
                    return Ok(display);
                }
                Err(Missing::NoDevice) if stop_pending() => {
                    bail!("asked to stop before a display device appeared")
                }
                Err(Missing::NoDevice) if std::time::Instant::now() < deadline => {
                    if !warned {
                        warned = true;
                        log(
                            "reclogind",
                            "no display device yet; waiting up to 30 seconds for one",
                        );
                    }
                    let left = deadline.saturating_duration_since(std::time::Instant::now());
                    std::thread::sleep(Duration::from_millis(backoff_ms).min(left));
                    backoff_ms = (backoff_ms * 2).min(100);
                }
                Err(Missing::NoDevice) => {
                    bail!("no display device (/dev/dri/card*) within {APPEAR_WITHIN} seconds")
                }
                Err(Missing::Unusable(why)) => bail!("no usable display device: {why}"),
            }
        }
    }

    /// Whether this is the framebuffer the firmware set up, not a driver's.
    fn is_firmware(&self) -> bool {
        self.get_driver().is_ok_and(|driver| {
            FIRMWARE_DRIVERS
                .iter()
                .any(|name| driver.name() == std::ffi::OsStr::new(name))
        })
    }

    /// Whether the device was taken away while it was held.
    pub fn gone(&self) -> bool {
        self.resource_handles().is_err()
    }

    /// The first `/dev/dri/card*` that can set modes, preferring one with a
    /// connected screen.
    pub fn open() -> Result<Display> {
        Display::find().map_err(|missing| match missing {
            Missing::NoDevice => anyhow!("no display device (/dev/dri/card*)"),
            Missing::Unusable(why) => anyhow!("no usable display device: {why}"),
        })
    }

    /// Whether a screen is connected, as far as the kernel knows (no probe).
    pub fn has_screen(&self) -> bool {
        self.connected(false)
    }

    fn connected(&self, probe: bool) -> bool {
        self.resource_handles().is_ok_and(|resources| {
            resources
                .connectors()
                .iter()
                .filter_map(|c| self.get_connector(*c, probe).ok())
                .any(|c| c.state() == connector::State::Connected)
        })
    }

    fn find() -> Result<Display, Missing> {
        let mut unconnected = Vec::new();
        let mut tried = Vec::new();
        for n in 0..16 {
            let path = format!("/dev/dri/card{n}");
            let file = match OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_CLOEXEC)
                .open(&path)
            {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    tried.push(format!("{path}: {e}"));
                    continue;
                }
            };
            let display = Display {
                file,
                path: path.clone(),
            };
            if display.resource_handles().is_err() {
                tried.push(format!("{path}: cannot set modes"));
                continue;
            }
            if display.has_screen() {
                return Ok(display);
            }
            tried.push(format!("{path}: no connected screen"));
            unconnected.push(display);
        }
        // A connector nobody probed yet reads as unknown, and waiting on it
        // would never end.
        if let Some(i) = unconnected.iter().position(|d| d.connected(true)) {
            return Ok(unconnected.swap_remove(i));
        }
        match unconnected.into_iter().next() {
            Some(display) => Ok(display),
            None if tried.is_empty() => Err(Missing::NoDevice),
            None => Err(Missing::Unusable(tried.join("; "))),
        }
    }

    /// Close the device and open it (or the best one there is now) again.
    /// On failure the device held stays.
    pub fn reopen(&mut self) -> Result<()> {
        let fresh = Display::open()?;
        log(
            "reclogind",
            format_args!("closed {} and opened {}", self.path, fresh.path),
        );
        *self = fresh;
        Ok(())
    }

    /// Become the display's master. Right after a console switch the last
    /// master may not have let go yet, so this tries for two seconds.
    pub fn take(&self) -> std::io::Result<()> {
        let mut result = self.acquire_master_lock();
        if result.is_ok() {
            return result;
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut backoff_ms = 5u64;
        while std::time::Instant::now() < deadline {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            std::thread::sleep(Duration::from_millis(backoff_ms).min(left));
            result = self.acquire_master_lock();
            if result.is_ok() {
                return result;
            }
            backoff_ms = (backoff_ms * 2).min(100);
        }
        result
    }

    pub fn give_up(&self) {
        if let Err(e) = self.release_master_lock() {
            log("reclogind", format_args!("giving the display up: {e}"));
        }
    }

    /// Let go of the master role if opening the device gave it to us; not
    /// being the master is no error here.
    pub fn give_up_quietly(&self) {
        let _ = self.release_master_lock();
    }
}

/// Whether the kernel has a screen connected to any card. Reading this neither
/// probes nor opens a device: opening one nobody holds makes us its master,
/// and closing the last handle makes the kernel set the console's mode again.
pub fn screen_plugged_in() -> bool {
    std::fs::read_dir("/sys/class/drm").is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            // Connectors are `card0-HDMI-A-1` and so on.
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("card")
                && name.contains('-')
                && std::fs::read_to_string(entry.path().join("status"))
                    .is_ok_and(|status| status.trim() == "connected")
        })
    })
}
