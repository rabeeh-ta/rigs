//! Placeholder: replaced by the full section.

use super::Ctx;
use crate::ui;
use gpui::*;

pub struct LogsView {
    #[allow(dead_code)]
    ctx: Ctx,
}

impl LogsView {
    pub fn new(ctx: Ctx, _window: &mut Window, _cx: &mut Context<Self>) -> Self {
        LogsView { ctx }
    }
}

impl Render for LogsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        div().size_full().flex().items_center().justify_center().child(ui::empty_state(&t, "loader-circle", "logs", "This section is being built.", vec![]))
    }
}
