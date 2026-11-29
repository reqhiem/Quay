mod project;
mod sidebar;
mod theme;
mod worktree;

use gpui_kit::component::{
    ActiveTheme as _, h_flex,
    status_bar::StatusBar,
    tab::{Tab, TabBar},
    v_flex,
};
use gpui_kit::*;

use project::{Host, Location, Project};
use sidebar::ProjectsSidebar;

struct Workspace {
    sidebar: Entity<ProjectsSidebar>,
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
                path: cwd,
            }],
        };
        Self {
            sidebar: cx.new(|cx| ProjectsSidebar::new(vec![project], window, cx)),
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
                            .child(div().flex_1().p_4().child("Tabs")),
                    )
                    .child(
                        v_flex()
                            .w_64()
                            .p_2()
                            .border_l_1()
                            .border_color(theme.border)
                            .child("Files"),
                    ),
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
