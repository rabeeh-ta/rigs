//! Placeholder: replaced by the full section.

use super::Ctx;
use crate::ui;
use gpui::*;

pub struct DeploymentsView {
    #[allow(dead_code)]
    ctx: Ctx,
}

impl DeploymentsView {
    pub fn new(ctx: Ctx, _window: &mut Window, _cx: &mut Context<Self>) -> Self {
        DeploymentsView { ctx }
    }
}

impl Render for DeploymentsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        div().size_full().flex().items_center().justify_center().child(ui::empty_state(&t, "loader-circle", "deployments", "This section is being built.", vec![]))
    }
}
