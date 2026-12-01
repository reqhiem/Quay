use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};

use super::*;

pub(super) struct OpenMenu {
    view: Entity<PopupMenu>,
    position: Point<Pixels>,
    _dismiss: Subscription,
}

impl OpenMenu {
    pub(super) fn element(&self) -> impl IntoElement + use<> {
        deferred(
            anchored()
                .position(self.position)
                .snap_to_window_with_margin(px(8.))
                .child(self.view.clone()),
        )
        .with_priority(gpui_kit::base::POPUP_PRIORITY)
    }
}

pub(super) fn file_menu(
    menu: PopupMenu,
    panel: WeakEntity<FilesPanel>,
    worktree: &Location,
    id: &str,
    is_dir: bool,
) -> PopupMenu {
    let path = worktree.path.join(id);
    let local = worktree.host == Host::Local;
    let copy = |label: &'static str, text: String| {
        PopupMenuItem::new(label).on_click(move |_, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(text.clone()))
        })
    };
    let request = |label: &'static str, op: fn() -> FileOp| {
        let (panel, path) = (panel.clone(), path.clone());
        PopupMenuItem::new(label)
            .disabled(!local)
            .on_click(move |_, _, cx| {
                let request = FileRequest {
                    op: op(),
                    path: path.clone(),
                    is_dir,
                };
                panel.update(cx, |_, cx| cx.emit(request)).ok();
            })
    };
    let menu = menu
        .item(copy("Copy path", path.display().to_string()).icon(IconName::Copy))
        .item(copy("Copy relative path", id.to_owned()).icon(IconName::Link));
    let menu = if local {
        menu
    } else {
        menu.item(
            request("Download…", || FileOp::Download)
                .icon(IconName::Download)
                .disabled(false),
        )
    };
    menu.separator()
        .item(request("Rename…", || FileOp::Rename).icon(IconName::Pencil))
        .item(request("Duplicate", || FileOp::Duplicate).icon(IconName::CopyPlus))
        .separator()
        .item(request("Delete…", || FileOp::Delete).icon(IconName::Trash))
}

impl FilesPanel {
    pub(super) fn show_menu(&mut self, _: &ShowMenu, window: &mut Window, cx: &mut Context<Self>) {
        let tree = self.tree.read(cx);
        let (Some(entry), Some(ix)) = (tree.selected_entry(), tree.selected_index()) else {
            return;
        };
        let (id, is_dir) = (entry.item().id.clone(), entry.is_folder());
        let position = row_bottom(tree.scroll_handle(), ix);
        let (panel, worktree) = (cx.weak_entity(), self.worktree.clone());
        self.open_menu(
            position,
            move |menu| file_menu(menu, panel.clone(), &worktree, &id, is_dir),
            window,
            cx,
        );
    }

    /// Opens a menu at `position`; dismissing it hands focus back to where it was.
    pub(super) fn open_menu(
        &mut self,
        position: Point<Pixels>,
        build: impl Fn(PopupMenu) -> PopupMenu + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = PopupMenu::build(window, cx, move |menu, _, _| build(menu));
        let previous = window.focused(cx);
        let menu_focus = view.focus_handle(cx);
        menu_focus.focus(window, cx);
        let _dismiss = cx.subscribe_in(
            &view,
            window,
            move |this, _, _: &DismissEvent, window, cx| {
                this.menu = None;
                if menu_focus.contains_focused(window, cx)
                    && let Some(previous) = &previous
                {
                    previous.focus(window, cx);
                }
                cx.notify();
            },
        );
        self.menu = Some(OpenMenu {
            view,
            position,
            _dismiss,
        });
        cx.notify();
    }
}

fn row_bottom(list: &UniformListScrollHandle, ix: usize) -> Point<Pixels> {
    let state = list.0.borrow();
    let height = state
        .last_item_size
        .map_or(px(26.), |size| size.item.height);
    let (bounds, offset) = (state.base_handle.bounds(), state.base_handle.offset());
    point(
        bounds.left() + px(24.),
        bounds.top() + offset.y + height * (ix + 1) as f32,
    )
}
