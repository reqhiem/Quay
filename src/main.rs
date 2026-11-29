mod project;
mod theme;
mod worktree;

use gpui_kit::component::{
    ActiveTheme as _, h_flex,
    sidebar::{Sidebar, SidebarMenu},
    status_bar::StatusBar,
    tab::{Tab, TabBar},
    v_flex,
};
use gpui_kit::*;

struct Workspace;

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
                    .child(Sidebar::<SidebarMenu>::new("projects").header("Projects"))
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
        .with_assets(gpui_kit::assets::Assets)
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
            gpui_kit::open_window(options, cx, |_, cx| cx.new(|_| Workspace))
                .expect("failed to open window");
        });
}
