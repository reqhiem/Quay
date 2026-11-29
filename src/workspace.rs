use std::path::PathBuf;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    status_bar::StatusBar,
    tab::{Tab as TabItem, TabBar},
    v_flex,
};
use gpui_kit::*;

use crate::files::FilesPanel;
use crate::project::{Host, Location, Project};
use crate::sidebar::{ProjectsSidebar, WorktreeSelected};
use crate::terminal::TerminalView;

struct Tab {
    title: SharedString,
    pane: Entity<TerminalView>,
}

pub struct Workspace {
    sidebar: Entity<ProjectsSidebar>,
    files: Entity<FilesPanel>,
    tabs: Vec<Tab>,
    active: usize,
    // ponytail: the launch directory stands in for the current project until projects are persisted.
    cwd: PathBuf,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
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
        let mut this = Self {
            sidebar,
            files,
            tabs: Vec::new(),
            active: 0,
            cwd,
            _subscriptions: vec![retarget],
        };
        this.new_shell_tab(window, cx);
        this
    }

    /// Opens a tab running `command` (`None` = the user's shell) and activates it.
    pub fn open_tab(
        &mut self,
        title: SharedString,
        cwd: PathBuf,
        command: Option<Vec<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The new terminal takes focus itself.
        let pane = cx.new(|cx| TerminalView::new(cwd, command, window, cx));
        self.tabs.push(Tab { title, pane });
        self.active = self.tabs.len() - 1;
        cx.notify();
    }

    fn new_shell_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_tab("Shell".into(), self.cwd.clone(), None, window, cx);
    }

    fn focus_active(&self, window: &mut Window, cx: &mut Context<Self>) {
        // A hidden terminal that kept focus would keep eating keystrokes.
        let focus = self.tabs[self.active].pane.focus_handle(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    fn select_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix < self.tabs.len() {
            self.active = ix;
            self.focus_active(window, cx);
        }
    }

    fn close_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.tabs.len() {
            return;
        }
        self.tabs.remove(ix);
        // ponytail: closing the last tab opens a fresh shell instead of an empty state.
        if self.tabs.is_empty() {
            self.new_shell_tab(window, cx);
        }
        if ix < self.active {
            self.active -= 1;
        }
        self.active = self.active.min(self.tabs.len() - 1);
        self.focus_active(window, cx);
    }

    fn tab_bar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let muted = cx.theme().muted_foreground;
        TabBar::new("tabs")
            .selected_index(self.active)
            .children(self.tabs.iter().enumerate().map(|(ix, tab)| {
                TabItem::new()
                    .label(tab.title.clone())
                    .suffix(
                        div()
                            .id(("close-tab", ix))
                            .child(Icon::new(IconName::Close).size_3().text_color(muted))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.close_tab(ix, window, cx);
                            })),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_tab(ix, window, cx);
                    }))
            }))
            .suffix(
                Button::new("new-tab")
                    .icon(IconName::Plus)
                    .ghost()
                    .xsmall()
                    .on_click(cx.listener(|this, _, window, cx| this.new_shell_tab(window, cx))),
            )
    }
}

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_bar = self.tab_bar(cx);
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
                        v_flex().flex_1().min_w_0().child(tab_bar).child(
                            div()
                                .flex_1()
                                .min_h_0()
                                .child(self.tabs[self.active].pane.clone()),
                        ),
                    )
                    .child(self.files.clone()),
            )
            .child(StatusBar::new().left("No agents").right("0 tokens"))
    }
}
