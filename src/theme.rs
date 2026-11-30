use std::rc::Rc;

use gpui_kit::component::{Theme, ThemeConfig, ThemeMode};
use gpui_kit::{App, SharedString};

/// Terminal ANSI palette: normal 0-7, bright 8-15.
pub const ANSI: [u32; 16] = [
    0x121212, 0xC76156, 0x57C78A, 0xC8A35A, 0x5785C7, 0xC756A9, 0x57C7C3, 0xEEEDEB, //
    0x292929, 0xD22D1E, 0x1CA05A, 0xE5A01A, 0x1458B8, 0xA43787, 0x4D9989, 0xFFFFFF,
];

/// Git status colours the theme has no field for: added files, and edits staged in the index.
pub const STATUS_ADDED: u32 = ANSI[10];
pub const STATUS_STAGED: u32 = ANSI[6];

pub const ICON_CODE: u32 = 0x7B95B6;
pub const ICON_IMAGE: u32 = 0xA882AA;
pub const ICON_SHEET: u32 = 0x7BB0B4;

const BG: u32 = 0x1D2022;
const FG: u32 = 0xE4EEF5;
const ACCENT: u32 = 0x6C96B4;
const ACCENT_HOVER: u32 = 0x82A9C5;
const ACCENT_TEXT: u32 = 0x8DB3CF;
const ON_ACCENT: u32 = 0x101315;
const SUNKEN: u32 = 0x16181A;
const SURFACE: u32 = 0x24282B;
const RAISED: u32 = 0x2A2F33;
const HOVER: u32 = 0x33393E;
const SELECTED: u32 = 0x263540;
const SCRIM: u32 = 0x0B0D0E;
const BORDER: u32 = 0x2F3438;
const BORDER_STRONG: u32 = 0x3D4449;
const TEXT_MUTED: u32 = 0x93A0AA;
pub const TEXT_SUBTLE: u32 = 0x7D8890;
// ponytail: warn/error/info-subtle (#3E3C32, #3E3132, #303A42) have no ThemeColor field;
// apply them where a banner or diff row needs them.

const FONTS: [&[u8]; 5] = [
    include_bytes!("../assets/fonts/Geist-Regular.ttf"),
    include_bytes!("../assets/fonts/Geist-Medium.ttf"),
    include_bytes!("../assets/fonts/Geist-SemiBold.ttf"),
    include_bytes!("../assets/fonts/GeistMono-Regular.ttf"),
    include_bytes!("../assets/fonts/GeistMono-Bold.ttf"),
];

fn hex(color: u32) -> Option<SharedString> {
    Some(format!("#{color:06X}").into())
}

/// Single plug-in point for the product palette and fonts.
pub fn apply_theme(cx: &mut App) {
    if let Err(err) = cx
        .text_system()
        .add_fonts(FONTS.iter().map(|f| (*f).into()).collect())
    {
        eprintln!("quay: failed to load bundled fonts: {err}");
    }

    Theme::change(ThemeMode::Dark, None, cx);

    // A config derives every unset hover/active/button/table field from these,
    // the same way a theme file does; assigning fields one by one would not.
    let mut config = ThemeConfig::default();
    config.name = "Quay Adeberry".into();
    config.mode = ThemeMode::Dark;
    config.font_family = Some("Geist".into());
    config.mono_font_family = Some("Geist Mono".into());

    let c = &mut config.colors;
    c.background = hex(BG);
    c.foreground = hex(FG);
    c.border = hex(BORDER);
    c.input = hex(BORDER_STRONG);
    c.muted = hex(RAISED);
    c.muted_foreground = hex(TEXT_MUTED);
    c.secondary = hex(RAISED);
    c.secondary_hover = hex(HOVER);
    c.secondary_foreground = hex(FG);
    // `accent` is gpui-component's hover surface, not the brand color.
    c.accent = hex(HOVER);
    c.accent_foreground = hex(FG);
    c.primary = hex(ACCENT);
    c.primary_hover = hex(ACCENT_HOVER);
    c.primary_foreground = hex(ON_ACCENT);
    c.ring = hex(ACCENT);
    c.link = hex(ACCENT_TEXT);
    c.link_hover = hex(ACCENT_HOVER);
    c.list_highlight_foreground = hex(ACCENT_TEXT);
    c.list = hex(SUNKEN);
    c.list_hover = hex(HOVER);
    c.list_active_border = hex(ACCENT);
    c.popover = hex(RAISED);
    c.popover_foreground = hex(FG);
    c.sidebar = hex(SUNKEN);
    // bg/surface: the sidebar cards.
    c.group_box = hex(SURFACE);
    c.sidebar_foreground = hex(FG);
    c.sidebar_border = hex(BORDER);
    c.sidebar_accent = hex(HOVER);
    c.sidebar_accent_foreground = hex(FG);
    c.sidebar_primary = hex(ACCENT);
    c.sidebar_primary_foreground = hex(ON_ACCENT);
    c.title_bar = hex(SUNKEN);
    c.title_bar_border = hex(BORDER);
    c.status_bar = hex(SUNKEN);
    c.status_bar_border = hex(BORDER);
    c.tab_bar = hex(SUNKEN);
    c.tab = hex(SUNKEN);
    c.tab_bar_segmented = hex(SURFACE);
    c.tab_active = hex(BG);
    c.tab_active_foreground = hex(FG);
    c.tab_foreground = hex(TEXT_MUTED);
    c.scrollbar_thumb = hex(BORDER_STRONG);
    c.scrollbar_thumb_hover = hex(TEXT_SUBTLE);
    c.skeleton = hex(RAISED);
    c.switch = hex(BORDER_STRONG);
    c.switch_thumb = hex(FG);
    c.overlay = Some(format!("#{SCRIM:06X}B3").into());
    c.danger = hex(ANSI[1]);
    c.success = hex(ANSI[2]);
    c.warning = hex(ANSI[3]);
    c.info = hex(ACCENT);

    let config = Rc::new(config);
    Theme::update(cx, |theme| {
        theme.apply_config(&config);
        // apply_config clamps list_active to 20% alpha, which washes SELECTED out.
        theme.list_active = gpui_kit::rgb(SELECTED).into();
        theme.table_active = theme.list_active;
    });
}
