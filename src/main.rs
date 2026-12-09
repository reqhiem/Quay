mod activation;
mod agent;
mod assets;
mod browse;
mod clipboard_image;
mod crash_log;
mod drag;
mod editor;
mod files;
mod history;
mod hotkey;
mod instance;
mod new_tab;
mod path_drop;
mod ports;
mod preferences;
mod project;
mod quota;
mod settings;
mod sidebar;
mod teams;
mod terminal;
mod theme;
mod tmux;
mod usage;
mod workspace;
mod worktree;

use gpui_kit::component::{TitleBar, WindowExt as _, notification::Notification};
use gpui_kit::*;
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;
use signal_hook::low_level::emulate_default_handler;

use instance::Command;
use workspace::Workspace;

/// gpui's `app_id` (`WM_CLASS` on X11), the desktop file's name, and Quay's id at the portals,
/// which take only reverse-DNS ids.
const APP_ID: &str = "io.github.reqhiem.Quay";

fn main() {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == editor::PDF_WORKER)
    {
        editor::serve_pdf();
    }
    // The launcher's startup id is spent on Quay; a program Quay opens must not reuse it.
    // SAFETY: no other thread runs yet.
    unsafe { std::env::remove_var("DESKTOP_STARTUP_ID") };
    let path = instance::socket_path();
    let listener = match instance::claim(&path, &instance::request_line()) {
        Ok(Some(listener)) => Some(listener),
        Ok(None) => return,
        Err(e) => {
            eprintln!("quay: single instance disabled: {e}");
            None
        }
    };
    let crashed = crash_log::init();
    let quit = quit_signals();
    application().with_assets(assets::Assets).run(|cx| {
        gpui_kit::init(cx);
        theme::load_fonts(cx);
        preferences::init(cx);
        drag::init(cx);
        workspace::init(cx);
        let options = WindowOptions {
            app_id: Some(APP_ID.into()),
            // X11 only: Wayland takes the icon from the installed desktop file.
            icon: image::load_from_memory(include_bytes!("../assets/icons/app/quay-128.png"))
                .ok()
                .map(|icon| std::sync::Arc::new(icon.into_rgba8())),
            titlebar: Some(TitlebarOptions {
                title: Some("Quay".into()),
                ..TitleBar::title_bar_options()
            }),
            // Quay draws its own title bar; gpui asks the compositor for server ones by default.
            window_decorations: Some(WindowDecorations::Client),
            ..TitleBar::window_options()
        };
        let (window, workspace) = gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| Workspace::new(window, cx))
        })
        .expect("failed to open window");
        let (sender, requests) = async_channel::unbounded();
        if let Some(listener) = listener {
            instance::serve(listener, sender.clone());
            cx.on_app_quit(move |_| {
                let _ = std::fs::remove_file(&path);
                async {}
            })
            .detach();
        }
        cx.on_app_quit(|_| {
            quota::kill_running();
            crash_log::quit();
            async {}
        })
        .detach();
        cx.spawn(async move |cx| {
            if quit.recv().await.is_ok() {
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
        if let Some(log) = crashed {
            let message = format!(
                "Quay didn't close cleanly last time. Log: {}",
                log.display()
            );
            let _ = window.update(cx, |_, window, cx| {
                window.push_notification(Notification::error(message).autohide(false), cx)
            });
        }
        hotkey::start(cx.background_executor(), sender);
        cx.spawn(async move |cx| {
            while let Ok(command) = requests.recv().await {
                let _ = window.update(cx, |_, window, cx| match command {
                    Command::Focus(token) => {
                        if let Some(token) = token {
                            activation::activate(window, &token);
                        }
                        // Without a valid token, GNOME shows "Quay is ready" instead of raising.
                        window.activate_window();
                    }
                    Command::Quota { focused, token } => workspace.update(cx, |workspace, cx| {
                        workspace.toggle_quota(focused, token, window, cx)
                    }),
                    Command::Notice(message) => {
                        window.push_notification(Notification::error(message), cx)
                    }
                });
            }
        })
        .detach();
    });
}

/// Yields once on the first SIGTERM or SIGINT; another one ends Quay at once.
fn quit_signals() -> async_channel::Receiver<()> {
    let (sender, receiver) = async_channel::bounded(1);
    match Signals::new([SIGTERM, SIGINT]) {
        Ok(mut signals) => {
            std::thread::spawn(move || {
                for (n, signal) in signals.forever().enumerate() {
                    if n > 0 || sender.send_blocking(()).is_err() {
                        quota::kill_running();
                        let _ = emulate_default_handler(signal);
                    }
                }
            });
        }
        Err(e) => eprintln!("quay: SIGTERM won't quit cleanly: {e}"),
    }
    receiver
}

#[cfg(test)]
mod tests {
    use signal_hook::consts::SIGTERM;
    use signal_hook::low_level::raise;

    #[test]
    fn the_app_id_is_valid_for_the_portals() {
        assert!(super::APP_ID.parse::<ashpd::AppID>().is_ok());
    }

    #[test]
    fn the_desktop_file_is_named_and_classed_after_the_app_id() {
        let id = super::APP_ID;
        let file = format!("{}/assets/{id}.desktop", env!("CARGO_MANIFEST_DIR"));
        let entry = std::fs::read_to_string(file).unwrap();
        assert!(
            entry
                .lines()
                .any(|line| line == format!("StartupWMClass={id}"))
        );
    }

    #[test]
    fn the_first_signal_asks_to_quit() {
        let quit = super::quit_signals();
        raise(SIGTERM).unwrap();
        assert!(quit.recv_blocking().is_ok());
    }
}
