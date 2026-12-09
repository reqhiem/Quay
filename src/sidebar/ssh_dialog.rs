use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::forms::SshFormClosed;
use super::*;
use crate::browse::{self, BrowseError, Folders, LIST_TIMEOUT};
use crate::project::{has_folder, host_choices, ssh_aliases, ssh_location, valid_host};
use crate::worktree::SshFailure;

actions!(
    add_ssh,
    [
        AddLocation,
        HostNext,
        HostPrev,
        HostPick,
        HostEscape,
        PathEscape,
        ListNext,
        ListPrev,
        ListOpen,
        ListUp
    ]
);

const CONTEXT: &str = "AddSshDialog";
const HOST: &str = "AddSshHost";
const PATH: &str = "AddSshPath";
const LIST_CONTEXT: &str = "AddSshList";
const MENU_ROWS: usize = 8;
const ROW: Pixels = px(26.);
const LIST: Pixels = px(242.);
const ELIDE_AT: usize = 20;

pub(super) fn init(cx: &mut App) {
    let host = format!("{HOST} > Input");
    let path = format!("{PATH} > Input");
    cx.bind_keys([
        KeyBinding::new("ctrl-enter", AddLocation, Some(CONTEXT)),
        KeyBinding::new(
            "ctrl-enter",
            AddLocation,
            Some(&format!("{CONTEXT} > Input")),
        ),
        KeyBinding::new("down", HostNext, Some(&host)),
        KeyBinding::new("up", HostPrev, Some(&host)),
        KeyBinding::new("enter", HostPick, Some(&host)),
        KeyBinding::new("escape", HostEscape, Some(&host)),
        KeyBinding::new("escape", PathEscape, Some(&path)),
        KeyBinding::new("down", ListNext, Some(LIST_CONTEXT)),
        KeyBinding::new("up", ListPrev, Some(LIST_CONTEXT)),
        KeyBinding::new("enter", ListOpen, Some(LIST_CONTEXT)),
        KeyBinding::new("backspace", ListUp, Some(LIST_CONTEXT)),
    ]);
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MenuItem {
    dest: String,
    /// Typed by the user and in neither the SSH config nor a project.
    typed: bool,
}

/// The hosts matching `typed`, then `typed` itself when it is a usable host nobody lists.
fn menu_items(hosts: &[String], typed: &str) -> Vec<MenuItem> {
    let typed = typed.trim();
    let needle = typed.to_lowercase();
    let mut items: Vec<MenuItem> = hosts
        .iter()
        .filter(|host| host.to_lowercase().contains(&needle))
        .map(|dest| MenuItem {
            dest: dest.clone(),
            typed: false,
        })
        .collect();
    if valid_host(typed) && !hosts.iter().any(|host| host == typed) {
        items.push(MenuItem {
            dest: typed.to_owned(),
            typed: true,
        });
    }
    items
}

/// `path` shortened to its first and last folders when it is long.
fn elide(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    match parts.as_slice() {
        [first, .., last] if path.chars().count() > ELIDE_AT => format!("/{first}/…/{last}"),
        _ => path.to_owned(),
    }
}

struct Failure {
    error: BrowseError,
    /// What was being opened, which Retry opens again.
    path: String,
    dest: String,
}

enum Row {
    Up,
    Folder(String),
}

pub(super) struct SshBrowser {
    existing: Vec<Location>,
    hosts: Vec<String>,
    host_input: Entity<InputState>,
    path_input: Entity<InputState>,
    list_focus: FocusHandle,
    cancel_focus: FocusHandle,
    add_focus: FocusHandle,
    list_scroll: ScrollHandle,
    menu_scroll: ScrollHandle,
    host: Option<String>,
    /// The highlighted row while the host list is open.
    menu: Option<usize>,
    listed: Option<Folders>,
    home: Option<PathBuf>,
    /// The path being listed.
    loading: Option<String>,
    failed: Option<Failure>,
    duplicate: Option<String>,
    selected: Option<usize>,
    cancel: Arc<AtomicBool>,
    listing: Option<Task<()>>,
    _subscriptions: [Subscription; 2],
}

impl EventEmitter<SshFormClosed> for SshBrowser {}

impl Drop for SshBrowser {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl SshBrowser {
    pub(super) fn new(
        existing: Vec<Location>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let used: Vec<String> = existing
            .iter()
            .filter_map(|location| match &location.host {
                Host::Ssh(dest) => Some(dest.clone()),
                Host::Local => None,
            })
            .collect();
        let hosts = host_choices(ssh_aliases(), used.iter().map(String::as_str));
        let host_input = cx.new(|cx| InputState::new(window, cx).placeholder("user@host or alias"));
        let path_input = cx.new(|cx| InputState::new(window, cx).placeholder("Pick a host first"));
        let on_host = cx.subscribe_in(
            &host_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let typed = this.typed_host(cx);
                    if this.host.clone().unwrap_or_default() != typed {
                        this.menu = Some(0);
                    }
                    cx.notify();
                }
                InputEvent::Blur if this.menu.is_some() => this.close_menu(window, cx),
                _ => {}
            },
        );
        let on_path = cx.subscribe_in(
            &path_input,
            window,
            |this, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.menu = None;
                    cx.notify();
                }
                InputEvent::Focus if this.menu.is_some() => this.close_menu(window, cx),
                InputEvent::PressEnter {
                    secondary: false, ..
                } => {
                    let typed = input.read(cx).value().trim().to_owned();
                    this.open(typed, window, cx);
                }
                _ => {}
            },
        );
        Self {
            existing,
            hosts,
            host_input,
            path_input,
            list_focus: cx.focus_handle().tab_stop(true),
            cancel_focus: cx.focus_handle().tab_stop(true),
            add_focus: cx.focus_handle().tab_stop(true),
            list_scroll: ScrollHandle::new(),
            menu_scroll: ScrollHandle::new(),
            host: None,
            menu: None,
            listed: None,
            home: None,
            loading: None,
            failed: None,
            duplicate: None,
            selected: None,
            cancel: Arc::new(AtomicBool::new(false)),
            listing: None,
            _subscriptions: [on_host, on_path],
        }
    }

    pub(super) fn host_focus(&self, cx: &App) -> FocusHandle {
        self.host_input.read(cx).focus_handle(cx)
    }

    fn typed_host(&self, cx: &App) -> String {
        self.host_input.read(cx).value().trim().to_owned()
    }

    fn items(&self, cx: &App) -> Vec<MenuItem> {
        menu_items(&self.hosts, &self.typed_host(cx))
    }

    fn open_menu(&mut self, cx: &mut Context<Self>) {
        if self.menu.is_none() {
            self.menu = Some(0);
            cx.notify();
        }
    }

    fn move_menu(&mut self, down: bool, cx: &mut Context<Self>) {
        let last = self.items(cx).len().saturating_sub(1);
        let at = self.menu.unwrap_or(0);
        let ix = if down {
            (at + 1).min(last)
        } else {
            at.saturating_sub(1)
        };
        self.menu = Some(ix);
        self.menu_scroll.scroll_to_item(ix);
        cx.notify();
    }

    fn close_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        let shown = self.host.clone().unwrap_or_default();
        self.host_input
            .update(cx, |input, cx| input.set_value(shown, window, cx));
        cx.notify();
    }

    fn pick_host(&mut self, dest: String, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        self.host_input
            .update(cx, |input, cx| input.set_value(dest.clone(), window, cx));
        self.list_focus.focus(window, cx);
        if self.host.as_ref() == Some(&dest) {
            return;
        }
        self.host = Some(dest);
        self.listed = None;
        self.home = None;
        self.path_input
            .update(cx, |input, cx| input.set_value("~", window, cx));
        self.open("~".into(), window, cx);
    }

    fn open(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dest) = self.host.clone() else {
            return;
        };
        self.cancel.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = cancel.clone();
        self.loading = Some(path.clone());
        self.failed = None;
        self.duplicate = None;
        self.selected = None;
        cx.notify();
        let (listed_dest, listed_path) = (dest.clone(), path.clone());
        let task = cx.background_spawn(async move {
            browse::list_folders(&listed_dest, &listed_path, &cancel)
        });
        self.listing = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.listed_result(dest, path, result, window, cx)
            })
            .ok();
        }));
    }

    fn listed_result(
        &mut self,
        dest: String,
        path: String,
        result: Result<Folders, BrowseError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(result, Err(BrowseError::Cancelled)) {
            return;
        }
        self.loading = None;
        match result {
            Ok(folders) => {
                if path == "~" && self.home.is_none() {
                    self.home = Some(folders.path.clone());
                }
                let shown = folders.path.to_string_lossy().into_owned();
                self.path_input
                    .update(cx, |input, cx| input.set_value(shown, window, cx));
                self.listed = Some(folders);
                self.list_scroll.set_offset(point(px(0.), px(0.)));
            }
            Err(error) => self.failed = Some(Failure { error, path, dest }),
        }
        cx.notify();
    }

    fn retry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(failure) = self.failed.take() {
            self.open(failure.path, window, cx);
        }
    }

    fn has_up(&self) -> bool {
        self.listed
            .as_ref()
            .is_some_and(|listed| listed.path.parent().is_some())
    }

    fn row(&self, ix: usize) -> Option<Row> {
        let listed = self.listed.as_ref()?;
        if self.has_up() {
            return match ix {
                0 => Some(Row::Up),
                _ => listed.names.get(ix - 1).cloned().map(Row::Folder),
            };
        }
        listed.names.get(ix).cloned().map(Row::Folder)
    }

    fn row_count(&self) -> usize {
        self.listed
            .as_ref()
            .map_or(0, |listed| listed.names.len() + usize::from(self.has_up()))
    }

    fn open_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(row), Some(listed)) = (self.row(ix), self.listed.as_ref()) else {
            return;
        };
        let path = match row {
            Row::Up => listed.path.parent().map(Path::to_path_buf),
            Row::Folder(name) => Some(listed.path.join(name)),
        };
        if let Some(path) = path {
            self.open(path.to_string_lossy().into_owned(), window, cx);
        }
    }

    fn go_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_up() {
            self.open_row(0, window, cx);
        }
    }

    fn select(&mut self, ix: Option<usize>, cx: &mut Context<Self>) {
        self.selected = ix;
        self.duplicate = None;
        if let Some(ix) = ix {
            self.list_scroll.scroll_to_item(ix);
        }
        cx.notify();
    }

    fn move_selection(&mut self, down: bool, cx: &mut Context<Self>) {
        let count = self.row_count();
        if count == 0 {
            return;
        }
        let ix = match (self.selected, down) {
            (None, true) => 0,
            (None, false) => count - 1,
            (Some(at), true) => (at + 1).min(count - 1),
            (Some(at), false) => at.saturating_sub(1),
        };
        self.select(Some(ix), cx);
    }

    /// The folder Add location saves: the selected one, else the one shown; never "..".
    fn target(&self) -> Option<PathBuf> {
        let listed = self.listed.as_ref()?;
        match self.selected.and_then(|ix| self.row(ix)) {
            Some(Row::Folder(name)) => Some(listed.path.join(name)),
            _ => Some(listed.path.clone()),
        }
    }

    /// Whether Folder holds a path that hasn't been opened.
    fn unopened(&self, cx: &App) -> bool {
        let typed = self.path_input.read(cx).value();
        self.listed
            .as_ref()
            .is_some_and(|listed| Path::new(typed.trim()) != listed.path)
    }

    fn can_add(&self, cx: &App) -> bool {
        self.listed.is_some() && self.loading.is_none() && !self.unopened(cx)
    }

    fn add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_add(cx) {
            return;
        }
        let (Some(host), Some(path)) = (self.host.clone(), self.target()) else {
            return;
        };
        let path = path.to_string_lossy().into_owned();
        let home = self.home.clone().unwrap_or_else(|| PathBuf::from("~"));
        let location = ssh_location(&host, &path, &self.existing).and_then(|location| {
            if has_folder(&self.existing, &location, &home) {
                Err(format!("This project already has {host}:{path}."))
            } else {
                Ok(location)
            }
        });
        match location {
            Ok(location) => {
                window.close_dialog(cx);
                cx.emit(SshFormClosed {
                    added: Some(location),
                });
            }
            Err(message) => {
                self.duplicate = Some(message);
                cx.notify();
            }
        }
    }

    /// Enter reaches the dialog's own confirm action before a focused button sees it.
    pub(super) fn press_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.cancel_focus.is_focused(window) {
            window.close_dialog(cx);
        } else if self.add_focus.is_focused(window) {
            self.add(window, cx);
        }
    }

    fn host_next(&mut self, cx: &mut Context<Self>) {
        if self.menu.is_none() {
            self.open_menu(cx);
        } else {
            self.move_menu(true, cx);
        }
    }

    fn host_pick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let items = self.items(cx);
        match self.menu.and_then(|ix| items.get(ix)) {
            Some(item) => self.pick_host(item.dest.clone(), window, cx),
            None => cx.propagate(),
        }
    }

    fn host_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu.is_some() {
            self.close_menu(window, cx);
        } else {
            cx.propagate();
        }
    }

    /// Puts back the listed path over one that was typed and not opened.
    fn path_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(listed) = self.listed.as_ref().filter(|_| self.unopened(cx)) else {
            return cx.propagate();
        };
        let shown = listed.path.to_string_lossy().into_owned();
        self.failed = self.failed.take().filter(|f| f.path == shown);
        self.path_input
            .update(cx, |input, cx| input.set_value(shown, window, cx));
        cx.notify();
    }

    fn list_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.selected {
            Some(ix) => self.open_row(ix, window, cx),
            None => cx.propagate(),
        }
    }

    fn status(&self, cx: &App) -> Option<String> {
        let host = self.host.as_deref()?;
        if let Some(path) = &self.loading {
            return Some(if self.listed.is_none() && path == "~" {
                format!("Connecting to {host}…")
            } else {
                format!("Listing {path}…")
            });
        }
        let typed = self.path_input.read(cx).value();
        if self.unopened(cx) {
            return Some(format!("Press Enter to open {}", typed.trim()));
        }
        self.target()
            .map(|path| format!("Adds {host}:{}", path.display()))
    }
}

