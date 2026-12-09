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

/// Where item `from` of `len` lands when dropped in `slot`, the gap before item `slot` (`len` is
/// after the last); `None` when it wouldn't move.
pub fn landing(len: usize, from: usize, slot: usize) -> Option<usize> {
    (from < len && slot <= len && slot != from && slot != from + 1)
        .then(|| if slot < from { slot } else { slot - 1 })
}

#[cfg(test)]
mod tests {
    use super::landing;

    #[test]
    fn landing_should_move_forward_to_the_slot_before() {
        assert_eq!(landing(4, 0, 3), Some(2));
    }

    #[test]
    fn landing_should_move_backward_to_the_slot() {
        assert_eq!(landing(4, 3, 1), Some(1));
    }

    #[test]
    fn landing_should_ignore_the_slots_around_the_tab() {
        assert_eq!((landing(4, 2, 2), landing(4, 2, 3)), (None, None));
    }

    #[test]
    fn landing_should_reach_the_first_and_last_slots() {
        assert_eq!((landing(4, 2, 0), landing(4, 1, 4)), (Some(0), Some(3)));
    }
}
