use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::component::{Theme, ThemeConfig, ThemeRegistry};
use gpui_kit::{App, SharedString};

use crate::settings::Appearance;

/// One mode's colours. Those gpui-kit's Theme has no field for are read through [`palette`].
pub struct Palette {
    /// Terminal ANSI palette: normal 0-7, bright 8-15.
    pub ansi: [u32; 16],
    pub icon_code: u32,
    pub icon_image: u32,
    pub icon_sheet: u32,
    pub text_subtle: u32,
    bg: u32,
    fg: u32,
    accent: u32,
    accent_hover: u32,
    accent_text: u32,
    on_accent: u32,
    sunken: u32,
    surface: u32,
    raised: u32,
    hover: u32,
    selected: u32,
    border: u32,
    border_strong: u32,
    text_muted: u32,
}

impl Palette {
    /// Git status colours the theme has no field for: added files, and edits staged in the index.
    pub fn status_added(&self) -> u32 {
        self.ansi[10]
    }

    pub fn status_staged(&self) -> u32 {
        self.ansi[6]
    }
}

const DARK: Palette = Palette {
    ansi: [
        0x121212, 0xC76156, 0x57C78A, 0xC8A35A, 0x5785C7, 0xC756A9, 0x57C7C3, 0xEEEDEB, //
        0x292929, 0xD22D1E, 0x1CA05A, 0xE5A01A, 0x1458B8, 0xA43787, 0x4D9989, 0xFFFFFF,
    ],
    icon_code: 0x7B95B6,
    icon_image: 0xA882AA,
    icon_sheet: 0x7BB0B4,
    text_subtle: 0x7D8890,
    bg: 0x1D2022,
    fg: 0xE4EEF5,
    accent: 0x6C96B4,
    accent_hover: 0x82A9C5,
    accent_text: 0x8DB3CF,
    on_accent: 0x101315,
    sunken: 0x16181A,
    surface: 0x24282B,
    raised: 0x2A2F33,
    hover: 0x33393E,
    selected: 0x263540,
    border: 0x2F3438,
    border_strong: 0x3D4449,
    text_muted: 0x93A0AA,
};

const LIGHT: Palette = Palette {
    ansi: [
        0x1B1F22, 0xB23F35, 0x23744A, 0x7C560A, 0x2D5FA3, 0x983A80, 0x196865, 0x69727B, //
        0x67737D, 0xC2352A, 0x1B7343, 0x9C6B00, 0x1458B8, 0xA43787, 0x2F7468, 0x8C959F,
    ],
    icon_code: 0x4C6C93,
    icon_image: 0x875B89,
    icon_sheet: 0x337C80,
    text_subtle: 0x5A6670,
    bg: 0xFAFBFC,
    fg: 0x1B1F22,
    accent: 0x3F6A88,
    accent_hover: 0x365C77,
    accent_text: 0x365F7D,
    on_accent: 0xFFFFFF,
    sunken: 0xF0F2F4,
    surface: 0xFFFFFF,
    raised: 0xFFFFFF,
    hover: 0xE4E8EC,
    selected: 0xD9E6F0,
    border: 0xDCE1E5,
    border_strong: 0xC3CAD0,
    text_muted: 0x55616A,
};

const SCRIM: u32 = 0x0B0D0E;
// ponytail: warn/error/info-subtle (dark #3E3C32, #3E3132, #303A42; light #F7F0DC, #F9E6E4,
// #E2ECF4) have no ThemeColor field; apply them where a banner or diff row needs them.

// Painters without an `App` at hand (the terminal grid, avatars) read the mode from here.
static LIGHT_MODE: AtomicBool = AtomicBool::new(false);

/// The active mode's palette.
pub fn palette() -> &'static Palette {
    if LIGHT_MODE.load(Ordering::Relaxed) {
        &LIGHT
    } else {
        &DARK
    }
}

const FONTS: [&[u8]; 7] = [
    include_bytes!("../assets/fonts/Geist-Regular.ttf"),
    include_bytes!("../assets/fonts/Geist-Italic.ttf"),
    include_bytes!("../assets/fonts/Geist-Medium.ttf"),
    include_bytes!("../assets/fonts/Geist-MediumItalic.ttf"),
    include_bytes!("../assets/fonts/Geist-SemiBold.ttf"),
    include_bytes!("../assets/fonts/GeistMono-Regular.ttf"),
    include_bytes!("../assets/fonts/GeistMono-Bold.ttf"),
];

fn hex(color: u32) -> Option<SharedString> {
    Some(format!("#{color:06X}").into())
}

pub fn load_fonts(cx: &mut App) {
    if let Err(err) = cx
        .text_system()
        .add_fonts(FONTS.iter().map(|f| (*f).into()).collect())
    {
        eprintln!("quay: failed to load bundled fonts: {err}");
    }
}

