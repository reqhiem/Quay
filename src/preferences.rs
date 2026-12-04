//! The Preferences window: About, Appearance choices that apply live and persist, and Usage &
//! Stats.

mod stats;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, StyledExt as _, ThemeMode, TitleBar, h_flex, link::Link,
    v_flex, window_paddings,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::settings::{self, Appearance, InterfaceSize};
use crate::theme;
use stats::UsageStats;

actions!(
    preferences,
    [
        OpenPreferences,
        Close,
        Previous,
        Next,
        PageUp,
        PageDown,
        Top,
        Bottom
    ]
);

const CONTEXT: &str = "Preferences";
const REPO: &str = "https://github.com/reqhiem/Quay";

pub fn init(cx: &mut App) {
    let appearance = settings::load();
    theme::apply(appearance, cx);
    cx.set_global(appearance);
    cx.bind_keys([
        KeyBinding::new("ctrl-,", OpenPreferences, None),
        KeyBinding::new("escape", Close, Some(CONTEXT)),
        KeyBinding::new("ctrl-w", Close, Some(CONTEXT)),
        KeyBinding::new("up", Previous, Some(CONTEXT)),
        KeyBinding::new("left", Previous, Some(CONTEXT)),
        KeyBinding::new("down", Next, Some(CONTEXT)),
        KeyBinding::new("right", Next, Some(CONTEXT)),
        KeyBinding::new("pageup", PageUp, Some(CONTEXT)),
        KeyBinding::new("pagedown", PageDown, Some(CONTEXT)),
        KeyBinding::new("home", Top, Some(CONTEXT)),
        KeyBinding::new("end", Bottom, Some(CONTEXT)),
    ]);
    cx.on_action(|_: &OpenPreferences, cx| open(cx));
}

struct OpenWindow(AnyWindowHandle);

impl Global for OpenWindow {}

fn open(cx: &mut App) {
    if let Some(handle) = cx.try_global::<OpenWindow>().map(|open| open.0)
        && handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    {
        return;
    }
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            outer_size(size(SHADOW * 2., SHADOW * 2.), cx),
            cx,
        ))),
        titlebar: Some(TitlebarOptions {
            title: Some("Preferences".into()),
            ..TitleBar::title_bar_options()
        }),
        app_id: Some(crate::APP_ID.into()),
        is_resizable: false,
        is_minimizable: false,
        window_decorations: Some(WindowDecorations::Client),
        ..Default::default()
    };
    match gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| Preferences::new(window, cx))
    }) {
        Ok((handle, _)) => cx.set_global(OpenWindow(handle)),
        Err(e) => eprintln!("quay: failed to open preferences: {e}"),
    }
}

/// gpui-component's client-side shadow, the open-time guess for the padding `window_paddings` gives
/// once the window exists.
// ponytail: a window with server-side decorations opens 40 px larger, once; `fit` corrects it on
// the next size change.
#[cfg(target_os = "linux")]
pub(crate) const SHADOW: Pixels = px(20.);
#[cfg(not(target_os = "linux"))]
pub(crate) const SHADOW: Pixels = px(0.);

/// Both the open bounds and `Window::resize` take the outer size, so the padding is added here:
/// 640 × 440 inside it at Medium, growing with the interface size so the rows keep their layout.
fn outer_size(padding: Size<Pixels>, cx: &App) -> Size<Pixels> {
    let rem = cx.global::<Appearance>().size.rem();
    size(px(40. * rem), px(27.5 * rem)) + padding
}

fn fit(window: &mut Window, cx: &App) -> bool {
    let pad = window_paddings(window);
    let want = outer_size(size(pad.left + pad.right, pad.top + pad.bottom), cx);
    let have = window.bounds().size;
    let off =
        (have.width - want.width).abs() > px(1.) || (have.height - want.height).abs() > px(1.);
    if off {
        window.resize(want);
    }
    off
}

