mod agent;
mod assets;
mod files;
mod new_tab;
mod project;
mod sidebar;
mod terminal;
mod theme;
mod workspace;
mod worktree;

use gpui_kit::*;

use workspace::Workspace;

fn main() {
    application().with_assets(assets::Assets).run(|cx| {
        gpui_kit::init(cx);
        theme::apply_theme(cx);
        workspace::init(cx);
        let options = WindowOptions {
            titlebar: Some(TitlebarOptions {
                title: Some("Quay".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| Workspace::new(window, cx))
        })
        .expect("failed to open window");
    });
}
