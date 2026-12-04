use gpui_kit::*;

/// Present from an Esc that ended a drag until the next press: the held pointer does nothing.
struct Cancelled;

impl Global for Cancelled {}

pub fn init(cx: &mut App) {
    cx.intercept_keystrokes(|event, window, cx| {
        if ends_drag(&event.keystroke, cx) {
            cx.stop_propagation();
            // Deferred so every other interceptor still sees the drag and leaves the key alone.
            window.defer(cx, |window, cx| {
                cx.stop_active_drag(window);
                cx.set_global(Cancelled);
            });
        }
    })
    .detach();
}

pub fn ends_drag(keystroke: &Keystroke, cx: &App) -> bool {
    keystroke.key == "escape" && cx.has_active_drag()
}

pub fn cancelled(cx: &App) -> bool {
    cx.has_global::<Cancelled>()
}

pub fn pressed(cx: &mut App) {
    if cancelled(cx) {
        cx.remove_global::<Cancelled>();
    }
}
