//! The one thread that listens to the compositor.
//!
//! It reads Hyprland's event stream, or Cinnamon's signals, and turns focus and title changes into [`Raw::Focus`].
//! The tray, logind and signal threads send through [`send`] too, so everything the run
//! loop hears still arrives on one channel. Nothing is decided here.
//!
//! As on Windows, events are timestamped where they are seen, and a title change counts only
//! for the focused window: a background tab retitling itself every second is not a switch.

use std::io::{BufRead, BufReader};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::Utc;
use tracing::{error, warn};

use toki_core::event::Millis;

use super::cinnamon;
use super::hyprland::{self, Event};
use crate::platform::{Raw, Window};

/// The run loop's channel, for every thread that has something to report.
static TX: Mutex<Option<Sender<Raw>>> = Mutex::new(None);
/// A second handle on the event stream, so [`stop`] can unblock the read.
static EVENTS: Mutex<Option<UnixStream>> = Mutex::new(None);
/// The same for Cinnamon's, which ends when its connection is closed.
static BUS: Mutex<Option<zbus::blocking::Connection>> = Mutex::new(None);
/// Whether to ask Cinnamon, rather than Hyprland, what is in front.
static ON_CINNAMON: AtomicBool = AtomicBool::new(false);
/// How long to wait for Cinnamon's extension. At login the collector can start first, and
/// Cinnamon takes its extensions down and up again when it reloads them.
const EXTENSION_WAIT: Duration = Duration::from_secs(60);
static STOPPING: AtomicBool = AtomicBool::new(false);

fn now() -> Millis {
    Utc::now().timestamp_millis()
}

/// Hand a fact to the run loop. A no-op before the pump starts and after it stops.
pub fn send(raw: Raw) {
    if let Some(tx) = TX.lock().ok().and_then(|tx| tx.clone()) {
        let _ = tx.send(raw);
    }
}

/// Ask the pump to shut down. Safe to call before it has started.
pub fn stop() {
    STOPPING.store(true, Ordering::Relaxed);
    if let Some(stream) = EVENTS.lock().ok().and_then(|mut s| s.take()) {
        let _ = stream.shutdown(Shutdown::Both);
    }
    if let Some(conn) = BUS.lock().ok().and_then(|mut c| c.take()) {
        let _ = conn.close();
    }
}

/// Follow the compositor until [`stop`] is called or the session ends.
///
/// Blocks. Intended as the body of a dedicated thread.
pub fn run(tx: Sender<Raw>) {
    if let Ok(mut slot) = TX.lock() {
        *slot = Some(tx);
    }

    let Some(stream) = hyprland::events() else {
        if cinnamon::is_session() {
            return run_cinnamon();
        }
        // Recording nothing while looking alive is the one failure a tracker must not have.
        error!("no Hyprland or Cinnamon session found; Toki on Linux needs one of them");
        send(Raw::Stop { at: now() });
        return;
    };
    if let Ok(mut slot) = EVENTS.lock() {
        *slot = stream.try_clone().ok();
    }

    super::logind::watch();
    super::tray::spawn();

    let mut focus = Focus::default();
    // Whatever is in front when we start is the first session.
    focus.refresh();

    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else {
            break;
        };
        match hyprland::parse(&line) {
            Some(Event::Focus(_)) => focus.refresh(),
            Some(Event::Title(addr)) if hyprland::same_address(addr, &focus.address) => {
                focus.refresh()
            }
            _ => {}
        }
    }

    // The stream only ends on its own when the compositor has gone, which is the session
    // ending — the Linux `WM_ENDSESSION`.
    if !STOPPING.load(Ordering::Relaxed) {
        warn!("Hyprland closed its event stream; stopping");
        send(Raw::Stop { at: now() });
    }
    super::tray::remove();
}

/// [`run`], for Cinnamon.
fn run_cinnamon() {
    ON_CINNAMON.store(true, Ordering::Relaxed);
    super::logind::watch();
    super::tray::spawn();
    let ended = follow_cinnamon();
    // Stopping closes the connection, which reads as an error too.
    if !STOPPING.load(Ordering::Relaxed) {
        if let Err(e) = ended {
            error!(%e, "lost the session bus");
        }
        send(Raw::Stop { at: now() });
    }
    super::tray::remove();
}

