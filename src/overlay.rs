//! App-wide overlays: a stack of modals (a prompt or confirm opens over a
//! drawer and closing it returns there), and a toast stack.
//! Any view can call `confirm`, `prompt`, `open_modal` and `toast`.

use crate::theme::{MONO, alpha};
use crate::ui::{self, Tone};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::input::InputState;
use gpui_base::{h_flex, v_flex};
use std::rc::Rc;
use std::time::Duration;

pub struct Overlay {
    /// Open modals, the top one last. Only the top one is shown.
    stack: Vec<AnyView>,
    pub toasts: Vec<Toast>,
    next: u64,
}

#[derive(Clone)]
pub struct Toast {
    pub id: u64,
    pub tone: Tone,
    pub text: SharedString,
}

struct OverlayHandle(Entity<Overlay>);
impl Global for OverlayHandle {}

pub fn init(cx: &mut App) -> Entity<Overlay> {
    let e = cx.new(|_| Overlay { stack: vec![], toasts: vec![], next: 0 });
    cx.set_global(OverlayHandle(e.clone()));
    // Escape closes the top modal, from anywhere in the window.
    let weak = e.downgrade();
    cx.intercept_keystrokes(move |ev, _, cx| {
        if ev.keystroke.key == "escape" && ev.keystroke.modifiers == Modifiers::default() {
            let _ = weak.update(cx, |o, cx| {
                if o.stack.pop().is_some() {
                    cx.notify();
                }
            });
        }
    })
    .detach();
    e
}

fn handle(cx: &App) -> Entity<Overlay> {
    cx.global::<OverlayHandle>().0.clone()
}

pub fn open_modal(cx: &mut App, view: AnyView) {
    handle(cx).update(cx, |o, cx| {
        // Keep the stack shallow; a runaway chain shouldn't pile up views.
        if o.stack.len() >= 4 {
            o.stack.remove(0);
        }
        o.stack.push(view);
        cx.notify();
    });
}

pub fn close_modal(cx: &mut App) {
    handle(cx).update(cx, |o, cx| {
        o.stack.pop();
        cx.notify();
    });
}

pub fn toast(cx: &mut App, tone: Tone, text: impl Into<SharedString>) {
    let h = handle(cx);
    let text = text.into();
    let id = h.update(cx, |o, cx| {
        o.next += 1;
        let id = o.next;
        o.toasts.push(Toast { id, tone, text });
        if o.toasts.len() > 4 {
            o.toasts.remove(0);
        }
        cx.notify();
        id
    });
    let weak = h.downgrade();
    cx.spawn(async move |cx| {
        cx.background_executor().timer(Duration::from_millis(if tone == Tone::Danger { 7000 } else { 3800 })).await;
        let _ = weak.update(cx, |o, cx| {
            o.toasts.retain(|t| t.id != id);
            cx.notify();
        });
    })
    .detach();
}

pub fn ok(cx: &mut App, text: impl Into<SharedString>) {
    toast(cx, Tone::Success, text)
}

pub fn err(cx: &mut App, text: impl Into<SharedString>) {
    toast(cx, Tone::Danger, text)
}

/// The modal frame: title, body, footer buttons, dimmed backdrop.
pub fn frame(t: &crate::theme::Theme, title: impl Into<SharedString>, width: f32, body: impl IntoElement, footer: Vec<AnyElement>) -> Div {
    v_flex()
        .w(px(width))
        .max_h(px(720.))
        .rounded(px(12.))
        .bg(t.popover)
        .border_1()
        .border_color(t.border)
        .shadow_lg()
        .overflow_hidden()
        .child(
            h_flex()
                .flex_none()
                .px(px(18.))
                .pt(px(16.))
                .pb(px(10.))
                .justify_between()
                .items_center()
                .child(div().text_size(px(15.)).font_weight(FontWeight::SEMIBOLD).text_color(t.foreground).child(title.into()))
                .child(ui::icon_button(t, "modal-close", "x", "Close", |_, _, cx| close_modal(cx))),
        )
        // The body scrolls when tall, so the title and buttons stay visible.
        .child(div().id("modal-scroll").flex_1().min_h_0().overflow_y_scroll().px(px(18.)).pb(px(14.)).child(body))
        .when(!footer.is_empty(), |d| {
            d.child(h_flex().flex_none().px(px(18.)).py(px(12.)).gap(px(8.)).justify_end().border_t_1().border_color(t.subtle_border).bg(t.card).children(footer))
        })
}

// ---- confirm ----

pub struct Confirm {
    title: SharedString,
    body: SharedString,
    detail: Option<SharedString>,
    confirm: SharedString,
    danger: bool,
    action: Rc<dyn Fn(&mut Window, &mut App)>,
}

