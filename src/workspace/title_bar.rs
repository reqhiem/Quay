use super::tabs::landing;
use super::*;
use crate::files::{icon_color, icon_for};
use crate::path_drop::drag_label;
use crate::sidebar;

/// TitleBar's start padding; the controls take it off the sidebar width to end at its edge.
const INSET: Rems = rems(0.5);

impl Workspace {
    /// Tab `ix` of the selected worktree.
    fn tab(
        &self,
        ix: usize,
        item: &Tab,
        active: bool,
        preview: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        // The tab in front shows its own panes' headers.
        let waiting = !active
            && item
                .panes()
                .is_some_and(|tab| tab.panes.values().any(|p| p.waiting(window, cx)));
        let id = item.id();
        let (mark, label, a11y): (_, SharedString, SharedString) = match item {
            Tab::Panes(tab) => (
                Mark::Agent(tab.agent),
                tab.agent.label().into(),
                tab.agent.label().into(),
            ),
            Tab::File(tab) => {
                let view = tab.view.read(cx);
                let file = view.file();
                let name = file
                    .path
                    .file_name()
                    .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                // Figma: a remote file is read-only and says where it lives.
                let (icon, label) = match &file.host {
                    Host::Ssh(dest) => (IconName::Lock, format!("{name} · {dest}")),
                    Host::Local if view.is_dirty() => {
                        (icon_for(&name, false, false), format!("{name} ●"))
                    }
                    Host::Local => (icon_for(&name, false, false), name.clone()),
                };
                let a11y = if preview {
                    format!("{name}, preview")
                } else {
                    label.clone()
                };
                (Mark::Icon(icon), label.into(), a11y.into())
            }
            Tab::Diff(tab) => {
                let view = tab.view.read(cx);
                let file = view.file();
                let name = file.path.file_name().unwrap_or_default().to_string_lossy();
                let label: SharedString = view.label().into();
                (
                    Mark::Icon(icon_for(&name, false, false)),
                    label.clone(),
                    label,
                )
            }
        };
        let many = self.set().is_some_and(|set| set.tabs.len() > 1);
        let dragged = self.dragged(cx);
        let workspace = cx.weak_entity();
        h_flex()
            .id(("tab", id))
            .role(Role::Tab)
            .relative()
            .h_full()
            .min_w_0()
            .gap_2()
            .pl_3()
            .pr_2()
            .border_r_1()
            .group("tab")
            .text_size(rems(0.8125))
            .map(|tab| {
                if active {
                    tab.bg(theme.background).font_medium()
                } else {
                    let hover = theme.list_hover;
                    tab.text_color(theme.muted_foreground)
                        .hover(move |tab| tab.bg(hover))
                }
            })
            .when(dragged == Some(ix), |tab| tab.opacity(0.4))
            // Keeps the title bar from turning a click, or a drag, into a window move.
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                cx.stop_propagation();
                this.select_tab(ix, window, cx);
                if event.click_count() > 1 {
                    this.keep_tab(id, cx);
                }
            }))
            // A slip released before the strip redraws with its drop zones lands here.
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    if this.dragged(cx) == Some(ix) {
                        this.drop_tab(id, Some(ix), ix, window, cx);
                    }
                }),
            )
            .when(many, |tab| {
                let label = label.clone();
                tab.on_drag(DraggedTab(id), move |_, offset, _, cx| {
                    let label = label.clone();
                    let ghost = cx.new(|_| TabGhost {
                        id,
                        offset,
                        mark,
                        label,
                        preview,
                    });
                    workspace
                        .update(cx, |this, _| this.dragging = Some(ghost.downgrade()))
                        .ok();
                    ghost
                })
            })
            .when(preview, |tab| {
                tab.tooltip(|window, cx| {
                    Tooltip::new("Preview · double-click to keep open")
                        .action(&KeepTabOpen, None)
                        .build(window, cx)
                })
            })
            .aria_label(a11y)
            // The divider sits in the (clear) border as a child: gpui paints a border over the
            // children, and the drop line has to paint over the divider.
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .right(px(-1.))
                    .w(px(1.))
                    .bg(theme.border),
            )
            .children(face(mark, label, preview, cx))
            .when(waiting, |row| {
                row.child(
                    div()
                        .size(rems(0.4375))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(theme.warning),
                )
            })
            .child(
                div()
                    .id(("close-tab", item.id()))
                    .flex_shrink_0()
                    // A press here only closes: no tab drag, no window move.
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .when(!active, |close| {
                        close
                            .invisible()
                            .group_hover("tab", |close| close.visible())
                    })
                    .child(
                        Icon::new(IconName::Close)
                            .size_3p5()
                            .text_color(theme.muted_foreground),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.close_tab(ix, window, cx);
                    })),
            )
            // Each half takes the slot on its side. Figma puts slot n's line on tab n-1's
            // trailing 2px, so the left half reaches back over it; insets start inside the border.
            .when_some(dragged, |tab, from| {
                let half = || div().absolute().top_0().bottom_0();
                let lead = if ix == 0 { px(0.) } else { px(-2.) };
                tab.child(self.drop_slot(
                    half().left(lead).right(relative(0.5)).border_l_2(),
                    from,
                    Some(ix),
                    ix,
                    cx,
                ))
                .child(self.drop_slot(
                    half().left(relative(0.5)).right(px(-1.)).border_r_2(),
                    from,
                    Some(ix),
                    ix + 1,
                    cx,
                ))
            })
    }

    /// The selected worktree's tab being dragged, by index.
    fn dragged(&self, cx: &App) -> Option<usize> {
        // gpui has no drag-end event, but the ghost lives exactly as long as its drag.
        let ghost = self.dragging.as_ref()?.upgrade()?;
        let id = ghost.read(cx).id;
        let set = self.set().filter(|_| cx.has_active_drag())?;
        set.tabs.iter().position(|tab| tab.id() == id)
    }

    /// Makes `zone`, on a half of tab `on`, drop the tab dragged `from` into `slot`, its border
    /// lit as the insertion line unless the drop wouldn't move the tab.
    fn drop_slot(
        &self,
        zone: Div,
        from: usize,
        on: Option<usize>,
        slot: usize,
        cx: &Context<Self>,
    ) -> Div {
        let ring = cx.theme().ring;
        let len = self.set().map_or(0, |set| set.tabs.len());
        zone.when(landing(len, from, slot).is_some(), |zone| {
            zone.drag_over::<DraggedTab>(move |style, _, _, _| style.border_color(ring))
        })
        .on_drop(cx.listener(move |this, tab: &DraggedTab, window, cx| {
            this.drop_tab(tab.0, on, slot, window, cx)
        }))
    }

    /// One 32px row per Figma: logo, menu, sidebar toggle, tabs, new tab, drag space,
    /// files toggle, then the window controls TitleBar adds.
    pub(super) fn title_bar(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let pane = self
            .active_tab()
            .map_or_else(|| self.focus.clone(), |tab| tab.focus_handle(cx));
        let tabs: Vec<_> = self.set().map_or_else(Vec::new, |set| {
            set.tabs
                .iter()
                .enumerate()
                .map(|(ix, tab)| {
                    let preview = set.preview == Some(tab.id());
                    self.tab(ix, tab, ix == set.active, preview, window, cx)
                })
                .collect()
        });
        let (can_back, can_forward) = self.set().map_or((false, false), |set| {
            (set.history.can_go_back(), set.history.can_go_forward())
        });
        let previewing = self
            .set()
            .is_some_and(|set| set.preview.is_some() && set.preview == set.active().map(Tab::id));
        let (can_left, can_right) = self.set().map_or((false, false), |set| {
            (set.active > 0, set.active + 1 < set.tabs.len())
        });
        let tab_count = self.set().map_or(0, |set| set.tabs.len());
        let dragged = self.dragged(cx);
        let no_worktree = self.current.is_none();
        let files_open = self.files_open && !no_worktree;
        let theme = cx.theme();
        // Figma's toggled fill is the selection colour, not gpui-kit's pressed grey.
        let toggled = theme.list_active;
        let icon_button =
            |id: &'static str, icon: IconName| Button::new(id).icon(icon).ghost().small().size_7();
        TitleBar::new()
            .on_close_window(cx.listener(|this, _, window, cx| {
                if this.request_close(window, cx) {
                    window.remove_window();
                }
            }))
            // gpui-kit's bar is 34px with a gradient and 12px inset; Figma's is a flat 32px with 8px.
            .h_8()
            .pl(INSET)
            .bg(theme.title_bar)
            .child(
                // Absolute so the tabs' width can't push TitleBar's non-shrinking bar, and the
                // window controls with it, off screen; tabs shrink, then clip.
                // ponytail: no tab scrolling, so with very many tabs the last ones are cut off.
                h_flex()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_0p5()
                            .when(self.sidebar_open, |group| group.w(sidebar::WIDTH - INSET))
                            // Full-colour mark: Icon would tint it as a mask.
                            .child(img("icons/app/quay.svg").size(rems(1.125)).flex_shrink_0())
                            .child(
                                icon_button("menu", IconName::Ellipsis)
                                    .ml_2()
                                    .tooltip("More actions")
                                    .dropdown_menu(move |menu, _, _| {
                                        menu.action_context(pane.clone())
                                            .menu_with_icon(
                                                "New tab",
                                                IconName::Plus,
                                                Box::new(NewTab),
                                            )
                                            .menu_with_icon(
                                                "Split right",
                                                IconName::Columns2,
                                                Box::new(SplitRight),
                                            )
                                            .menu_with_icon(
                                                "Split down",
                                                IconName::Rows2,
                                                Box::new(SplitDown),
                                            )
                                            .separator()
                                            .menu_with_icon_and_disabled(
                                                "Keep tab open",
                                                IconName::Pin,
                                                Box::new(KeepTabOpen),
                                                !previewing,
                                            )
                                            .menu_with_icon_and_disabled(
                                                "Move tab left",
                                                IconName::MoveLeft,
                                                Box::new(MoveTabLeft),
                                                !can_left,
                                            )
                                            .menu_with_icon_and_disabled(
                                                "Move tab right",
                                                IconName::MoveRight,
                                                Box::new(MoveTabRight),
                                                !can_right,
                                            )
                                            .menu_with_icon(
                                                "Close pane",
                                                IconName::Close,
                                                Box::new(ClosePane),
                                            )
                                            .separator()
                                            .menu_with_icon(
                                                "Preferences…",
                                                IconName::Settings,
                                                Box::new(crate::preferences::OpenPreferences),
                                            )
                                    }),
                            )
                            .child(
                                icon_button("toggle-sidebar", IconName::PanelLeft)
                                    .tooltip_with_action(
                                        if self.sidebar_open {
                                            "Hide sidebar"
                                        } else {
                                            "Show sidebar"
                                        },
                                        &ToggleSidebar,
                                        None,
                                    )
                                    .selected(self.sidebar_open)
                                    .when(self.sidebar_open, |button| button.bg(toggled))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_sidebar(window, cx)
                                    })),
                            )
                            .child(
                                icon_button("go-back", IconName::ArrowLeft)
                                    .ml_2()
                                    .tooltip("Back")
                                    .disabled(!can_back)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.navigate(true, window, cx)
                                    })),
                            )
                            .child(
                                icon_button("go-forward", IconName::ArrowRight)
                                    .tooltip("Forward")
                                    .disabled(!can_forward)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.navigate(false, window, cx)
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .when(!self.sidebar_open, |tabs| tabs.ml_2p5())
                            .h_full()
                            .min_w_0()
                            .overflow_hidden()
                            .children(tabs),
                    )
                    .child(
                        // New tab is the end slot; its line sits on the strip's trailing edge,
                        // across the gap, which is where the last tab's own line falls.
                        h_flex()
                            .h_full()
                            .ml(px(-2.))
                            .pl_0p5()
                            .border_l_2()
                            .when_some(dragged, |zone, from| {
                                self.drop_slot(zone, from, None, tab_count, cx)
                            })
                            .child(
                                icon_button("new-tab", IconName::Plus)
                                    .tooltip_with_action("New tab", &NewTab, None)
                                    .disabled(no_worktree)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.new_tab_dialog(window, cx)
                                    })),
                            ),
                    )
                    .child(div().flex_1())
                    .child(
                        icon_button("toggle-files", IconName::PanelRight)
                            .mr_2()
                            .tooltip_with_action(
                                if files_open {
                                    "Hide files panel"
                                } else {
                                    "Show files panel"
                                },
                                &ToggleFiles,
                                None,
                            )
                            .disabled(no_worktree)
                            .selected(files_open)
                            .when(files_open, |button| button.bg(toggled))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.toggle_files(window, cx)),
                            ),
                    ),
            )
    }
}

