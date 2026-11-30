use super::*;
use crate::project::{display_name, project_name, set_alias};

/// What is being renamed: project `p`, or a folder of project `p`.
#[derive(PartialEq)]
pub(super) enum Rename {
    Project(usize),
    Folder(usize, Location),
}

/// The open inline name editor.
pub(super) struct Renaming {
    pub(super) target: Rename,
    pub(super) input: Entity<InputState>,
    _input_events: Subscription,
}

impl ProjectsSidebar {
    /// The name editor, while `target` is being renamed.
    pub(super) fn editing(&self, target: &Rename) -> Option<Entity<InputState>> {
        self.renaming
            .as_ref()
            .filter(|r| r.target == *target)
            .map(|r| r.input.clone())
    }

    pub(super) fn start_rename(
        &mut self,
        target: Rename,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = match &target {
            Rename::Project(p) => self.projects[*p].name.clone(),
            Rename::Folder(p, key) => display_name(&self.projects[*p].aliases, key),
        };
        let input = cx.new(|cx| InputState::new(window, cx));
        input.update(cx, |input, cx| {
            input.set_value(current, window, cx);
            input.focus(window, cx);
        });
        let _input_events =
            cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.finish_rename(true, window, cx)
                }
            });
        self.renaming = Some(Renaming {
            target,
            input,
            _input_events,
        });
        cx.notify();
    }

    /// Closes the editor, keeping the entered name when `save`.
    pub(super) fn finish_rename(
        &mut self,
        save: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(renaming) = self.renaming.take() else {
            return;
        };
        if save {
            let entered = renaming.input.read(cx).value();
            match renaming.target {
                Rename::Project(p) => {
                    if let Some(project) = self.projects.get_mut(p) {
                        project.name = project_name(&entered, &project.locations[0].location);
                    }
                }
                Rename::Folder(p, key) => {
                    if let Some(project) = self.projects.get_mut(p) {
                        set_alias(&mut project.aliases, &key, &entered);
                    }
                }
            }
            self.save(cx);
        }
        self.keep_focus(window, cx);
        cx.notify();
    }
}
