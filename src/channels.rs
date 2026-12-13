//! Placeholder: replaced by the Alert Channels page.

use crate::ui;
use gpui::*;

pub struct ChannelsPage;

impl ChannelsPage {
    pub fn new(_window: &mut Window, _cx: &mut Context<Self>) -> Self {
        ChannelsPage
    }
}

impl Render for ChannelsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        div().size_full().flex().items_center().justify_center().child(ui::empty_state(&t, "bell", "Alert Channels", "This page is being built.", vec![]))
    }
}
