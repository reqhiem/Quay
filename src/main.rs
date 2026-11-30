mod agent;
mod assets;
mod clipboard_image;
mod editor;
mod files;
mod history;
mod new_tab;
mod path_drop;
mod ports;
mod project;
mod quota;
mod sidebar;
mod teams;
mod terminal;
mod theme;
mod tmux;
mod usage;
mod workspace;
mod worktree;

use gpui_kit::component::TitleBar;
use gpui_kit::*;

use workspace::Workspace;

fn main() {
    application().with_assets(assets::Assets).run(|cx| {
        gpui_kit::init(cx);
        theme::apply_theme(cx);
        workspace::init(cx);
        let options = WindowOptions {
            // Matches StartupWMClass in quay.desktop so docks show the app icon.
            app_id: Some("quay".into()),
            titlebar: Some(TitlebarOptions {
                title: Some("Quay".into()),
                ..TitleBar::title_bar_options()
            }),
            // Quay draws its own title bar; gpui asks the compositor for server ones by default.
            window_decorations: Some(WindowDecorations::Client),
            ..TitleBar::window_options()
        };
        gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| Workspace::new(window, cx))
        })
        .expect("failed to open window");
    });
}
