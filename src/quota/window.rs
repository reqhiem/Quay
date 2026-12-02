//! The quota card in a small window of its own, for the global hotkey while Quay isn't focused.

use std::time::Duration;

use gpui_kit::component::{ActiveTheme as _, window_paddings};
use gpui_kit::*;

use super::QuotaSummary;

actions!(quota_window, [Close]);

const CONTEXT: &str = "QuotaWindow";
/// An X11 key grab blurs the window while the hotkey is held, then restores focus on release.
const BLUR_GRACE: Duration = Duration::from_millis(400);
/// The line `window_border` draws inside its shadow padding, on every side that has padding.
const FRAME: Pixels = px(1.);

pub fn init(cx: &mut App) {
    cx.bind_keys([KeyBinding::new("escape", Close, Some(CONTEXT))]);
}

struct QuotaWindow {
    quota: Entity<QuotaSummary>,
    focus: FocusHandle,
    _subscriptions: [Subscription; 2],
}

impl QuotaWindow {
    fn new(quota: Entity<QuotaSummary>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self {
            _subscriptions: [
                cx.observe(&quota, |_, _, cx| cx.notify()),
                cx.observe_window_activation(window, |_, window, cx| {
                    if !window.is_window_active() {
                        cx.spawn_in(window, async |this, cx| {
                            cx.background_executor().timer(BLUR_GRACE).await;
                            let _ = this.update_in(cx, |_, window, _| {
                                if !window.is_window_active() {
                                    window.remove_window();
                                }
                            });
                        })
                        .detach();
                    }
                }),
            ],
            quota,
            focus,
        }
    }
}

impl Render for QuotaWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .overflow_hidden()
            .bg(cx.theme().popover)
            .track_focus(&self.focus)
            .key_context(CONTEXT)
            .on_action(cx.listener(|_, _: &Close, window, _| window.remove_window()))
            .on_children_prepainted(|cards, window, _| {
                if let Some(card) = cards.first() {
                    fit(card.size, window);
                }
            })
            .child(self.quota.read(cx).card(cx))
    }
}

/// The card's height, from its padding, header, and per block a rule, a title and its rows.
/// Estimated at Medium for the open bounds, because the card hasn't been laid out yet; `fit`
/// corrects it from the first frame.
fn height(quota: &QuotaSummary) -> Pixels {
    let rows = quota.cache.active_entry().map_or(0, |entry| {
        entry
            .readings
            .iter()
            .map(|reading| reading.as_ref().map_or(0, |r| r.limits.len()))
            .sum()
    });
    px((160 + 24 * rows).min(720) as f32)
}

/// Both the open bounds and `Window::resize` take the outer size, so the client-side shadow
/// padding and frame are added to the card's size.
fn outer_size(card: Size<Pixels>, pad: Edges<Pixels>) -> Size<Pixels> {
    let side = |pad: Pixels| if pad > px(0.) { pad + FRAME } else { pad };
    card + size(
        side(pad.left) + side(pad.right),
        side(pad.top) + side(pad.bottom),
    )
}

/// Resizes the window to the laid-out card. Rounded up, as the window is whole pixels while text
/// heights in rem are not.
fn fit(card: Size<Pixels>, window: &mut Window) {
    let want = outer_size(card, window_paddings(window)).map(|side| side.ceil());
    let have = window.bounds().size;
    if (have.width - want.width).abs() > px(0.5) || (have.height - want.height).abs() > px(0.5) {
        window.resize(want);
    }
}

/// Opens the card centred where the platform allows (X11; Wayland compositors place it). On
/// Wayland the window takes focus only with an activation `token`.
pub fn open_window(
    quota: Entity<QuotaSummary>,
    token: Option<String>,
    cx: &mut App,
) -> Result<AnyWindowHandle, String> {
    let card = size(px(340.), height(quota.read(cx)));
    let guess = outer_size(card, Edges::all(crate::preferences::SHADOW));
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, guess, cx))),
        titlebar: None,
        app_id: Some(crate::APP_ID.into()),
        is_resizable: false,
        is_minimizable: false,
        window_decorations: Some(WindowDecorations::Client),
        ..Default::default()
    };
    gpui_kit::open_window(options, cx, |window, cx| {
        if let Some(token) = token {
            crate::activation::activate(window, &token);
        }
        cx.new(|cx| QuotaWindow::new(quota, window, cx))
    })
    .map(|(window, _)| window)
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::outer_size;
    use gpui_kit::{Edges, px, size};

    #[test]
    fn outer_size_adds_the_padding_and_frame_on_both_axes() {
        let card = size(px(340.), px(208.));
        assert_eq!(
            outer_size(card, Edges::all(px(20.))),
            size(px(382.), px(250.))
        );
    }

    #[test]
    fn outer_size_is_the_card_without_client_decorations() {
        let card = size(px(340.), px(208.));
        assert_eq!(outer_size(card, Edges::all(px(0.))), card);
    }
}
