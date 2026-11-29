mod files;
mod project;
mod sidebar;
mod terminal;
mod theme;
mod worktree;

use gpui_kit::component::{
    ActiveTheme as _, h_flex,
    status_bar::StatusBar,
    tab::{Tab, TabBar},
    v_flex,
};
use gpui_kit::*;

use files::FilesPanel;
use project::{Host, Location, Project};
use sidebar::{ProjectsSidebar, WorktreeSelected};
use terminal::TerminalView;

struct Workspace {
    sidebar: Entity<ProjectsSidebar>,
    terminal: Entity<TerminalView>,
    files: Entity<FilesPanel>,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        // ponytail: one project from the launch directory until projects are persisted.
        let cwd = std::env::current_dir().unwrap_or_else(|_| "/".into());
        let project = Project {
            name: cwd
                .file_name()
                .map_or("/".into(), |n| n.to_string_lossy().into_owned()),
            locations: vec![Location {
                host: Host::Local,
                path: cwd.clone(),
            }],
        };
        let sidebar = cx.new(|cx| ProjectsSidebar::new(vec![project], window, cx));
        let files = cx.new(|cx| FilesPanel::new(cwd.clone(), window, cx));
        let retarget = cx.subscribe(&sidebar, |this, _, event: &WorktreeSelected, cx| {
            if event.host() == &Host::Local {
                let path = event.path().to_path_buf();
                this.files
                    .update(cx, |files, cx| files.set_worktree(path, cx));
            }
        });
        Self {
            sidebar,
            terminal: cx.new(|cx| TerminalView::new(cwd, None, window, cx)),
            files,
            _subscriptions: vec![retarget],
        }
    }
}

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .child(self.sidebar.clone())
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(TabBar::new("tabs").child(Tab::new().label("Shell")))
                            .child(div().flex_1().min_h_0().child(self.terminal.clone())),
                    )
                    .child(self.files.clone()),
            )
            .child(StatusBar::new().left("No agents").right("0 tokens"))
    }
}

fn main() {
    application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(|cx| {
            gpui_kit::init(cx);
            theme::apply_theme(cx);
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
