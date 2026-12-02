//! The global quota hotkey: an X11 key grab, or the GlobalShortcuts portal on Wayland.
//! `quay quota` over the instance socket covers desktops with neither.

use std::str::FromStr;

use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use async_channel::Sender;
use futures_util::StreamExt as _;
use gpui_kit::BackgroundExecutor;
use serde::Deserialize;
use x11rb::connection::Connection as _;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt as _, GrabMode, ModMask, Window};

use crate::instance::Command;

const DEFAULT: &str = "ctrl-alt-q";
const SHORTCUT_ID: &str = "quota";

#[derive(Debug, PartialEq, Eq)]
struct Binding {
    mods: ModMask,
    key: char,
}

impl FromStr for Binding {
    type Err = String;

    /// `ctrl-alt-q`: modifiers (`ctrl`, `alt`, `shift`, `super`) then one letter or digit.
    fn from_str(text: &str) -> Result<Self, String> {
        let lower = text.to_ascii_lowercase();
        let mut words: Vec<&str> = lower.split(['-', '+']).map(str::trim).collect();
        let key = words
            .pop()
            .and_then(|key| key.chars().next().filter(|_| key.len() == 1))
            .filter(char::is_ascii_alphanumeric)
            .ok_or_else(|| format!("{text:?} must end in one letter or digit"))?;
        let mut mods = ModMask::default();
        for word in words {
            mods |= match word {
                "ctrl" | "control" => ModMask::CONTROL,
                "alt" => ModMask::M1,
                "shift" => ModMask::SHIFT,
                "super" => ModMask::M4,
                _ => return Err(format!("{text:?}: unknown modifier {word:?}")),
            };
        }
        if mods == ModMask::default() {
            return Err(format!("{text:?} needs a modifier"));
        }
        Ok(Self { mods, key })
    }
}

