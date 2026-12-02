//! Raises a window on Wayland with an XDG activation token that another process got from its
//! launcher. gpui only uses the token Quay itself was started with.

use std::error::Error;
use std::ffi::c_void;

use gpui_kit::Window;
use raw_window_handle::{
    HasDisplayHandle as _, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
};
use wayland_backend::client::{Backend, ObjectId};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry::WlRegistry, wl_surface::WlSurface};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;

/// Asks the compositor to activate `window` with `token`. Does nothing off Wayland.
pub fn activate(window: &Window, token: &str) {
    if !carriable(token) {
        return;
    }
    let surface = HasWindowHandle::window_handle(window);
    let (Ok(display), Ok(surface)) = (window.display_handle(), surface) else {
        return;
    };
    let (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(surface)) =
        (display.as_raw(), surface.as_raw())
    else {
        return;
    };
    // SAFETY: both come from gpui's live window, which `window` borrows for the whole call.
    let sent = unsafe { send(display.display.as_ptr(), surface.surface.as_ptr(), token) };
    if let Err(e) = sent {
        log::warn!("Couldn't pass the launcher's activation token on: {e}");
    }
}

/// # Safety
/// `display` must be a connected `wl_display` and `surface` a live `wl_surface` on it.
unsafe fn send(
    display: *mut c_void,
    surface: *mut c_void,
    token: &str,
) -> Result<(), Box<dyn Error>> {
    // A guest backend on gpui's connection: its own queue, and dropping it leaves gpui's objects.
    let backend = unsafe { Backend::from_foreign_display(display.cast()) };
    let connection = Connection::from_backend(backend);
    let (globals, queue) = registry_queue_init::<Globals>(&connection)?;
    let sent = (|| -> Result<(), Box<dyn Error>> {
        let activation: XdgActivationV1 = globals.bind(&queue.handle(), 1..=1, ())?;
        let surface = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.cast()) }?;
        let surface = WlSurface::from_id(&connection, surface)?;
        activation.activate(token.to_owned(), &surface);
        activation.destroy();
        Ok(())
    })();
    globals.destroy();
    sent.and(connection.flush().map_err(Into::into))
}

/// A string Wayland can't carry (a NUL, over its message size) would end gpui's connection.
fn carriable(token: &str) -> bool {
    token.len() <= 256 && token.bytes().all(|b| b.is_ascii_graphic())
}

struct Globals;

impl Dispatch<WlRegistry, GlobalListContents> for Globals {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

wayland_client::delegate_noop!(Globals: XdgActivationV1);

#[cfg(test)]
mod tests {
    use super::carriable;

    #[test]
    fn only_short_printable_ascii_tokens_are_carried() {
        assert!(carriable("gnome-shell/Quay/123-0-host_TIME42"));
        assert!(!carriable("a\0b"));
        assert!(!carriable("tökén"));
        assert!(!carriable(&"a".repeat(257)));
    }
}