fn set(appearance: Appearance, cx: &mut App) {
    if *cx.global::<Appearance>() == appearance {
        return;
    }
    cx.set_global(appearance);
    theme::apply(appearance, cx);
    if let Err(e) = settings::save(appearance) {
        eprintln!("quay: failed to save settings: {e}");
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Section {
    About,
    Appearance,
    Usage,
}

impl Section {
    const ALL: [Self; 3] = [Self::About, Self::Appearance, Self::Usage];
}

struct Preferences {
    section: Section,
    nav: FocusHandle,
    theme: FocusHandle,
    size: FocusHandle,
    /// Made when first shown, so the history is only read once asked for.
    usage: Option<Entity<UsageStats>>,
    interface: InterfaceSize,
    _resize: Subscription,
    first_bounds: Option<Subscription>,
}

impl Preferences {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let nav = cx.focus_handle().tab_index(0).tab_stop(true);
        window.focus(&nav, cx);
        Self {
            section: Section::About,
            nav,
            theme: cx.focus_handle().tab_index(1).tab_stop(true),
            size: cx.focus_handle().tab_index(2).tab_stop(true),
            usage: None,
            interface: cx.global::<Appearance>().size,
            _resize: cx.observe_global_in::<Appearance>(window, |this, window, cx| {
                let interface = cx.global::<Appearance>().size;
                if std::mem::replace(&mut this.interface, interface) != interface {
                    fit(window, cx);
                }
            }),
            // ponytail: Muffin sometimes grows the window by the shadow right after it maps; correct
            // it once. Cause unknown (extents are set before map); drop this once found.
            first_bounds: Some(cx.observe_window_bounds(window, |this, window, cx| {
                if fit(window, cx) {
                    this.first_bounds = None;
                }
            })),
        }
    }

    /// Arrow keys move the focused list's selection, which for a choice applies it.
    fn step(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let current = *cx.global::<Appearance>();
        if self.nav.is_focused(window) {
            self.section = neighbour(&Section::ALL, self.section, forward);
            cx.notify();
        } else if self.theme.is_focused(window) {
            let mode = neighbour(&[ThemeMode::Dark, ThemeMode::Light], current.mode, forward);
            set(Appearance { mode, ..current }, cx);
        } else if self.size.is_focused(window) {
            let size = neighbour(&InterfaceSize::ALL, current.size, forward);
            set(Appearance { size, ..current }, cx);
        } else if let Some(usage) = self.shown_usage() {
            usage.update(cx, |usage, cx| usage.step(forward, window, cx));
        }
    }

    fn shown_usage(&self) -> Option<&Entity<UsageStats>> {
        self.usage
            .as_ref()
            .filter(|_| self.section == Section::Usage)
    }

    fn scroll(&self, pages: f32, cx: &mut App) {
        if let Some(usage) = self.shown_usage() {
            usage.update(cx, |usage, cx| usage.scroll(pages, cx));
        }
    }

    fn nav(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let ring = self.nav.is_focused(window) && window.last_input_was_keyboard();
        let items = [
            (Section::About, IconName::Info, "About"),
            (Section::Appearance, IconName::Palette, "Appearance"),
            (Section::Usage, IconName::ChartColumn, "Usage & Stats"),
        ];
        v_flex()
            .id("sections")
            .track_focus(&self.nav)
            .w(rems(11.25))
            .flex_shrink_0()
            .p_2()
            .gap_0p5()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.border)
            .children(items.map(|(section, icon, label)| {
                let selected = self.section == section;
                h_flex()
                    .id(label)
                    .h_7()
                    .px_2()
                    .gap_2()
                    .rounded_sm()
                    .border_1()
                    .border_color(transparent_black())
                    .text_sm()
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.list_hover))
                    .when(selected, |item| item.bg(theme.list_active).font_medium())
                    .when(selected && ring, |item| item.border_color(theme.ring))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.section = section;
                        cx.notify();
                    }))
                    .child(Icon::new(icon).small().text_color(theme.muted_foreground))
                    .child(label)
            }))
    }

    fn about(cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        v_flex()
            .flex_1()
            .items_center()
            .justify_center()
            .gap_2()
            .p_6()
            // Full-colour mark: Icon would tint it as a mask.
            .child(img("icons/app/quay.svg").size_16().mb_1())
            .child(div().text_xl().font_semibold().child("Quay"))
            .child(
                div()
                    .text_xs()
                    .font_family(theme.mono_font_family.clone())
                    .text_color(theme.muted_foreground)
                    .child(concat!("Version ", env!("CARGO_PKG_VERSION"))),
            )
            .child(
                Link::new("repo").href(REPO).child(
                    h_flex()
                        .gap_1()
                        .text_xs()
                        .child("github.com/reqhiem/Quay")
                        .child(Icon::new(IconName::ExternalLink).size_3p5()),
                ),
            )
    }

    fn appearance(&self, window: &Window, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let current = *cx.global::<Appearance>();
        let divider = || div().h_px().w_full().bg(theme.border);
        let modes = [
            (ThemeMode::Dark, "Dark", Some(IconName::Moon)),
            (ThemeMode::Light, "Light", Some(IconName::Sun)),
        ];
        let sizes = InterfaceSize::ALL.map(|size| (size, size.label(), None));
        let keyboard = window.last_input_was_keyboard();
        v_flex()
            .flex_1()
            .min_w_0()
            .gap_4()
            .p_6()
            .child(
                h_flex()
                    .h_7()
                    .text_base()
                    .font_semibold()
                    .child("Appearance"),
            )
            .child(divider())
            .child(row(
                "Theme",
                "Window, panels and terminal colours.",
                segmented(
                    "theme",
                    Some(&self.theme),
                    &modes,
                    current.mode,
                    keyboard && self.theme.is_focused(window),
                    cx,
                    move |mode, cx| set(Appearance { mode, ..current }, cx),
                )
                .w(rems(11.)),
                cx,
            ))
            .child(divider())
            .child(row(
                "Interface size",
                "Panels, tabs and menus. Terminal and editor text keep their size.",
                segmented(
                    "size",
                    Some(&self.size),
                    &sizes,
                    current.size,
                    keyboard && self.size.is_focused(window),
                    cx,
                    move |size, cx| set(Appearance { size, ..current }, cx),
                )
                .w(rems(15.)),
                cx,
            ))
    }
}

