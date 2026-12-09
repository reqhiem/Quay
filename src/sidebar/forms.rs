use super::*;

pub(super) struct FormClosed {
    pub(super) created: bool,
}

pub(super) struct NewWorktreeForm {
    host: String,
    location: Location,
    /// The main checkout the new worktree's path is derived from.
    repo: PathBuf,
    input: Entity<InputState>,
    error: Option<String>,
    pub(super) busy: bool,
    _input_events: Subscription,
}

impl EventEmitter<FormClosed> for NewWorktreeForm {}

impl NewWorktreeForm {
    pub(super) fn new(
        host: String,
        location: Location,
        repo: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("feature/name"));
        input.update(cx, |input, cx| input.focus(window, cx));
        let _input_events = cx.subscribe(&input, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Change => cx.notify(),
            InputEvent::PressEnter { .. } => this.create(cx),
            _ => {}
        });
        Self {
            host,
            location,
            repo,
            input,
            error: None,
            busy: false,
            _input_events,
        }
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        // Closing mid-creation would hide a worktree that is still being added.
        if !self.busy {
            cx.emit(FormClosed { created: false });
        }
    }

    fn branch(&self, cx: &App) -> String {
        self.input.read(cx).value().trim().to_owned()
    }

    fn create(&mut self, cx: &mut Context<Self>) {
        let branch = self.branch(cx);
        if self.busy {
            return;
        }
        if branch.is_empty() {
            self.error = Some("Enter a branch name.".into());
            cx.notify();
            return;
        }
        self.busy = true;
        self.error = None;
        cx.notify();
        let location = self.location.clone();
        let path = default_path(&self.repo, &branch);
        let task = cx.background_spawn(async move {
            worktree::create(&location, &path, &branch).map_err(|e| e.to_string())
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(()) => cx.emit(FormClosed { created: true }),
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

impl Render for NewWorktreeForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let path = default_path(&self.repo, &self.branch(cx));
        let (title, hint) = match self.location.host {
            Host::Local => (
                format!("New worktree on {}", self.host),
                path.display().to_string(),
            ),
            Host::Ssh(_) => (
                format!("New worktree on {} (ssh)", self.host),
                format!("{}:{}", self.host, path.display()),
            ),
        };
        v_flex()
            .gap_2p5()
            .m_1()
            .p_2p5()
            .rounded_md()
            .border_1()
            .border_color(theme.input)
            .bg(theme.popover)
            .text_size(rems(0.8125))
            .on_action(cx.listener(|this, _: &Escape, _, cx| this.cancel(cx)))
            .child(div().text_xs().font_weight(FontWeight::MEDIUM).child(title))
            .child(
                v_flex()
                    .gap_1p5()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .child("Branch"),
                    )
                    .child(
                        Input::new(&self.input)
                            .prefix(Icon::new(IconName::GitBranch).size_3p5())
                            .disabled(self.busy),
                    )
                    .child(
                        div()
                            .truncate()
                            .font_family(theme.mono_font_family.clone())
                            .text_size(rems(0.6875))
                            .text_color(theme.muted_foreground)
                            .child(hint),
                    ),
            )
            .children(
                self.error
                    .clone()
                    .map(|e| div().text_xs().text_color(theme.danger).child(e)),
            )
            .child(
                h_flex()
                    .justify_end()
                    .gap_1p5()
                    .child(
                        Button::new("new-worktree-cancel")
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
                    )
                    .child(
                        Button::new("new-worktree-create")
                            .primary()
                            .label("Create")
                            .loading(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| this.create(cx))),
                    ),
            )
    }
}

pub(super) struct SshFormClosed {
    pub(super) added: Option<Location>,
}

fn default_path(repo: &Path, branch: &str) -> PathBuf {
    let name = repo
        .file_name()
        .map_or("repo".into(), |n| n.to_string_lossy());
    repo.with_file_name(format!("{name}-wt"))
        .join(branch.replace('/', "-"))
}

#[cfg(test)]
mod tests {
    use super::default_path;
    use std::path::Path;

    #[test]
    fn default_path_should_sit_in_a_sibling_wt_dir_with_flattened_branch() {
        assert_eq!(
            default_path(Path::new("/srv/quay"), "feat/ci-cache"),
            Path::new("/srv/quay-wt/feat-ci-cache")
        );
        assert_eq!(default_path(Path::new("/"), "x"), Path::new("/repo-wt/x"));
    }
}
