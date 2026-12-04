use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, StyledExt as _,
    TitleBar, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    kbd::Kbd,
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
use crate::files::{self, DiffView, FileRequest, FilesPanel, OpenDiff, OpenFile};
use crate::history::History;
use crate::new_tab::{self, Launch};
use crate::ports::{HostAnswered, PortsSummary};
use crate::project::{self, Host, Location};
use crate::quota::QuotaSummary;
use crate::sidebar::{Disconnect, ProjectsSidebar, SleepFolder, WorktreeSelected, WorktreeStatus};
use crate::teams::{self, Status, TeamsView};
use crate::terminal::{TerminalEvent, TerminalView};
use crate::usage::{self, Request, Tracker, Usage, history};

actions!(
    workspace,
    [
        NewTab,
        SplitRight,
        SplitDown,
        ClosePane,
        KeepTabOpen,
        MoveTabLeft,
        MoveTabRight,
        ToggleSidebar,
        ToggleFiles,
        EndTeam,
        AddLocalFolder
    ]
);

pub fn init(cx: &mut App) {
    TooltipDefaults::new()
        .with_show_delay(Duration::from_millis(400))
        .install(cx);
    crate::sidebar::init(cx);
    files::init(cx);
    editor::init(cx);
    crate::quota::init(cx);
    cx.bind_keys([
        KeyBinding::new("ctrl-shift-t", NewTab, None),
        KeyBinding::new("ctrl-shift-d", SplitRight, None),
        KeyBinding::new("ctrl-shift-e", SplitDown, None),
        KeyBinding::new("ctrl-shift-w", ClosePane, None),
        KeyBinding::new("ctrl-shift-k", KeepTabOpen, None),
        KeyBinding::new("ctrl-shift-pageup", MoveTabLeft, None),
        KeyBinding::new("ctrl-shift-pagedown", MoveTabRight, None),
        KeyBinding::new("ctrl-shift-b", ToggleSidebar, None),
        KeyBinding::new("ctrl-shift-f", ToggleFiles, None),
        KeyBinding::new("ctrl-enter", EndTeam, None),
        // Only with no projects: elsewhere ^O belongs to the terminal and the editor.
        KeyBinding::new("ctrl-o", AddLocalFolder, Some("NoProjects")),
    ]);
}

mod dialogs;
mod empty;
mod file_ops;
mod layout;
mod pane;
mod pane_view;
mod saved;
mod status_bar;
mod tabs;
mod title_bar;

use layout::Layout;
use pane::{Pane, Unsaved, UsageWrite};
pub(crate) use pane_view::agent_tile;
pub(crate) use pane_view::{HEADER_HEIGHT, header_bar};
use saved::{SavedLayout, SavedPane, SavedSet, SavedTab};
use tabs::{PaneTab, Tab, TabSet};

type PaneId = usize;