/// Single plug-in point for the product palette and interface size.
pub fn apply(appearance: Appearance, cx: &mut App) {
    let mode = appearance.mode;
    LIGHT_MODE.store(!mode.is_dark(), Ordering::Relaxed);
    let p = palette();
    Theme::change(mode, None, cx);

    // A config derives every unset hover/active/button/table field from these,
    // the same way a theme file does; assigning fields one by one would not.
    let mut config = ThemeConfig::default();
    config.name = "Quay Adeberry".into();
    config.mode = mode;
    config.font_size = Some(appearance.size.rem());
    // Without one, a mode switch keeps the previous mode's syntax colours.
    let registry = ThemeRegistry::global(cx);
    let default = if mode.is_dark() {
        registry.default_dark_theme()
    } else {
        registry.default_light_theme()
    };
    config.highlight = default.highlight.clone();
    config.font_family = Some("Geist".into());
    config.mono_font_family = Some("Geist Mono".into());

    let c = &mut config.colors;
    c.background = hex(p.bg);
    c.foreground = hex(p.fg);
    c.border = hex(p.border);
    c.input = hex(p.border_strong);
    c.muted = hex(p.raised);
    c.muted_foreground = hex(p.text_muted);
    c.secondary = hex(p.raised);
    c.secondary_hover = hex(p.hover);
    c.secondary_foreground = hex(p.fg);
    // `accent` is gpui-component's hover surface, not the brand color.
    c.accent = hex(p.hover);
    c.accent_foreground = hex(p.fg);
    c.primary = hex(p.accent);
    c.primary_hover = hex(p.accent_hover);
    c.primary_foreground = hex(p.on_accent);
    c.ring = hex(p.accent);
    c.link = hex(p.accent_text);
    c.link_hover = hex(p.accent_hover);
    c.list_highlight_foreground = hex(p.accent_text);
    c.list = hex(p.sunken);
    c.list_hover = hex(p.hover);
    c.list_active_border = hex(p.accent);
    c.popover = hex(p.raised);
    c.popover_foreground = hex(p.fg);
    c.sidebar = hex(p.sunken);
    // bg/surface: the sidebar cards.
    c.group_box = hex(p.surface);
    c.sidebar_foreground = hex(p.fg);
    c.sidebar_border = hex(p.border);
    c.sidebar_accent = hex(p.hover);
    c.sidebar_accent_foreground = hex(p.fg);
    c.sidebar_primary = hex(p.accent);
    c.sidebar_primary_foreground = hex(p.on_accent);
    c.title_bar = hex(p.sunken);
    c.title_bar_border = hex(p.border);
    c.status_bar = hex(p.sunken);
    c.status_bar_border = hex(p.border);
    c.tab_bar = hex(p.sunken);
    c.tab = hex(p.sunken);
    c.tab_bar_segmented = hex(p.surface);
    c.tab_active = hex(p.bg);
    c.tab_active_foreground = hex(p.fg);
    c.tab_foreground = hex(p.text_muted);
    c.scrollbar_thumb = hex(p.border_strong);
    c.scrollbar_thumb_hover = hex(p.text_subtle);
    c.skeleton = hex(p.raised);
    c.switch = hex(p.border_strong);
    c.switch_thumb = hex(p.fg);
    c.overlay = Some(format!("#{SCRIM:06X}B3").into());
    c.danger = hex(p.ansi[1]);
    c.success = hex(p.ansi[2]);
    c.warning = hex(p.ansi[3]);
    c.info = hex(p.accent);

    let config = Rc::new(config);
    Theme::update(cx, |theme| {
        theme.apply_config(&config);
        // apply_config clamps list_active to 20% alpha, which washes SELECTED out.
        theme.list_active = gpui_kit::rgb(p.selected).into();
        theme.table_active = theme.list_active;
    });
}

#[cfg(test)]
mod tests {
    use super::{DARK, LIGHT};

    /// WCAG 2 contrast ratio of two sRGB colours.
    fn contrast(a: u32, b: u32) -> f64 {
        let luminance = |c: u32| {
            let [r, g, b] = [16, 8, 0].map(|shift| {
                let v = f64::from((c >> shift) & 0xFF) / 255.0;
                if v <= 0.040_45 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            });
            0.2126 * r + 0.7152 * g + 0.0722 * b
        };
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn host_status_colours_should_reach_3_to_1_on_the_sidebar_in_both_modes() {
        for p in [&DARK, &LIGHT] {
            // success and warning, on the sidebar and on the hovered button.
            for fg in [p.ansi[2], p.ansi[3]] {
                for bg in [p.sunken, p.hover] {
                    let ratio = contrast(fg, bg);
                    assert!(ratio >= 3.0, "#{fg:06X} on #{bg:06X}: {ratio:.2}");
                }
            }
        }
    }
}