/// A tab being dragged in the strip, by id.
struct DraggedTab(usize);

/// What a tab's icon shows: its agent, or its file's type.
#[derive(Clone, Copy)]
enum Mark {
    Agent(Agent),
    Icon(IconName),
}

/// A tab's icon and label, italic with an Eye while it is a preview.
fn face(
    mark: Mark,
    label: SharedString,
    preview: bool,
    cx: &App,
) -> impl Iterator<Item = AnyElement> + use<> {
    let icon = match mark {
        Mark::Agent(agent) => agent_tile(agent, cx).into_any_element(),
        Mark::Icon(icon) => Icon::new(icon)
            .size_4()
            .flex_shrink_0()
            .text_color(icon_color(icon, cx))
            .into_any_element(),
    };
    let title = div()
        .min_w_0()
        .truncate()
        .when(preview, |title| title.italic())
        .child(label)
        .into_any_element();
    let eye = preview.then(|| {
        Icon::new(IconName::Eye)
            .size_3p5()
            .flex_shrink_0()
            .text_color(cx.theme().muted_foreground)
            .into_any_element()
    });
    [icon, title].into_iter().chain(eye)
}

/// What follows the pointer while a tab is dragged.
pub(super) struct TabGhost {
    id: usize,
    offset: Point<Pixels>,
    mark: Mark,
    label: SharedString,
    preview: bool,
}

impl Render for TabGhost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // gpui draws the ghost from the grab point; Figma hangs it below and right of the pointer.
        div()
            .pl(self.offset.x + px(12.))
            .pt(self.offset.y + px(20.))
            .child(drag_label(cx).children(face(self.mark, self.label.clone(), self.preview, cx)))
    }
}
