use super::pdf::Doc;
use super::*;

impl FileView {
    /// The banner for a file that differs from the disk.
    fn banner(&self, cx: &mut Context<Self>) -> Option<Div> {
        let found = self.stale?;
        let theme = cx.theme();
        let warning = theme.warning;
        Some(
            h_flex()
                .flex_shrink_0()
                .px_4()
                .py_1p5()
                .gap_2()
                .border_b_1()
                .border_color(theme.border)
                .bg(warning.opacity(0.12))
                .text_xs()
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .size_3p5()
                        .text_color(warning),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(if found.is_some() {
                            "Changed on disk"
                        } else {
                            "Deleted on disk"
                        }),
                )
                .when(found.is_some(), |row| {
                    row.child(
                        Button::new("reload")
                            .icon(IconName::RefreshCw)
                            .label("Reload")
                            .outline()
                            .xsmall()
                            .on_click(
                                cx.listener(|this, _, window, cx| this.load(true, window, cx)),
                            ),
                    )
                })
                .when(matches!(self.body, Body::Text { .. }), |row| {
                    row.child(
                        Button::new("keep-mine")
                            .icon(IconName::Check)
                            .label("Keep mine")
                            .outline()
                            .xsmall()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                // Acknowledged: the disk's state is now the baseline.
                                this.disk = found;
                                this.stale = None;
                                cx.notify();
                            })),
                    )
                }),
        )
    }

    /// Breadcrumb, git status, then the preview toggle and the file's format.
    fn header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let relative = self
            .file
            .path
            .strip_prefix(&self.root)
            .unwrap_or(&self.file.path);
        let mut parts: Vec<String> = relative
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let name = parts.pop().unwrap_or_default();
        let status = self
            .files
            .read(cx)
            .status(&self.file)
            .map(|status| match status {
                'A' => ("Added", theme.success),
                '?' => ("Untracked", theme.success),
                'D' => ("Deleted", theme.danger),
                'U' => ("Conflict", theme.danger),
                'R' => ("Renamed", theme.warning),
                _ => ("Modified", theme.warning),
            });
        let format = match &self.body {
            Body::Image(viewer)
            | Body::Text {
                preview: Some(Preview::Image(viewer)),
                ..
            } => viewer.label(),
            Body::Pdf(doc) => doc.len.map(viewer::human),
            Body::Text { crlf, .. } => Some(format!(
                "{} · UTF-8 · {}",
                language_label(&self.file.path),
                if *crlf { "CRLF" } else { "LF" }
            )),
            _ => None,
        };
        let toggle = match &self.body {
            Body::Text {
                preview: Some(_), ..
            } => Some(("Edit source", IconName::Code)),
            Body::Text { preview: None, .. } if self.kind != Kind::Text => {
                Some(("Preview", IconName::Eye))
            }
            _ => None,
        };
        // A remote image or PDF isn't watched: fetching it again is up to the user.
        let reload = self.is_readonly()
            && (matches!(self.viewer(), Some(v) if !matches!(v.state, State::Fetching(_)))
                || matches!(self.document(), Some(doc) if !matches!(doc.state, Doc::Fetching(_))));
        let external = self.system_copy();
        h_flex()
            .h(HEADER_HEIGHT)
            .flex_shrink_0()
            .pl_5()
            .pr_4()
            .gap_1p5()
            .border_b_1()
            .border_color(theme.border)
            .text_xs()
            .children(parts.into_iter().flat_map(|part| {
                [
                    div().text_color(muted).child(part),
                    div().text_color(muted).child("/"),
                ]
            }))
            .child(div().min_w_0().truncate().child(name))
            .when_some(status, |row, (word, color)| {
                row.child(div().text_color(color).child(word))
            })
            .child(div().flex_1())
            .children(self.page_nav(cx))
            .when_some(toggle, |row, (label, icon)| {
                row.child(
                    Button::new("toggle-preview")
                        .icon(icon)
                        .label(label)
                        .ghost()
                        .xsmall()
                        .on_click(
                            cx.listener(|this, _, window, cx| this.toggle_preview(window, cx)),
                        ),
                )
            })
            .children(self.image_controls(cx))
            .when_some(format, |row, format| {
                row.child(div().text_color(muted).child(format))
            })
            .when(reload, |row| {
                row.child(
                    Button::new("reload-image")
                        .icon(IconName::RefreshCw)
                        .label("Reload")
                        .outline()
                        .xsmall()
                        .on_click(cx.listener(|this, _, window, cx| this.load(true, window, cx))),
                )
            })
            .when_some(external, |row, path| {
                // A remote file can't open outside Quay until its copy is here.
                row.child(
                    Button::new("open-outside-header")
                        .icon(IconName::ExternalLink)
                        .label("Open in system viewer")
                        .ghost()
                        .xsmall()
                        .disabled(path.is_none())
                        .on_click(move |_, _, cx| {
                            if let Some(path) = &path {
                                cx.open_with_system(path);
                            }
                        }),
                )
            })
            .when(self.is_readonly(), |row| {
                row.child(Icon::new(IconName::Lock).size_3p5().text_color(muted))
                    .child(div().text_color(muted).child("Read-only"))
            })
    }
}

impl Focusable for FileView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match &self.body {
            Body::Text {
                editor,
                preview: None,
                ..
            } => editor.focus_handle(cx),
            _ => self.focus.clone(),
        }
    }
}

impl Render for FileView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.pdf_wanted) {
            self.load_pdf(window, cx);
        }
        self.render_pages(window, cx);
        self.sync_page_field(window, cx);
        let muted = cx.theme().muted_foreground;
        let body = match &self.body {
            Body::Loading if matches!(self.kind, Kind::Image | Kind::Svg | Kind::Pdf) => div()
                .size_full()
                .bg(cx.theme().sidebar)
                .child(viewer::opening(self.name(), cx))
                .into_any_element(),
            Body::Loading => div().into_any_element(),
            Body::Notice(notice) => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .text_color(muted)
                .child(Icon::new(IconName::File).size_8())
                .child(notice.clone())
                .into_any_element(),
            Body::Image(viewer)
            | Body::Text {
                preview: Some(Preview::Image(viewer)),
                ..
            } => self.image_body(viewer, window, cx),
            Body::Pdf(doc) => self.pdf_body(doc, window, cx),
            Body::Text {
                editor,
                preview: None,
                ..
            } => Editor::new(editor)
                .readonly(self.is_readonly())
                .appearance(false)
                .size_full()
                .into_any_element(),
            Body::Text {
                preview: Some(Preview::Markdown(text)),
                ..
            } => TextView::markdown(("markdown", cx.entity_id().as_u64() as usize), text.clone())
                .scrollable(true)
                .size_full()
                .p_5()
                .into_any_element(),
            Body::Text {
                preview: Some(Preview::Csv(table)),
                ..
            } => DataTable::new(table).stripe(true).into_any_element(),
        };
        // On the body, not the root: a viewer's keys mustn't reach a field in the header.
        let viewer = if self.document().and_then(Document::layout).is_some() {
            Some(format!("{IMAGE_CONTEXT} {PDF_CONTEXT}"))
        } else {
            self.picture().map(|_| IMAGE_CONTEXT.to_owned())
        };
        v_flex()
            .size_full()
            .key_context(CONTEXT)
            .on_action(cx.listener(Self::save))
            .map(|root| Self::on_image_actions(root, cx))
            .map(|root| Self::on_pdf_actions(root, cx))
            .child(self.header(cx))
            .children(self.banner(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .track_focus(&self.focus)
                    .when_some(viewer, |body, context| body.key_context(context.as_str()))
                    .child(body),
            )
    }
}
