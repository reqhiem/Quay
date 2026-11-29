use super::*;

impl Workspace {
    pub(super) fn status_bar(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        StatusBar::new()
            .left(self.quota.clone())
            .right(self.status_usage(cx))
    }
}