impl Render for SshBrowser {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let (muted, danger, border, ring) = (
            theme.muted_foreground,
            theme.danger,
            theme.border,
            theme.ring,
        );
        let mono = theme.mono_font_family.clone();
        let label = |text: &'static str| {
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(muted)
                .child(text)
        };
        let connecting = self.host.is_some() && self.listed.is_none() && self.loading.is_some();
        let unopened = self.unopened(cx);
        let field_failed = unopened && self.failed.is_some();
        let list_focused = self.list_focus.is_focused(window);
        let status = self.status(cx);
        let can_add = self.can_add(cx);

        let host_field = v_flex()
            .relative()
            .gap_1p5()
            .child(label("Host"))
            .child(
                div()
                    .font_family(mono.clone())
                    .key_context(HOST)
                    .on_action(cx.listener(|this, _: &HostNext, _, cx| this.host_next(cx)))
                    .on_action(cx.listener(|this, _: &HostPrev, _, cx| this.move_menu(false, cx)))
                    .on_action(
                        cx.listener(|this, _: &HostPick, window, cx| this.host_pick(window, cx)),
                    )
                    .on_action(
                        cx.listener(|this, _: &HostEscape, window, cx| {
                            this.host_escape(window, cx)
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.open_menu(cx)),
                    )
                    .child(
                        Input::new(&self.host_input)
                            .prefix(Icon::new(IconName::Server).size_3p5())
                            .suffix(Icon::new(IconName::ChevronDown).size_3p5()),
                    ),
            )
            .when(self.menu.is_some(), |this| {
                this.child(
                    deferred(self.render_menu(&mono, cx))
                        .with_priority(gpui_kit::base::POPUP_PRIORITY),
                )
            });

        let folder_field = v_flex().gap_1p5().child(label("Folder")).child(
            div()
                .font_family(mono.clone())
                .rounded_md()
                .border_1()
                .border_color(if field_failed {
                    danger
                } else {
                    gpui::transparent_black()
                })
                .key_context(PATH)
                .on_action(
                    cx.listener(|this, _: &PathEscape, window, cx| this.path_escape(window, cx)),
                )
                .child(
                    Input::new(&self.path_input)
                        .prefix(Icon::new(IconName::Folder).size_3p5())
                        .disabled(self.host.is_none() || connecting),
                ),
        );

        let banner = self.render_banner(cx);
        let body = if connecting || (self.loading.is_some() && self.listed.is_none()) {
            Self::render_skeleton().into_any_element()
        } else if self.listed.is_none() && self.failed.is_none() {
            empty_state(
                "No host picked",
                "Pick a host above to browse its folders.",
                cx,
            )
        } else {
            self.render_rows(&mono, window, cx)
        };

        let list = v_flex()
            .id("ssh-folders")
            .track_focus(&self.list_focus)
            .h(LIST)
            .flex_none()
            .overflow_hidden()
            .rounded_md()
            .border_1()
            .border_color(if list_focused && self.selected.is_none() {
                ring
            } else {
                border
            })
            .key_context(LIST_CONTEXT)
            .on_action(cx.listener(|this, _: &ListNext, _, cx| this.move_selection(true, cx)))
            .on_action(cx.listener(|this, _: &ListPrev, _, cx| this.move_selection(false, cx)))
            .on_action(cx.listener(|this, _: &ListOpen, window, cx| this.list_open(window, cx)))
            .on_action(cx.listener(|this, _: &ListUp, window, cx| this.go_up(window, cx)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    if this.menu.is_some() {
                        this.close_menu(window, cx);
                    }
                    this.list_focus.focus(window, cx);
                }),
            )
            .children(banner)
            .child(body);

        let footer = h_flex()
            .gap_2()
            .items_center()
            .child(
                div()
                    .id("ssh-target")
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_family(mono)
                    .text_size(rems(0.6875))
                    .text_color(muted)
                    .when_some(status.clone(), |this, status| {
                        let full = status.clone();
                        let elided = elide_status(&status);
                        this.child(elided)
                            .tooltip(move |window, cx| Tooltip::new(full.clone()).build(window, cx))
                    }),
            )
            .child(
                Button::new("add-ssh-cancel")
                    .track_focus(&self.cancel_focus)
                    .label("Cancel")
                    .on_click(|_, window, cx| window.close_dialog(cx)),
            )
            .child(
                Button::new("add-ssh-submit")
                    .track_focus(&self.add_focus)
                    .primary()
                    .disabled(!can_add)
                    .label("Add location")
                    .child(
                        div()
                            .font_family(theme.mono_font_family.clone())
                            .text_size(rems(0.6875))
                            .opacity(0.7)
                            .child("Ctrl+Enter"),
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.add(window, cx))),
            );

        v_flex()
            .key_context(CONTEXT)
            .on_action(cx.listener(|this, _: &AddLocation, window, cx| this.add(window, cx)))
            .gap_3()
            .text_size(rems(0.8125))
            .child(host_field)
            .child(folder_field)
            .child(list)
            .child(footer)
    }
}

