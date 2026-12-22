//! Cinnamon, over the session bus.
//!
//! Cinnamon publishes idle time and its lock screen, but not the focused window. That comes
//! from a small extension, `integrations/cinnamon`, which signals `Changed` and answers
//! `GetActive`. Works the same on Cinnamon's Wayland and X11 sessions.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use chrono::Utc;
use zbus::blocking::{connection, fdo::DBusProxy, Connection, MessageIterator};
use zbus::names::BusName;
use zbus::MatchRule;

use toki_core::event::Millis;

use super::hyprland::Client;

const SHELL: &str = "org.Cinnamon";
const FOCUS: &str = "dev.achintya.toki.Cinnamon";
const FOCUS_PATH: &str = "/dev/achintya/toki/Cinnamon";
const SCREENSAVER: &str = "org.cinnamon.ScreenSaver";
const IDLE: &str = "org.cinnamon.Muffin.IdleMonitor";
const IDLE_PATH: &str = "/org/cinnamon/Muffin/IdleMonitor/Core";
const BUS: &str = "org.freedesktop.DBus";

/// Whether the lock screen is up. Cinnamon keeps focus on the window behind it, which would
/// otherwise be recorded as in use for as long as the screen stayed locked.
static LOCKED: AtomicBool = AtomicBool::new(false);

/// What a message on the event connection means to the collector.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// The focused window, or its title, changed.
    Changed,
    Locked,
    Unlocked,
    /// The extension left the bus: disabled, or Cinnamon is gone.
    Lost,
}

/// Open a connection whose calls give up, so a wedged Cinnamon cannot hang the daemon.
fn connect() -> zbus::Result<Connection> {
    connection::Builder::session()?
        .method_timeout(Duration::from_secs(2))
        .build()
}

/// The connection for asking questions. Apart from the event stream's, so a call never
/// waits behind signals nobody has read yet.
fn calls() -> Option<&'static Connection> {
    static CALLS: OnceLock<Connection> = OnceLock::new();
    if CALLS.get().is_none() {
        let _ = CALLS.set(connect().ok()?);
    }
    CALLS.get()
}

fn on_bus(name: &str) -> bool {
    let owned = || {
        let bus = DBusProxy::new(calls()?).ok()?;
        bus.name_has_owner(BusName::try_from(name).ok()?).ok()
    };
    owned().unwrap_or(false)
}

/// Whether this is a Cinnamon session. By the environment first, which is right even while
/// Cinnamon is still starting.
pub fn is_session() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.to_ascii_lowercase().contains("cinnamon"))
        || on_bus(SHELL)
}

/// Whether the extension is there to be asked.
pub fn is_ready() -> bool {
    on_bus(FOCUS)
}

/// Note that the screen was locked or unlocked. Call before reporting either.
pub fn set_locked(locked: bool) {
    LOCKED.store(locked, Ordering::Relaxed);
}

/// Whether the lock screen is up right now, for a collector started behind it.
pub fn is_locked() -> bool {
    let ask = || {
        let reply = calls()?
            .call_method(
                Some(SCREENSAVER),
                "/org/cinnamon/ScreenSaver",
                Some(SCREENSAVER),
                "GetActive",
                &(),
            )
            .ok()?;
        reply.body().deserialize::<bool>().ok()
    };
    ask().unwrap_or(false)
}

/// Subscribe to focus, lock and the extension's own coming and going. Closing the returned
/// connection ends the iterator.
pub fn events() -> zbus::Result<(Connection, MessageIterator)> {
    let conn = connect()?;
    let messages = MessageIterator::from(&conn);
    let bus = DBusProxy::new(&conn)?;
    let signal = |sender: &'static str, member: &'static str| {
        MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(sender)?
            .member(member)
    };
    bus.add_match_rule(signal(FOCUS, "Changed")?.build())?;
    bus.add_match_rule(signal(SCREENSAVER, "ActiveChanged")?.build())?;
    bus.add_match_rule(signal(BUS, "NameOwnerChanged")?.arg(0, FOCUS)?.build())?;
    Ok((conn, messages))
}

/// Read one message. Anything not subscribed to, such as a reply, means nothing.
pub fn parse(msg: &zbus::Message) -> Option<Event> {
    let header = msg.header();
    match (header.interface()?.as_str(), header.member()?.as_str()) {
        (FOCUS, "Changed") => Some(Event::Changed),
        (SCREENSAVER, "ActiveChanged") => {
            let active: bool = msg.body().deserialize().ok()?;
            Some(if active {
                Event::Locked
            } else {
                Event::Unlocked
            })
        }
        (BUS, "NameOwnerChanged") => {
            let (name, _old, new): (String, String, String) = msg.body().deserialize().ok()?;
            (name == FOCUS && new.is_empty()).then_some(Event::Lost)
        }
        _ => None,
    }
}

/// The focused window right now, or `None` when nothing has focus, the desktop does, or
/// the screen is locked.
pub fn active_window() -> Option<Client> {
    if LOCKED.load(Ordering::Relaxed) {
        return None;
    }
    let reply = calls()?
        .call_method(Some(FOCUS), FOCUS_PATH, Some(FOCUS), "GetActive", &())
        .ok()?;
    let (pid, address, class, title): (u32, String, String, String) =
        reply.body().deserialize().ok()?;
    let pid = i32::try_from(pid).ok().filter(|p| *p > 0)?;
    Some(Client {
        address,
        class,
        title,
        pid,
    })
}

/// Wall-clock time of the last input, by Muffin's own count, which idle inhibitors do not
/// affect. `None` when it cannot be read.
pub fn last_input_at() -> Option<Millis> {
    let reply = calls()?
        .call_method(Some(IDLE), IDLE_PATH, Some(IDLE), "GetIdletime", &())
        .ok()?;
    let idle: u64 = reply.body().deserialize().ok()?;
    Some(Utc::now().timestamp_millis() - Millis::try_from(idle).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signal<B>(iface: &str, member: &str, body: &B) -> zbus::Message
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        zbus::Message::signal("/x", iface, member)
            .unwrap()
            .build(body)
            .unwrap()
    }

    #[test]
    fn focus_and_lock_signals_are_recognised() {
        assert_eq!(parse(&signal(FOCUS, "Changed", &())), Some(Event::Changed));
        assert_eq!(
            parse(&signal(SCREENSAVER, "ActiveChanged", &true)),
            Some(Event::Locked)
        );
        assert_eq!(
            parse(&signal(SCREENSAVER, "ActiveChanged", &false)),
            Some(Event::Unlocked)
        );
        assert_eq!(parse(&signal("org.example", "Changed", &())), None);
    }

    #[test]
    fn only_the_extension_leaving_is_a_loss() {
        let owner = |name, new| signal(BUS, "NameOwnerChanged", &(name, ":1.1", new));
        assert_eq!(parse(&owner(FOCUS, "")), Some(Event::Lost));
        assert_eq!(parse(&owner(FOCUS, ":1.2")), None);
        assert_eq!(parse(&owner("org.example", "")), None);
    }
}