impl Render for Confirm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let action = self.action.clone();
        frame(
            &t,
            self.title.clone(),
            420.,
            v_flex()
                .gap(px(10.))
                .child(div().text_size(px(13.)).line_height(px(19.)).text_color(t.muted).child(self.body.clone()))
                .when_some(self.detail.clone(), |d, x| {
                    d.child(div().px(px(10.)).py(px(8.)).rounded(px(6.)).bg(t.rail).font_family(MONO).text_size(px(11.5)).text_color(t.foreground).child(x))
                }),
            vec![
                ui::button("cancel", "Cancel").on_click(|_, _, cx| close_modal(cx)).render(&t).into_any_element(),
                ui::button("confirm", self.confirm.clone())
                    .kind(if self.danger { ui::Kind::Confirm } else { ui::Kind::Primary })
                    .on_click(move |_, w, cx| {
                        close_modal(cx);
                        action(w, cx);
                    })
                    .render(&t)
                    .into_any_element(),
            ],
        )
    }
}

pub fn confirm(
    cx: &mut App,
    title: impl Into<SharedString>,
    body: impl Into<SharedString>,
    detail: Option<String>,
    confirm_label: impl Into<SharedString>,
    danger: bool,
    action: impl Fn(&mut Window, &mut App) + 'static,
) {
    let v = cx.new(|_| Confirm {
        title: title.into(),
        body: body.into(),
        detail: detail.map(Into::into),
        confirm: confirm_label.into(),
        danger,
        action: Rc::new(action),
    });
    open_modal(cx, v.into());
}

// ---- prompt ----

pub struct Prompt {
    title: SharedString,
    body: SharedString,
    label: SharedString,
    input: Entity<InputState>,
    submit: SharedString,
    action: Rc<dyn Fn(String, &mut Window, &mut App)>,
    _sub: Subscription,
}

impl Render for Prompt {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let action = self.action.clone();
        let input = self.input.clone();
        frame(
            &t,
            self.title.clone(),
            420.,
            v_flex()
                .gap(px(12.))
                .when(!self.body.is_empty(), |d| d.child(div().text_size(px(12.5)).line_height(px(18.)).text_color(t.muted).child(self.body.clone())))
                .child(ui::field(&t, &self.label, false, ui::text_field(&t, "prompt-input", &self.input))),
            vec![
                ui::button("cancel", "Cancel").on_click(|_, _, cx| close_modal(cx)).render(&t).into_any_element(),
                ui::primary("submit", self.submit.clone())
                    .on_click(move |_, w, cx| {
                        let v = ui::value(&input, cx);
                        close_modal(cx);
                        action(v, w, cx);
                    })
                    .render(&t)
                    .into_any_element(),
            ],
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub fn prompt(
    window: &mut Window,
    cx: &mut App,
    title: impl Into<SharedString>,
    body: impl Into<SharedString>,
    label: impl Into<SharedString>,
    initial: &str,
    masked: bool,
    submit: impl Into<SharedString>,
    action: impl Fn(String, &mut Window, &mut App) + 'static,
) {
    let input = if masked { ui::masked_input(window, cx, "") } else { ui::input(window, cx, "", initial) };
    input.update(cx, |s, cx| s.focus(window, cx));
    let action: Rc<dyn Fn(String, &mut Window, &mut App)> = Rc::new(action);
    let (title, body, label, submit) = (title.into(), body.into(), label.into(), submit.into());
    let v = cx.new(|cx| {
        let a = action.clone();
        let sub = cx.subscribe_in(&input, window, move |_this: &mut Prompt, input, ev: &gpui_base::input::InputEvent, w, cx| {
            if let gpui_base::input::InputEvent::PressEnter { .. } = ev {
                let v = ui::value(input, cx);
                close_modal(cx);
                a(v, w, cx);
            }
        });
        Prompt { title, body, label, input: input.clone(), submit, action, _sub: sub }
    });
    open_modal(cx, v.into());
}

impl Render for Overlay {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        div()
            .absolute()
            .inset_0()
            .when_some(self.stack.last().cloned(), |d, m| {
                d.child(
                    div()
                        .id("modal-backdrop")
                        .absolute()
                        .inset_0()
                        .bg(alpha(gpui::black(), 0.45))
                        .flex()
                        .items_center()
                        .justify_center()
                        .occlude()
                        .on_click(|_, _, _| {})
                        .child(div().id("modal-body").occlude().on_click(|_, _, cx| cx.stop_propagation()).child(m)),
                )
            })
            .child(
                v_flex().absolute().bottom(px(16.)).right(px(16.)).gap(px(8.)).children(self.toasts.iter().map(|toast| {
                    let c = ui::tone_color(&t, toast.tone);
                    h_flex()
                        .max_w(px(380.))
                        .gap(px(10.))
                        .px(px(12.))
                        .py(px(10.))
                        .rounded(px(8.))
                        .bg(t.popover)
                        .border_1()
                        .border_color(t.border)
                        .shadow_lg()
                        .items_start()
                        .child(div().pt(px(4.)).child(ui::dot(c, 7.)))
                        .child(div().text_size(px(12.5)).line_height(px(18.)).text_color(t.foreground).child(toast.text.clone()))
                })),
            )
    }
}