impl SshBrowser {
    fn render_menu(&self, mono: &SharedString, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let items = self.items(cx);
        let current = self.host.clone();
        let rows: Vec<AnyElement> = items
            .iter()
            .enumerate()
            .map(|(ix, item)| {
                let dest = item.dest.clone();
                h_flex()
                    .id(ElementId::from(format!("ssh-host:{}", item.dest)))
                    .h(ROW)
                    .flex_none()
                    .px_2()
                    .gap_2()
                    .items_center()
                    .rounded_sm()
                    .when(self.menu == Some(ix), |row| row.bg(theme.list_active))
                    .hover(|row| row.bg(theme.list_hover))
                    .child(Icon::new(IconName::Server).size_3p5())
                    .child(div().flex_1().truncate().child(item.dest.clone()))
                    .when(item.typed, |row| {
                        row.child(
                            div()
                                .font_family(theme.font_family.clone())
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("not in your SSH config"),
                        )
                    })
                    .when(current.as_ref() == Some(&item.dest), |row| {
                        row.child(Icon::new(IconName::Check).size_3p5())
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.pick_host(dest.clone(), window, cx)
                    }))
                    .into_any_element()
            })
            .collect();
        v_flex()
            .id("ssh-hosts")
            .track_scroll(&self.menu_scroll)
            .absolute()
            .top(px(56.))
            .left_0()
            .right_0()
            .max_h(ROW * MENU_ROWS as f32 + px(8.))
            .overflow_y_scroll()
            .p_1()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .shadow_md()
            .occlude()
            .font_family(mono.clone())
            .when(rows.is_empty(), |menu| {
                menu.child(
                    div()
                        .p_2()
                        .font_family(theme.font_family.clone())
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(
                            "No hosts in ~/.ssh/config or in your projects. Type user@host or an alias.",
                        ),
                )
            })
            .children(rows)
    }

    fn render_banner(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme().clone();
        let mut banner = Vec::new();
        if let Some(message) = &self.duplicate {
            banner.push(callout(
                "ssh-duplicate",
                theme.danger,
                message.clone(),
                None,
                None,
                cx,
            ));
        }
        if let Some(failure) = &self.failed {
            let Failure { error, path, dest } = failure;
            let (tone, title, detail, retry) = match error {
                BrowseError::Ssh(e) => {
                    let (state, detail) = match e.failure {
                        SshFailure::Unreachable => ("Unreachable", None),
                        SshFailure::AuthFailed => ("Authentication failed", None),
                        SshFailure::HostKey => (
                            "Host key not confirmed",
                            Some(format!("Run ssh {dest} in a terminal to confirm it.")),
                        ),
                    };
                    (theme.warning, format!("{state} · {dest}"), detail, true)
                }
                BrowseError::Timeout => (
                    theme.warning,
                    format!("Timed out after {} s · {path}", LIST_TIMEOUT.as_secs()),
                    None,
                    true,
                ),
                BrowseError::Denied => (
                    theme.danger,
                    format!("Permission denied · {path}"),
                    None,
                    false,
                ),
                BrowseError::NotFound => (theme.danger, format!("Not found · {path}"), None, false),
                BrowseError::NotAFolder => {
                    (theme.danger, format!("Not a folder · {path}"), None, false)
                }
                BrowseError::Other(message) => (
                    theme.danger,
                    format!("Couldn't list · {path}"),
                    Some(message.clone()).filter(|m| !m.is_empty()),
                    false,
                ),
                BrowseError::Cancelled => return banner,
            };
            banner.push(callout(
                "ssh-failure",
                tone,
                title,
                detail,
                retry.then(|| {
                    Button::new("ssh-retry")
                        .ghost()
                        .xsmall()
                        .icon(IconName::RefreshCw)
                        .label("Retry")
                        .on_click(cx.listener(|this, _, window, cx| this.retry(window, cx)))
                }),
                cx,
            ));
        }
        if self.listed.as_ref().is_some_and(|listed| listed.truncated) {
            banner.push(
                div()
                    .p_1()
                    .child(Alert::info(
                        "ssh-cap",
                        "Only the first 2,000 entries were read, so some folders may be missing. Type a path to open one.",
                    ))
                    .into_any_element(),
            );
        }
        banner
    }

    fn render_skeleton() -> impl IntoElement {
        v_flex().p_2().gap_2().children(
            [140., 90., 170., 120., 100., 150., 80.]
                .into_iter()
                .map(|w| Skeleton::new().h(px(12.)).w(px(w))),
        )
    }

    fn render_rows(
        &self,
        mono: &SharedString,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(listed) = &self.listed else {
            return div().into_any_element();
        };
        if listed.names.is_empty() {
            let name = listed
                .path
                .file_name()
                .map_or_else(|| "/".into(), |name| name.to_string_lossy().into_owned());
            let up = self
                .has_up()
                .then(|| self.row_element(0, Row::Up, mono, window, cx));
            return v_flex()
                .size_full()
                .children(up)
                .child(empty_state(
                    format!("No folders in {name}"),
                    "Files aren't listed. Add location adds this folder.",
                    cx,
                ))
                .into_any_element();
        }
        let rows: Vec<AnyElement> = (0..self.row_count())
            .filter_map(|ix| {
                self.row(ix)
                    .map(|row| self.row_element(ix, row, mono, window, cx))
            })
            .collect();
        v_flex()
            .id("ssh-rows")
            .flex_1()
            .min_h_0()
            .p_1()
            .overflow_y_scroll()
            .track_scroll(&self.list_scroll)
            .children(rows)
            .into_any_element()
    }

    fn row_element(
        &self,
        ix: usize,
        row: Row,
        mono: &SharedString,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let (id, icon, name, aria) = match &row {
            Row::Up => (
                "ssh-up".to_owned(),
                IconName::MoveUp,
                "..".to_owned(),
                "Parent folder".to_owned(),
            ),
            Row::Folder(name) => (
                format!("ssh-dir:{name}"),
                IconName::Folder,
                name.clone(),
                format!("Folder, {name}"),
            ),
        };
        let selected = self.selected == Some(ix);
        let focused = self.list_focus.is_focused(window);
        h_flex()
            .id(ElementId::from(id))
            .h(ROW)
            .flex_none()
            .px_2()
            .gap_2()
            .items_center()
            .rounded_sm()
            .border_1()
            .border_color(gpui::transparent_black())
            .when(selected, |row| {
                row.bg(theme.list_active)
                    .when(focused, |row| row.border_color(theme.ring))
            })
            .hover(|row| row.bg(theme.list_hover))
            .aria_label(aria)
            .child(
                Icon::new(icon)
                    .size_3p5()
                    .text_color(theme.muted_foreground),
            )
            .child(
                div()
                    .flex_1()
                    .truncate()
                    .font_family(mono.clone())
                    .child(name),
            )
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                if this.menu.is_some() {
                    this.close_menu(window, cx);
                }
                this.list_focus.focus(window, cx);
                if event.click_count() >= 2 {
                    this.open_row(ix, window, cx);
                } else {
                    this.select(Some(ix), cx);
                }
            }))
            .into_any_element()
    }
}