pub struct Workspace {
    sidebar: Entity<ProjectsSidebar>,
    files: Entity<FilesPanel>,
    /// One tab strip per worktree, keyed like [`WorktreeSelected`]. Hidden sets keep running.
    // shortcut: a worktree deleted outside Quay keeps its set, unreachable until it is listed again.
    sets: HashMap<Location, TabSet>,
    pending: HashMap<Location, SavedSet>,
    written: Vec<SavedSet>,
    /// Hosts whose tmux server was swept of teams no tab will attach to.
    swept: HashSet<Host>,
    /// The worktree selected in the sidebar, whose tabs are shown; set only from its event.
    current: Option<Location>,
    next_pane: PaneId,
    /// Holds focus while no tab is shown, so the workspace's shortcuts keep working.
    focus: FocusHandle,
    sidebar_open: bool,
    files_open: bool,
    ports: Entity<PortsSummary>,
    quota: Entity<QuotaSummary>,
    /// The hotkey's floating card, if one is open; stale once it closes itself.
    quota_window: Option<AnyWindowHandle>,
    /// The last tab drag's ghost; see [`Workspace::dragged`].
    dragging: Option<WeakEntity<title_bar::TabGhost>>,
    /// Each pane's requests as last read, until sent to `usage_writer`.
    unsaved: Unsaved,
    usage_writer: mpsc::Sender<UsageWrite>,
    _usage: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let projects = project::load();
        let written = saved::load(&projects);
        let sidebar = cx.new(|cx| ProjectsSidebar::new(projects, window, cx));
        let files = cx.new(|cx| FilesPanel::new(window, cx));
        // Pane headers show the sidebar's branch names.
        let refresh = cx.observe(&sidebar, |_, _, cx| cx.notify());
        let select = cx.subscribe_in(
            &sidebar,
            window,
            |this, _, event: &WorktreeSelected, window, cx| {
                this.switch_worktree(event.0.clone(), window, cx)
            },
        );
        let sleep = cx.subscribe_in(
            &sidebar,
            window,
            |this, _, event: &SleepFolder, window, cx| {
                let doing = format!("Sleeping {}", event.name);
                this.sleep(vec![event.worktree.clone()], doing, None, window, cx)
            },
        );
        let disconnect = cx.subscribe_in(
            &sidebar,
            window,
            |this, _, event: &Disconnect, window, cx| {
                let doing = format!("Disconnecting {}", event.name);
                let location = Some(event.location.clone());
                this.sleep(event.worktrees.clone(), doing, location, window, cx)
            },
        );
        let open = cx.subscribe_in(&files, window, |this, _, event: &OpenFile, window, cx| {
            this.open_file(event.file.clone(), event.keep, window, cx)
        });
        let diff = cx.subscribe(&files, |this, _, event: &OpenDiff, cx| {
            this.open_diff(event.path.clone(), event.staged, cx)
        });
        let ports = cx.new(|_| PortsSummary::new());
        // The status bar's ports fetch spares the sidebar a probe of the same host.
        let answered = cx.subscribe(&ports, |this, _, event: &HostAnswered, cx| {
            this.sidebar
                .update(cx, |sidebar, cx| sidebar.host_answered(&event.0, cx))
        });
        let file_op = cx.subscribe_in(
            &files,
            window,
            |this, _, event: &FileRequest, window, cx| this.file_request(event, window, cx),
        );
        // Alt+F4 and the window manager's close; the title bar's own button asks the same.
        let workspace = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            workspace
                .update(cx, |this, cx| this.request_close(window, cx))
                .unwrap_or(true)
        });
        let quit = cx.on_app_quit(|this, cx| {
            this.save_tabs(cx);
            let live = this
                .all_tabs()
                .filter_map(Tab::panes)
                .flat_map(|tab| &tab.panes);
            let leaving = this.leaving(live, cx);
            let (done, written) = mpsc::channel();
            this.save_usage(leaving, Some(done));
            written.recv_timeout(Duration::from_secs(5)).ok();
            async {}
        });
        let mut this = Self {
            sidebar,
            files,
            sets: HashMap::new(),
            pending: written
                .iter()
                .map(|set| (set.worktree.clone(), set.clone()))
                .collect(),
            written,
            swept: HashSet::new(),
            current: None,
            next_pane: 0,
            focus: cx.focus_handle(),
            sidebar_open: true,
            files_open: true,
            ports,
            quota: cx.new(QuotaSummary::new),
            quota_window: None,
            dragging: None,
            unsaved: Unsaved::new(),
            usage_writer: pane::usage_writer(),
            _usage: Self::watch_usage(cx),
            _subscriptions: vec![
                refresh, select, sleep, disconnect, open, diff, file_op, quit, answered,
            ],
        };
        this.sweep(&Host::Local);
        // Worktrees asleep since the last run show so even when nothing is selected.
        this.sync_sidebar(cx);
        window.focus(&this.focus, cx);
        this
    }

    fn next_pane_id(&mut self) -> PaneId {
        self.next_pane += 1;
        self.next_pane - 1
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.apply_ratios(window, cx);
        let title_bar = self.title_bar(window, cx);
        let has_projects = self.sidebar.read(cx).has_projects();
        let content = match (self.active_tab(), &self.current) {
            (Some(Tab::Panes(tab)), _) => self.render_layout(tab, &tab.layout, window, cx),
            (Some(Tab::File(tab)), _) => tab.view.clone().into_any_element(),
            (Some(Tab::Diff(tab)), _) => tab.view.clone().into_any_element(),
            (None, Some(worktree)) => self.no_tabs(worktree, cx).into_any_element(),
            (None, None) if has_projects => self.no_selection(cx).into_any_element(),
            (None, None) => self.no_projects(cx).into_any_element(),
        };
        let no_tab = self.active_tab().is_none();
        let theme = cx.theme();
        v_flex()
            // Only while no tab can hold focus: a tracked root would take every click that
            // lands outside a focusable child, a pane's header included.
            .when(no_tab, |root| root.track_focus(&self.focus))
            .when(!has_projects, |root| root.key_context("NoProjects"))
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .capture_any_mouse_down(|_, _, cx| crate::drag::pressed(cx))
            .on_action(cx.listener(|this, _: &NewTab, window, cx| this.new_tab_dialog(window, cx)))
            .on_action(cx.listener(|this, _: &SplitRight, window, cx| {
                this.split_shell(Axis::Horizontal, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SplitDown, window, cx| {
                this.split_shell(Axis::Vertical, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &ClosePane, window, cx| this.close_focused(window, cx)),
            )
            .on_action(cx.listener(|this, _: &KeepTabOpen, _, cx| {
                if let Some(id) = this.active_tab().map(Tab::id) {
                    this.keep_tab(id, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &MoveTabLeft, _, cx| this.shift_tab(false, cx)))
            .on_action(cx.listener(|this, _: &MoveTabRight, _, cx| this.shift_tab(true, cx)))
            .on_action(
                cx.listener(|this, _: &ToggleSidebar, window, cx| this.toggle_sidebar(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ToggleFiles, window, cx| this.toggle_files(window, cx)),
            )
            .on_action(cx.listener(|this, _: &AddLocalFolder, window, cx| {
                this.sidebar
                    .update(cx, |sidebar, cx| sidebar.add_project(window, cx))
            }))
            .child(title_bar)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .when(self.sidebar_open, |row| row.child(self.sidebar.clone()))
                    .child(div().flex_1().min_w_0().child(content))
                    .when(self.files_open && self.current.is_some(), |row| {
                        row.child(self.files.clone())
                    }),
            )
            .child(self.status_bar(cx))
    }
}