/// The option before or after `current`, stopping at either end.
fn neighbour<T: Copy + PartialEq>(all: &[T], current: T, forward: bool) -> T {
    let ix = all.iter().position(|&t| t == current).unwrap_or(0);
    all[if forward {
        (ix + 1).min(all.len() - 1)
    } else {
        ix.saturating_sub(1)
    }]
}

fn row(title: &str, help: &str, control: impl IntoElement, cx: &App) -> impl IntoElement {
    h_flex()
        .gap_4()
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(
                    div()
                        .text_sm()
                        .font_medium()
                        .whitespace_nowrap()
                        .child(title.to_string()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(help.to_string()),
                ),
        )
        .child(control)
}

/// Options that apply on click; arrow keys move focus and selection together.
pub(crate) fn segmented<T: Copy + PartialEq + 'static>(
    id: &'static str,
    focus: Option<&FocusHandle>,
    options: &[(T, &'static str, Option<IconName>)],
    selected: T,
    ring: bool,
    cx: &App,
    on_select: impl Fn(T, &mut App) + Clone + 'static,
) -> Stateful<Div> {
    let theme = cx.theme();
    h_flex()
        .id(id)
        .when_some(focus, |row, focus| row.track_focus(focus))
        .flex_shrink_0()
        .h_7()
        .p_0p5()
        .gap_0p5()
        .rounded_md()
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .children(options.iter().map(|&(value, label, icon)| {
            let on_select = on_select.clone();
            let active = value == selected;
            div()
                .id(label)
                .flex_1()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .gap_1p5()
                .rounded_sm()
                .border_1()
                .border_color(transparent_black())
                .text_xs()
                .font_medium()
                .cursor_pointer()
                .text_color(if active {
                    theme.foreground
                } else {
                    theme.muted_foreground
                })
                .when(!active, |segment| {
                    segment.hover(|style| style.bg(theme.list_hover))
                })
                .when(active, |segment| segment.bg(theme.list_active))
                .when(active && ring, |segment| segment.border_color(theme.ring))
                .on_click(move |_, _, cx| on_select(value, cx))
                .children(icon.map(|icon| Icon::new(icon).size_3p5()))
                .child(label)
        }))
}

impl Render for Preferences {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match self.section {
            Section::About => Self::about(cx).into_any_element(),
            Section::Appearance => self.appearance(window, cx).into_any_element(),
            Section::Usage => self
                .usage
                .get_or_insert_with(|| cx.new(|cx| UsageStats::new(self.nav.clone(), window, cx)))
                .clone()
                .into_any_element(),
        };
        let nav = self.nav(window, cx);
        let theme = cx.theme();
        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .key_context(CONTEXT)
            .on_action(cx.listener(|_, _: &Close, window, _| window.remove_window()))
            .on_action(cx.listener(|this, _: &Previous, window, cx| this.step(false, window, cx)))
            .on_action(cx.listener(|this, _: &Next, window, cx| this.step(true, window, cx)))
            .on_action(cx.listener(|this, _: &PageUp, _, cx| this.scroll(-1., cx)))
            .on_action(cx.listener(|this, _: &PageDown, _, cx| this.scroll(1., cx)))
            .on_action(cx.listener(|this, _: &Top, _, cx| this.scroll(f32::NEG_INFINITY, cx)))
            .on_action(cx.listener(|this, _: &Bottom, _, cx| this.scroll(f32::INFINITY, cx)))
            .child(
                TitleBar::new().h_8().pl_3().bg(theme.title_bar).child(
                    div()
                        .text_xs()
                        .font_medium()
                        .text_color(theme.muted_foreground)
                        .child("Preferences"),
                ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .child(nav)
                    .child(content),
            )
    }
}
