use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, StyledExt as _,
    TitleBar, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    menu::DropdownMenu as _,
    notification::Notification,
    resizable::{ResizableState, h_resizable, resizable_panel},
    status_bar::StatusBar,
    tooltip::{Tooltip, TooltipDefaults},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::agent::Agent;
use crate::editor::{self, Choice, FileEvent, FileView, confirm};
use crate::files::{self, FilesPanel, OpenFile};
use crate::history::History;
use crate::new_tab::{self, Launch};
use crate::project::{self, Host, Location, Project};
use crate::quota::QuotaSummary;
use crate::sidebar::{ProjectsSidebar, WorktreeSelected};
use crate::teams::{self, Status, TeamsView};
use crate::terminal::{TerminalEvent, TerminalView};
use crate::usage::{self, Tracker, Usage};

actions!(
    workspace,
    [
        NewTab,
        SplitRight,
        SplitDown,
        ClosePane,
        ToggleSidebar,
        ToggleFiles,
        EndTeam
    ]
);

pub fn init(cx: &mut App) {
    TooltipDefaults::new()
        .with_show_delay(Duration::from_millis(400))
        .install(cx);
    crate::sidebar::init(cx);
    files::init(cx);
    editor::init(cx);
    cx.bind_keys([
        KeyBinding::new("ctrl-shift-t", NewTab, None),
        KeyBinding::new("ctrl-shift-d", SplitRight, None),
        KeyBinding::new("ctrl-shift-e", SplitDown, None),
        KeyBinding::new("ctrl-shift-w", ClosePane, None),
        KeyBinding::new("ctrl-shift-b", ToggleSidebar, None),
        KeyBinding::new("ctrl-shift-f", ToggleFiles, None),
        KeyBinding::new("ctrl-enter", EndTeam, None),
    ]);
}

mod dialogs;
mod layout;
mod pane;
mod pane_view;
mod status_bar;
mod tabs;
mod title_bar;

use layout::Layout;
use pane::Pane;
use pane_view::agent_tile;
pub(crate) use pane_view::{HEADER_HEIGHT, header_bar};
use tabs::{PaneTab, Tab};

type PaneId = usize;

pub struct Workspace {
    sidebar: Entity<ProjectsSidebar>,
    files: Entity<FilesPanel>,
    tabs: Vec<Tab>,
    active: usize,
    history: History<usize>,
    next_pane: PaneId,
    /// The worktree selected in the sidebar; new tabs and splits open here.
    // ponytail: local worktrees only; a remote selection keeps the last local one.
    cwd: PathBuf,
    sidebar_open: bool,
    files_open: bool,
    quota: Entity<QuotaSummary>,
    _usage: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let launch_dir = std::env::current_dir().unwrap_or_else(|_| "/".into());
        let mut projects = project::load();
        if projects.is_empty() {
            projects.push(Project::local(launch_dir.clone()));
        }
        // Start where the sidebar starts: the first project's first local location.
        let cwd = projects
            .iter()
            .flat_map(|p| &p.locations)
            .find(|l| l.host == Host::Local)
            .map_or(launch_dir, |l| l.path.clone());
        let sidebar = cx.new(|cx| ProjectsSidebar::new(projects, window, cx));
        let local = Location {
            host: Host::Local,
            path: cwd.clone(),
        };
        let files = cx.new(|cx| FilesPanel::new(local, window, cx));
        // Pane headers show the sidebar's branch names.
        let refresh = cx.observe(&sidebar, |_, _, cx| cx.notify());
        let retarget = cx.subscribe(&sidebar, |this, _, event: &WorktreeSelected, cx| {
            if event.host() == &Host::Local {
                this.cwd = event.path().to_path_buf();
            }
            let worktree = Location {
                host: event.host().clone(),
                path: event.path().to_path_buf(),
            };
            this.files
                .update(cx, |files, cx| files.set_worktree(worktree, cx));
        });
        let open = cx.subscribe_in(&files, window, |this, _, event: &OpenFile, window, cx| {
            this.open_file(event.0.clone(), window, cx)
        });
        // Alt+F4 and the window manager's close; the title bar's own button asks the same.
        let workspace = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            workspace
                .update(cx, |this, cx| this.request_close(window, cx))
                .unwrap_or(true)
        });
        let mut this = Self {
            sidebar,
            files,
            tabs: Vec::new(),
            active: 0,
            history: History::default(),
            next_pane: 0,
            cwd,
            sidebar_open: true,
            files_open: true,
            quota: cx.new(QuotaSummary::new),
            _usage: Self::watch_usage(cx),
            _subscriptions: vec![refresh, retarget, open],
        };
        this.new_shell_tab(window, cx);
        this
    }

    fn next_pane_id(&mut self) -> PaneId {
        self.next_pane += 1;
        self.next_pane - 1
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title_bar = self.title_bar(window, cx);
        let content = match &self.tabs[self.active] {
            Tab::Panes(tab) => self.render_layout(tab, &tab.layout, window, cx),
            Tab::File(tab) => tab.view.clone().into_any_element(),
        };
        let theme = cx.theme();
        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .on_action(cx.listener(|this, _: &NewTab, window, cx| this.new_tab_dialog(window, cx)))
            .on_action(cx.listener(|this, _: &SplitRight, window, cx| {
                this.split_shell(Axis::Horizontal, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SplitDown, window, cx| {
                this.split_shell(Axis::Vertical, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ClosePane, window, cx| {
                match this.tabs[this.active].panes() {
                    Some(tab) => this.close_pane(tab.focused, window, cx),
                    None => this.close_tab(this.active, window, cx),
                }
            }))
            .on_action(
                cx.listener(|this, _: &ToggleSidebar, window, cx| this.toggle_sidebar(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ToggleFiles, window, cx| this.toggle_files(window, cx)),
            )
            .child(title_bar)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .when(self.sidebar_open, |row| row.child(self.sidebar.clone()))
                    .child(div().flex_1().min_w_0().child(content))
                    .when(self.files_open, |row| row.child(self.files.clone())),
            )
            .child(self.status_bar(cx))
    }
}
