mod agent;
mod assets;
mod editor;
mod files;
mod history;
mod instance;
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
    // Before gpui starts: it strips XDG_ACTIVATION_TOKEN from the environment.
    let path = instance::socket_path();
    let listener = match instance::claim(&path, &instance::focus_line()) {
        Ok(Some(listener)) => Some(listener),
        Ok(None) => return,
        Err(e) => {
            eprintln!("quay: single instance disabled: {e}");
            None
        }
    };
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
        let (window, _) = gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| Workspace::new(window, cx))
        })
        .expect("failed to open window");
        if let Some(listener) = listener {
            let requests = instance::serve(listener);
            cx.spawn(async move |cx| {
                while let Ok(command) = requests.recv().await {
                    match command {
                        // ponytail: gpui has no way to hand the forwarded token to its Wayland
                        // activation, so GNOME shows "Quay is ready" instead of raising the window.
                        instance::Command::Focus => {
                            let _ = window.update(cx, |_, window, _| window.activate_window());
                        }
                    }
                }
            })
            .detach();
            cx.on_app_quit(move |_| {
                let _ = std::fs::remove_file(&path);
                async {}
            })
            .detach();
        }
    });
}
