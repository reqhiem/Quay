use gpui_kit::component::ActiveTheme as _;
use gpui_kit::*;

use crate::theme::palette;

pub(super) const AVATAR_SLOTS: [usize; 4] = [4, 5, 6, 2];

pub(super) fn letter(name: &str) -> char {
    name.chars()
        .find(|c| c.is_alphanumeric())
        .and_then(|c| c.to_uppercase().next())
        .unwrap_or('#')
}

pub(super) fn color(name: &str) -> u32 {
    let hash = name.bytes().fold(0x811c9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x01000193)
    });
    palette().ansi[AVATAR_SLOTS[hash as usize % AVATAR_SLOTS.len()]]
}

#[derive(IntoElement)]
pub(super) struct Avatar {
    name: SharedString,
}

impl Avatar {
    pub(super) fn new(name: impl Into<SharedString>) -> Self {
        Self { name: name.into() }
    }
}

impl RenderOnce for Avatar {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        div()
            .size_4()
            .flex_shrink_0()
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center()
            .rounded_sm()
            .bg(rgb(color(&self.name)))
            .text_color(cx.theme().primary_foreground)
            .text_size(rems(0.6875))
            .line_height(px(16.))
            .font_weight(FontWeight::SEMIBOLD)
            .child(letter(&self.name).to_string())
    }
}