impl Binding {
    /// The portal's trigger syntax, e.g. `CTRL+ALT+q`.
    fn trigger(&self) -> String {
        let mut parts = Vec::new();
        for (flag, name) in [
            (ModMask::CONTROL, "CTRL"),
            (ModMask::M1, "ALT"),
            (ModMask::SHIFT, "SHIFT"),
            (ModMask::M4, "LOGO"),
        ] {
            if self.mods.contains(flag) {
                parts.push(name.to_string());
            }
        }
        parts.push(self.key.to_string());
        parts.join("+")
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Settings {
    quota_hotkey: Option<String>,
}

/// `quota_hotkey` in `settings.json` of Quay's config directory, and whether the user set it.
fn configured() -> (Result<Binding, String>, bool) {
    let text = crate::project::config_file("settings.json")
        .and_then(|file| std::fs::read_to_string(file).ok());
    let Some(text) = text else {
        return (DEFAULT.parse(), false);
    };
    match serde_json::from_str::<Settings>(&text) {
        Ok(Settings {
            quota_hotkey: Some(key),
        }) => (key.parse(), true),
        Ok(_) => (DEFAULT.parse(), false),
        Err(e) => (Err(format!("settings.json: {e}")), false),
    }
}

/// Registers the hotkey. A failure is logged, and also reaches the user as a `Command::Notice`
/// when [`notifies`] says so.
pub fn start(executor: &BackgroundExecutor, sender: Sender<Command>) {
    let (binding, explicit) = configured();
    let report = {
        let sender = sender.clone();
        move |message: String, notice: bool| {
            log::warn!("{message}");
            if notice {
                let _ = sender.send_blocking(Command::Notice(message));
            }
        }
    };
    let binding = match binding {
        Ok(binding) => binding,
        Err(e) => return report(format!("Quota hotkey: {e}"), explicit),
    };
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|d| !d.is_empty());
    let trigger = binding.trigger();
    let notify = move |e: String| {
        report(
            format!(
                "Quota hotkey {trigger}: {e}. Set another `quota_hotkey` in settings.json, \
                 or run `quay quota`."
            ),
            notifies(explicit, wayland),
        );
    };
    if wayland {
        executor
            .spawn(async move {
                if let Err(e) = portal(&binding, &sender).await {
                    notify(e);
                }
            })
            .detach();
    } else if let Err(e) = x11(&binding, sender) {
        notify(e);
    }
}

/// Whether a failed registration shows a notice: always for the user's own binding, and for the
/// default one on X11, where the grab is expected to work. Many Wayland desktops lack the
/// GlobalShortcuts portal, so that failure is expected and only logged.
fn notifies(explicit: bool, wayland: bool) -> bool {
    explicit || !wayland
}

async fn portal(binding: &Binding, sender: &Sender<Command>) -> Result<(), String> {
    let err = |e: ashpd::Error| e.to_string();
    // Not ashpd's shared connection: gpui's Settings portal has already got the portal to
    // identify it, and the portal refuses `Register` on an identified connection.
    let connection = ashpd::zbus::Connection::session()
        .await
        .map_err(|e| e.to_string())?;
    let app_id = crate::APP_ID.parse().map_err(err)?;
    if let Err(e) = ashpd::register_host_app_with_connection(connection.clone(), app_id).await {
        log::warn!("Couldn't register {} with the portals: {e}", crate::APP_ID);
    }
    let shortcuts = GlobalShortcuts::with_connection(connection)
        .await
        .map_err(err)?;
    let session = shortcuts
        .create_session(Default::default())
        .await
        .map_err(err)?;
    let mut activated = shortcuts.receive_activated().await.map_err(err)?;
    let shortcut = NewShortcut::new(SHORTCUT_ID, "Show the quota card")
        .preferred_trigger(binding.trigger().as_str());
    shortcuts
        .bind_shortcuts(&session, &[shortcut], None, Default::default())
        .await
        .map_err(err)?
        .response()
        .map_err(err)?;
    let mut logged = false;
    while let Some(event) = activated.next().await {
        if event.shortcut_id() != SHORTCUT_ID {
            continue;
        }
        let options = event.options();
        let token = options
            .get("activation_token")
            .and_then(|token| token.downcast_ref::<&str>().ok())
            .map(str::to_owned);
        if token.is_none() && !std::mem::replace(&mut logged, true) {
            log::warn!(
                "The quota hotkey came without an activation token, so its window may open \
                 unfocused. Portal options: {:?}",
                options.keys().collect::<Vec<_>>()
            );
        }
        let quota = Command::Quota {
            focused: None,
            token,
        };
        if sender.send(quota).await.is_err() {
            break;
        }
    }
    Ok(())
}

/// Grabs the key on the root window, with and without Caps Lock and Num Lock.
fn x11(binding: &Binding, sender: Sender<Command>) -> Result<(), String> {
    let err = |e: &dyn std::fmt::Display| e.to_string();
    let (conn, screen) = x11rb::connect(None).map_err(|e| err(&e))?;
    let setup = conn.setup();
    let (min, max) = (setup.min_keycode, setup.max_keycode);
    let mapping = conn
        .get_keyboard_mapping(min, max - min + 1)
        .map_err(|e| err(&e))?
        .reply()
        .map_err(|e| err(&e))?;
    // Latin-1 keysyms for letters and digits are their ASCII codes.
    let keysym = binding.key as u32;
    let width = usize::from(mapping.keysyms_per_keycode);
    let keycode = mapping
        .keysyms
        .chunks(width)
        .position(|syms| syms.contains(&keysym))
        .map(|i| min + i as u8)
        .ok_or("the key is not on this keyboard layout")?;
    let root = setup.roots[screen].root;
    for lock in [
        ModMask::default(),
        ModMask::LOCK,
        ModMask::M2,
        ModMask::LOCK | ModMask::M2,
    ] {
        conn.grab_key(
            false,
            root,
            binding.mods | lock,
            keycode,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )
        .map_err(|e| err(&e))?
        .check()
        .map_err(|e| {
            log::warn!("Quota hotkey grab: {e}");
            "another program holds it".to_string()
        })?;
    }
    let active = intern(&conn, b"_NET_ACTIVE_WINDOW")?;
    let pid = intern(&conn, b"_NET_WM_PID")?;
    std::thread::spawn(move || {
        let mut released = None;
        while let Ok(event) = conn.wait_for_event() {
            match event {
                Event::KeyRelease(e) => released = Some(e.time),
                // Auto-repeat is a release and a press with the same timestamp.
                Event::KeyPress(e) if released != Some(e.time) => {
                    let focused = quay_has_focus(&conn, root, active, pid);
                    let quota = Command::Quota {
                        focused,
                        token: None,
                    };
                    if sender.send_blocking(quota).is_err() {
                        break;
                    }
                }
                _ => {}
            }
        }
    });
    Ok(())
}

fn intern(conn: &impl x11rb::connection::Connection, name: &[u8]) -> Result<Atom, String> {
    let reply = conn.intern_atom(false, name).map_err(|e| e.to_string())?;
    Ok(reply.reply().map_err(|e| e.to_string())?.atom)
}

/// Whether the window manager's active window is Quay's. The grab that delivered the key makes
/// X send Quay a `FocusOut`, so gpui can't say; `None` when the window manager doesn't tell.
fn quay_has_focus(
    conn: &impl x11rb::connection::Connection,
    root: Window,
    active: Atom,
    pid: Atom,
) -> Option<bool> {
    let first = |window, property, kind| {
        let reply = conn
            .get_property(false, window, property, kind, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        reply.value32()?.next()
    };
    let window = first(root, active, AtomEnum::WINDOW)?;
    Some(first(window, pid, AtomEnum::CARDINAL)? == std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_modifiers_and_key() {
        let binding: Binding = "Ctrl+Alt+Q".parse().unwrap();
        assert_eq!(binding.mods, ModMask::CONTROL | ModMask::M1);
        assert_eq!(binding.key, 'q');
        assert_eq!(binding.trigger(), "CTRL+ALT+q");
    }

    #[test]
    #[ignore = "grabs a key on the real display"]
    fn a_key_held_by_another_client_fails_to_grab() {
        if std::env::var_os("DISPLAY").is_none() {
            return;
        }
        let binding: Binding = "ctrl-alt-shift-super-j".parse().unwrap();
        let (sender, _receiver) = async_channel::unbounded();
        assert_eq!(x11(&binding, sender.clone()), Ok(()));
        assert!(x11(&binding, sender).is_err());
    }

    #[test]
    fn a_failed_default_binding_notifies_only_on_x11() {
        assert!(notifies(false, false));
        assert!(!notifies(false, true));
        assert!(notifies(true, false));
        assert!(notifies(true, true));
    }

    #[test]
    fn rejects_bare_and_unknown_bindings() {
        assert!("q".parse::<Binding>().is_err());
        assert!("ctrl-alt".parse::<Binding>().is_err());
        assert!("hyper-q".parse::<Binding>().is_err());
        assert!("ctrl-f5".parse::<Binding>().is_err());
    }
}
