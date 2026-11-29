use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::component::{
    ActiveTheme as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::*;

/// A label, whether it is destructive, and what it does once the dialog has closed.
pub(crate) type Choice = (&'static str, bool, Rc<dyn Fn(&mut Window, &mut App)>);

/// Asks before something that can't be undone. Enter never runs a choice: the dialog's focus
/// starts on its text, so Enter cancels, and only a click runs one.
pub(crate) fn confirm(
    window: &mut Window,
    cx: &mut App,
    title: SharedString,
    lines: Vec<SharedString>,
    choices: Vec<Choice>,
) {
    let focus = cx.focus_handle();
    let initial_focus = Cell::new(true);
    window.open_dialog(cx, move |modal, window, cx| {
        if initial_focus.replace(false) {
            focus.focus(window, cx);
        }
        let buttons = choices.iter().map(|(label, danger, run)| {
            let run = Rc::clone(run);
            let button = Button::new(*label)
                .label(*label)
                .on_click(move |_, window, cx| {
                    window.close_dialog(cx);
                    run(window, cx)
                });
            if *danger {
                button.danger()
            } else {
                button.primary()
            }
        });
        modal
            .title(title.clone())
            .close_button(false)
            .w(rems(26.).to_pixels(window.rem_size()))
            .child(
                v_flex()
                    .track_focus(&focus)
                    .text_color(cx.theme().muted_foreground)
                    .children(lines.clone()),
            )
            .footer(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("cancel")
                            .label("Cancel")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .children(buttons),
            )
    });
}