/// Report focus until stopped, or until the extension has been missing for too long.
fn follow_cinnamon() -> zbus::Result<()> {
    // Subscribed before the first question, so no change falls between the two.
    let (conn, messages) = cinnamon::events()?;
    if let Ok(mut slot) = BUS.lock() {
        *slot = Some(conn);
    }
    if !extension_ready() {
        return Ok(());
    }
    cinnamon::set_locked(cinnamon::is_locked());
    let mut focus = Focus::default();
    focus.refresh();
    for msg in messages {
        match cinnamon::parse(&msg?) {
            Some(cinnamon::Event::Changed) => focus.refresh(),
            Some(cinnamon::Event::Locked) => {
                cinnamon::set_locked(true);
                send(Raw::Lock { at: now() });
            }
            Some(cinnamon::Event::Unlocked) => {
                cinnamon::set_locked(false);
                send(Raw::Resume { at: now() });
                // Focus returns to the window that had it a moment after the unlock, and
                // must be reported again for its session to reopen.
                focus.last = None;
            }
            Some(cinnamon::Event::Lost) => {
                warn!("the Cinnamon extension has gone; waiting for it to return");
                if !extension_ready() {
                    return Ok(());
                }
                focus.refresh();
            }
            None => {}
        }
        if STOPPING.load(Ordering::Relaxed) {
            break;
        }
    }
    Ok(())
}

/// Wait for the extension. `false` if it never came or the daemon is stopping.
fn extension_ready() -> bool {
    let deadline = Instant::now() + EXTENSION_WAIT;
    while !STOPPING.load(Ordering::Relaxed) {
        if cinnamon::is_ready() {
            return true;
        }
        if Instant::now() >= deadline {
            // As with Hyprland: better to stop than to look alive recording nothing.
            error!("Toki's Cinnamon extension is not running; enable \"Toki focus reporter\" in System Settings > Extensions");
            return false;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    false
}

/// The focused window, from whichever compositor this is.
fn active_window() -> Option<hyprland::Client> {
    if ON_CINNAMON.load(Ordering::Relaxed) {
        cinnamon::active_window()
    } else {
        hyprland::active_window()
    }
}

/// The pump's memory of what it last reported.
#[derive(Default)]
struct Focus {
    /// The focused window's address, to tell its title changes from everyone else's.
    address: String,
    /// The last reported app and title, so a repeated event is not a new session.
    last: Option<(String, String)>,
}

impl Focus {
    /// Ask what is in front and report it if it changed.
    ///
    /// Focus on nothing — an empty workspace — reports nothing, so the session in progress
    /// runs on until idle closes it, as the desktop does on Windows.
    fn refresh(&mut self) {
        let Some(client) = active_window() else {
            self.address.clear();
            return;
        };
        self.address = client.address.clone();
        let Some(window) = super::window::describe(&client) else {
            return;
        };
        if toki_core::ignore::is_default_ignored(&window.exe_path) {
            return;
        }
        let key = (window.exe_path.clone(), window.title.clone());
        if self.last.as_ref() == Some(&key) {
            return;
        }
        self.last = Some(key);
        send(Raw::Focus { at: now(), window });
    }
}

/// Launch the GUI, if it is installed. Spawned and forgotten: it owns its own lifetime.
///
/// Under systemd it goes into a scope of its own. Spawned plainly it would join the
/// service's cgroup, and stopping or restarting the collector would close a window the
/// user has open. `INVOCATION_ID` is how systemd tells a service it is one.
pub fn open_gui() {
    let Some(path) = crate::paths::gui_path() else {
        return;
    };
    let mut cmd = if std::env::var_os("INVOCATION_ID").is_some() {
        let mut c = Command::new("systemd-run");
        c.args(["--user", "--scope", "--quiet", "--collect"])
            .arg(&path);
        c
    } else {
        Command::new(&path)
    };
    let spawned = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match spawned {
        // Reaped on a thread of its own, or every closed window would leave a zombie
        // behind for the life of the daemon.
        Ok(mut child) => {
            let _ = std::thread::Builder::new()
                .name("toki-gui-reaper".into())
                .spawn(move || child.wait());
        }
        Err(e) => warn!(%e, path = %path.display(), "failed to spawn the GUI"),
    }
}

/// The focused window right now. Used after a resume, when no event fires on its own.
pub fn current_foreground() -> Option<Window> {
    super::window::describe(&active_window()?)
}