fn elide_status(status: &str) -> String {
    match status.split_once(':') {
        Some((prefix, path)) if prefix.starts_with("Adds ") => format!("{prefix}:{}", elide(path)),
        _ => status.to_owned(),
    }
}

fn empty_state(
    title: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    cx: &App,
) -> AnyElement {
    let muted = cx.theme().muted_foreground;
    v_flex()
        .flex_1()
        .items_center()
        .justify_center()
        .gap_1()
        .text_xs()
        .text_color(muted)
        .child(div().font_weight(FontWeight::MEDIUM).child(title.into()))
        .child(detail.into())
        .into_any_element()
}

fn callout(
    id: &'static str,
    tone: Hsla,
    title: String,
    detail: Option<String>,
    action: Option<Button>,
    cx: &App,
) -> AnyElement {
    let icon = if tone == cx.theme().danger {
        IconName::ShieldAlert
    } else {
        IconName::TriangleAlert
    };
    div()
        .p_1()
        .child(
            h_flex()
                .id(id)
                .gap_2()
                .p_2()
                .items_center()
                .rounded_md()
                .border_1()
                .border_color(tone.opacity(0.4))
                .bg(tone.opacity(0.12))
                .child(Icon::new(icon).size_3p5().text_color(tone))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .child(div().child(title))
                        .children(detail.map(|detail| div().child(detail))),
                )
                .children(action),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{MenuItem, elide, elide_status, menu_items};

    fn hosts() -> Vec<String> {
        ["devbox", "dev-gpu", "build-01"].map(String::from).to_vec()
    }

    fn dests(items: Vec<MenuItem>) -> Vec<String> {
        items.into_iter().map(|item| item.dest).collect()
    }

    #[test]
    fn menu_items_should_filter_hosts_by_substring_and_offer_an_unlisted_typed_one() {
        let items = menu_items(&hosts(), "dev");
        assert_eq!(dests(items.clone()), ["devbox", "dev-gpu", "dev"]);
        assert_eq!(items.iter().filter(|item| item.typed).count(), 1);
        assert_eq!(dests(menu_items(&hosts(), "DEVB")), ["devbox", "DEVB"]);
    }

    #[test]
    fn menu_items_should_not_repeat_a_host_that_is_typed_exactly() {
        let items = menu_items(&hosts(), "devbox");
        assert_eq!(dests(items), ["devbox"]);
    }

    #[test]
    fn menu_items_should_list_every_host_for_an_empty_query_and_none_for_an_unusable_one() {
        assert_eq!(menu_items(&hosts(), "  ").len(), 3);
        assert!(menu_items(&hosts(), "-oProxyCommand=x").is_empty());
        assert!(menu_items(&hosts(), "a b").is_empty());
        assert!(menu_items(&[], "").is_empty());
    }

    #[test]
    fn elide_should_keep_the_first_and_last_folders_of_a_long_path() {
        let long = "/srv/clients/acme/archive/2024/q3-reporting/exports";
        assert_eq!(elide(long), "/srv/…/exports");
        assert_eq!(elide("/home/dev/projects"), "/home/dev/projects");
        assert_eq!(elide("/"), "/");
    }

    #[test]
    fn elide_status_should_shorten_only_the_path_of_an_adds_line() {
        let status = "Adds devbox:/srv/clients/acme/archive/2024/q3-reporting/exports";
        assert_eq!(elide_status(status), "Adds devbox:/srv/…/exports");
        assert_eq!(elide_status("Listing /a:b…"), "Listing /a:b…");
    }
}
