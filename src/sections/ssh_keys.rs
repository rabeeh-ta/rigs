//! Placeholder: replaced by the full section.

use super::Ctx;
use crate::ui;
use gpui::*;

pub struct SshKeysView {
    #[allow(dead_code)]
    ctx: Ctx,
}

impl SshKeysView {
    pub fn new(ctx: Ctx, _window: &mut Window, _cx: &mut Context<Self>) -> Self {
        SshKeysView { ctx }
    }
}

impl Render for SshKeysView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        div().size_full().flex().items_center().justify_center().child(ui::empty_state(&t, "loader-circle", "ssh_keys", "This section is being built.", vec![]))
    }
}
