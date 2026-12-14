//! Herdr's settings design system (defaults/frame/settings/ui.js), in Rust.
//! Every builder takes the theme so views stay plain functions of state.

use crate::theme::{MONO, Theme, alpha};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::input::{InputEditorStyle, InputState};
use gpui_base::{Input, InputBase, h_flex, v_flex};
use std::rc::Rc;
use std::time::Duration;

pub type Click = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

pub fn t(cx: &App) -> Theme {
    cx.global::<Theme>().clone()
}

/// A Lucide icon from assets/icons.
pub fn icon(name: &str, size: f32, color: Hsla) -> Svg {
    // A name is a bundled icon; a path (a mod's icon) is used as it is.
    let path = if name.contains('/') { SharedString::from(name.to_owned()) } else { SharedString::from(format!("icons/{name}.svg")) };
    svg().path(path).size(px(size)).flex_none().text_color(color)
}

pub fn spinner(id: impl Into<ElementId>, size: f32, color: Hsla) -> impl IntoElement {
    icon("loader-circle", size, color).with_animation(id, Animation::new(Duration::from_millis(900)).repeat(), |s, delta| {
        s.with_transformation(Transformation::rotate(percentage(delta)))
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Secondary,
    Primary,
    Danger,
    Confirm,
    Ghost,
}

/// ui.button: 26px tall, 6px corners, 12px medium text.
pub struct Button {
    id: ElementId,
    label: SharedString,
    icon: Option<&'static str>,
    kind: Kind,
    on_click: Option<Click>,
    disabled: bool,
    loading: bool,
    small: bool,
    tooltip: Option<SharedString>,
    /// Opens a menu: looks enabled without a click handler of its own, so the
    /// click reaches the popover around it.
    trigger: bool,
}

pub fn button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Button {
    Button { id: id.into(), label: label.into(), icon: None, kind: Kind::Secondary, on_click: None, disabled: false, loading: false, small: false, tooltip: None, trigger: false }
}

pub fn primary(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Button {
    button(id, label).kind(Kind::Primary)
}

impl Button {
    pub fn trigger(mut self) -> Self {
        self.trigger = true;
        self
    }

    pub fn kind(mut self, kind: Kind) -> Self {
        self.kind = kind;
        self
    }
    pub fn icon(mut self, name: &'static str) -> Self {
        self.icon = Some(name);
        self
    }
    pub fn disabled(mut self, d: bool) -> Self {
        self.disabled = d;
        self
    }
    pub fn loading(mut self, l: bool) -> Self {
        self.loading = l;
        self
    }
    pub fn small(mut self) -> Self {
        self.small = true;
        self
    }
    pub fn tooltip(mut self, text: impl Into<SharedString>) -> Self {
        self.tooltip = Some(text.into());
        self
    }
    pub fn on_click(mut self, f: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_click = Some(Box::new(f));
        self
    }

    pub fn render(self, t: &Theme) -> Stateful<Div> {
        let kind = self.kind;
        let enabled = (self.on_click.is_some() || self.trigger) && !self.disabled && !self.loading;
        let fg = match kind {
            Kind::Primary => t.solid_foreground,
            Kind::Confirm => gpui::white(),
            Kind::Danger => t.danger,
            _ => t.foreground,
        };
        let (hover_bg, danger_hover) = (t.control_hover, alpha(t.blocked, 0.09));
        let mut el = div()
            .id(self.id.clone())
            .flex_none()
            .px(px(if self.label.is_empty() { 0. } else if self.small { 8. } else { 10. }))
            .when(self.label.is_empty(), |d| d.w(px(if self.small { 24. } else { 26. })))
            .h(px(if self.small { 24. } else { 26. }))
            .rounded(px(6.))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(6.))
            .text_size(px(12.))
            .font_weight(FontWeight::MEDIUM)
            .whitespace_nowrap()
            .text_color(fg)
            .when(kind == Kind::Primary, |d| d.bg(t.solid).font_weight(FontWeight::SEMIBOLD))
            .when(kind == Kind::Confirm, |d| d.bg(t.danger_fill).font_weight(FontWeight::SEMIBOLD))
            .when(kind == Kind::Secondary, |d| d.border_1().border_color(t.border).bg(t.control))
            .when(!enabled, |d| d.opacity(0.55));
        if let Some(name) = self.icon {
            el = el.child(icon(name, 13., fg));
        }
        if self.loading {
            el = el.child(spinner(SharedString::from(format!("{:?}-spin", self.id)), 13., fg));
        }
        if !self.label.is_empty() {
            el = el.child(self.label.clone());
        }
        if let Some(tip) = self.tooltip.clone() {
            el = el.tooltip(move |_, cx| cx.new(|_| Tip(tip.clone())).into());
        }
        if let (true, Some(f)) = (enabled, self.on_click) {
            el = el
                .cursor_pointer()
                .hover(move |s| match kind {
                    Kind::Primary | Kind::Confirm => s.opacity(0.88),
                    Kind::Danger => s.bg(danger_hover),
                    _ => s.bg(hover_bg),
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |e, w, cx| f(e, w, cx));
        }
        el
    }
}

/// A square icon-only button.
pub fn icon_button(t: &Theme, id: impl Into<ElementId>, name: &'static str, tip: &str, f: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Stateful<Div> {
    let tip = SharedString::from(tip.to_owned());
    let hover = t.control_hover;
    div()
        .id(id)
        .size(px(26.))
        .flex_none()
        .rounded(px(6.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .child(icon(name, 14., t.dim))
        .tooltip(move |_, cx| cx.new(|_| Tip(tip.clone())).into())
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(f)
}

/// Looks like `icon_button` but has no handlers of its own, so a popover
/// (`ui::menu`) around it receives the click. Use it as a menu trigger.
pub fn icon_trigger(t: &Theme, name: &'static str, open: bool) -> Div {
    let hover = t.control_hover;
    div()
        .size(px(26.))
        .flex_none()
        .rounded(px(6.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .when(open, |d| d.bg(hover))
        .hover(move |s| s.bg(hover))
        .child(icon(name, 14., t.dim))
}

/// Rigs' app icon, small, for the window chrome.
pub fn logo(size: f32) -> Img {
    img("brand/icon.png").size(px(size)).flex_none()
}

pub struct Tip(pub SharedString);

/// A tooltip builder for `.tooltip(...)` on any element.
pub fn tip(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text: SharedString = text.into();
    move |_, cx| cx.new(|_| Tip(text.clone())).into()
}

impl Render for Tip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = t(cx);
        div()
            .px(px(8.))
            .py(px(4.))
            .rounded(px(6.))
            .bg(t.popover)
            .border_1()
            .border_color(t.border)
            .text_size(px(11.5))
            .text_color(t.foreground)
            .shadow_md()
            .child(self.0.clone())
    }
}

/// ui.toggle: a 36×20 switch.
pub fn toggle(t: &Theme, id: impl Into<ElementId>, on: bool, f: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Stateful<Div> {
    let off_hover = t.switch_off_hover;
    div()
        .id(id)
        .w(px(36.))
        .h(px(20.))
        .flex_none()
        .rounded_full()
        .p(px(2.))
        .flex()
        .bg(if on { t.accent } else { t.switch_off })
        .when(on, |d| d.justify_end())
        .cursor_pointer()
        .when(!on, |d| d.hover(move |s| s.bg(off_hover)))
        .on_click(f)
        .child(div().size(px(16.)).rounded_full().bg(if on { t.accent_foreground } else { gpui::white() }))
}

/// ui.segmented: a rail of options with the current one raised.
pub fn segmented<V: Clone + PartialEq + 'static>(
    t: &Theme,
    id: &str,
    options: &[(V, &str)],
    current: &V,
    select: impl Fn(V, &mut Window, &mut App) + 'static,
) -> Div {
    let select = std::rc::Rc::new(select);
    h_flex().p(px(2.)).gap(px(2.)).rounded(px(8.)).border_1().border_color(t.subtle_border).bg(t.rail).children(options.iter().map(|(value, label)| {
        let selected = value == current;
        let v = value.clone();
        let select = select.clone();
        let (fg, hover_bg) = (t.foreground, t.control_hover);
        div()
            .id(SharedString::from(format!("{id}-{label}")))
            .px(px(10.))
            .h(px(24.))
            .flex()
            .items_center()
            .rounded(px(6.))
            .text_size(px(12.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(if selected { t.foreground } else { t.muted })
            .cursor_pointer()
            .when(selected, |d| d.bg(t.control).border_1().border_color(t.border))
            .hover(move |s| s.bg(hover_bg).text_color(fg))
            .on_click(move |_, w, cx| select(v.clone(), w, cx))
            .child(label.to_string())
    }))
}

/// A compact dropdown: a small trigger button showing the current choice and a
/// popover list. `prefix` labels the trigger ("lines", "since"…).
pub fn dropdown<V: Clone + PartialEq + 'static>(
    t: &Theme,
    id: impl Into<SharedString>,
    prefix: Option<&str>,
    options: Vec<(V, String)>,
    current: &V,
    pick: impl Fn(V, &mut Window, &mut App) + 'static,
) -> gpui_base::Popover {
    let id: SharedString = id.into();
    let label = options.iter().find(|(v, _)| v == current).map(|(_, l)| l.clone()).unwrap_or_default();
    let prefix = prefix.map(|p| p.to_owned());
    let t2 = t.clone();
    let tt = t.clone();
    let current = current.clone();
    let pick = std::rc::Rc::new(pick);
    gpui_base::Popover::new(ElementId::Name(id.clone()))
        .anchor(Anchor::TopLeft)
        .offset(px(4.))
        .trigger_with(move |open, _, _| {
            h_flex()
                .h(px(26.))
                .px(px(8.))
                .gap(px(5.))
                .items_center()
                .rounded(px(6.))
                .border_1()
                .border_color(if open { tt.ring } else { tt.subtle_border })
                .bg(tt.control)
                .cursor_pointer()
                .text_size(px(12.))
                .when_some(prefix.clone(), |d, p| d.child(div().text_color(tt.dim).child(p)))
                .child(div().text_color(tt.foreground).font_weight(FontWeight::MEDIUM).child(label.clone()))
                .child(icon("chevron-down", 12., tt.dim))
                .into_any_element()
        })
        .content(move |state, _, cx| {
            let t = t2.clone();
            let entity = cx.entity().downgrade();
            v_flex()
                .min_w(px(140.))
                .p(px(4.))
                .rounded(px(8.))
                .border_1()
                .border_color(t.border)
                .bg(t.popover)
                .shadow_lg()
                .children(options.iter().enumerate().map(|(i, (v, l))| {
                    let selected = *v == current;
                    let v = v.clone();
                    let pick = pick.clone();
                    let entity = entity.clone();
                    let hover = t.hover;
                    h_flex()
                        .id(("opt", i))
                        .h(px(26.))
                        .px(px(8.))
                        .gap(px(8.))
                        .items_center()
                        .rounded(px(5.))
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover))
                        .text_size(px(12.5))
                        .text_color(if selected { t.foreground } else { t.muted })
                        .child(div().flex_1().child(l.clone()))
                        .when(selected, |d| d.child(icon("check", 12., t.accent)))
                        .on_click(move |_, window, cx| {
                            pick(v.clone(), window, cx);
                            let _ = entity.update(cx, |s, cx| s.dismiss(window, cx));
                        })
                }))
                .map(|d| { let _ = state; d })
        })
}

/// A popover menu of actions behind any trigger (icon button, "…").
pub fn menu(
    t: &Theme,
    id: impl Into<SharedString>,
    trigger: impl Fn(bool) -> AnyElement + 'static,
    items: Vec<(&'static str, String, bool, Rc<dyn Fn(&mut Window, &mut App)>)>,
) -> gpui_base::Popover {
    let id: SharedString = id.into();
    let t2 = t.clone();
    gpui_base::Popover::new(ElementId::Name(id))
        .anchor(Anchor::TopRight)
        .offset(px(4.))
        .trigger_with(move |open, _, _| trigger(open))
        .content(move |_, _, cx| {
            let t = t2.clone();
            let entity = cx.entity().downgrade();
            v_flex()
                .min_w(px(180.))
                .p(px(4.))
                .rounded(px(8.))
                .border_1()
                .border_color(t.border)
                .bg(t.popover)
                .shadow_lg()
                .children(items.iter().enumerate().map(|(i, (icon_name, label, danger, action))| {
                    let action = action.clone();
                    let entity = entity.clone();
                    let hover = t.hover;
                    let color = if *danger { t.danger } else { t.foreground };
                    h_flex()
                        .id(("mi", i))
                        .h(px(28.))
                        .px(px(8.))
                        .gap(px(8.))
                        .items_center()
                        .rounded(px(5.))
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover))
                        .text_size(px(12.5))
                        .text_color(color)
                        .child(icon(icon_name, 13., color))
                        .child(label.clone())
                        .on_click(move |_, window, cx| {
                            let _ = entity.update(cx, |s, cx| s.dismiss(window, cx));
                            action(window, cx);
                        })
                }))
        })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Muted,
    Accent,
    Warn,
    Danger,
    Success,
}

pub fn tone_color(t: &Theme, tone: Tone) -> Hsla {
    match tone {
        Tone::Muted => t.muted,
        Tone::Accent => t.accent,
        Tone::Warn => t.warn,
        Tone::Danger => t.danger,
        Tone::Success => t.success,
    }
}

/// ui.pill: a small tinted label.
pub fn pill(t: &Theme, label: impl Into<SharedString>, tone: Tone) -> Div {
    let color = tone_color(t, tone);
    let bg = if tone == Tone::Muted { t.control } else { alpha(color, 0.12) };
    div().flex_none().px(px(6.)).py(px(1.)).rounded(px(4.)).bg(bg).text_size(px(10.5)).font_weight(FontWeight::MEDIUM).text_color(color).child(label.into())
}

pub fn dot(color: Hsla, size: f32) -> Div {
    div().size(px(size)).flex_none().rounded_full().bg(color)
}

/// ui.heading: the small label above a card.
pub fn heading(t: &Theme, title: impl Into<SharedString>, hint: Option<SharedString>) -> Div {
    h_flex()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .px(px(2.))
        .pb(px(6.))
        .child(div().text_size(px(12.)).line_height(px(16.)).font_weight(FontWeight::MEDIUM).text_color(t.dim).child(title.into()))
        .when_some(hint, |d, h| d.child(div().text_size(px(11.5)).text_color(t.dim).child(h)))
}

pub fn caption(t: &Theme, text: impl Into<SharedString>) -> Div {
    div().px(px(2.)).pt(px(8.)).text_size(px(12.)).line_height(px(17.)).text_color(t.muted).child(text.into())
}

/// ui.card: rows separated by hairlines on a raised surface.
pub fn card(t: &Theme, rows: Vec<AnyElement>) -> Div {
    let n = rows.len();
    v_flex().w_full().rounded(px(8.)).border_1().border_color(t.subtle_border).bg(t.card).overflow_hidden().children(
        rows.into_iter().enumerate().map(|(i, r)| div().w_full().when(i > 0 && n > 1, |d| d.border_t_1().border_color(t.subtle_border)).child(r)),
    )
}

/// A plain raised panel (no row dividers).
pub fn panel(t: &Theme) -> Div {
    v_flex().rounded(px(8.)).border_1().border_color(t.subtle_border).bg(t.card)
}

pub fn group(t: &Theme, title: impl Into<SharedString>, rows: Vec<AnyElement>, caption_text: Option<&str>) -> Div {
    v_flex().w_full().child(heading(t, title, None)).child(card(t, rows)).when_some(caption_text.map(|c| c.to_owned()), |d, c| d.child(caption(t, c)))
}

/// ui.row: title + about on the left, a control on the right.
pub fn row(t: &Theme, title: impl Into<SharedString>, about: Option<SharedString>, control: Option<AnyElement>) -> Div {
    h_flex()
        .w_full()
        .min_h(px(44.))
        .px(px(14.))
        .py(px(9.))
        .gap(px(12.))
        .items_center()
        .child(
            v_flex()
                .flex_grow(1.)
                .min_w_0()
                .gap(px(2.))
                .child(div().text_size(px(13.)).font_weight(FontWeight::MEDIUM).text_color(t.foreground).child(title.into()))
                .when_some(about, |d, a| d.child(div().text_size(px(11.5)).line_height(px(16.)).text_color(t.muted).child(a))),
        )
        .when_some(control, |d, c| d.child(div().flex_none().child(c)))
}

/// Page title with optional subtitle and trailing actions.
pub fn page_header(t: &Theme, title: impl Into<SharedString>, subtitle: Option<SharedString>, actions: Vec<AnyElement>) -> Div {
    h_flex()
        .w_full()
        .items_start()
        .justify_between()
        .gap(px(16.))
        .child(
            v_flex()
                .gap(px(3.))
                .min_w_0()
                .child(div().text_size(px(18.)).font_weight(FontWeight::SEMIBOLD).text_color(t.foreground).child(title.into()))
                .when_some(subtitle, |d, s| d.child(div().text_size(px(12.5)).line_height(px(18.)).text_color(t.muted).child(s))),
        )
        .child(h_flex().gap(px(8.)).items_center().flex_none().children(actions))
}

/// A centred empty / not-installed state.
pub fn empty_state(t: &Theme, icon_name: &str, title: impl Into<SharedString>, body: impl Into<SharedString>, actions: Vec<AnyElement>) -> Div {
    v_flex()
        .w_full()
        .py(px(48.))
        .px(px(24.))
        .items_center()
        .gap(px(10.))
        .child(div().size(px(44.)).rounded(px(10.)).bg(t.control).border_1().border_color(t.subtle_border).flex().items_center().justify_center().child(icon(icon_name, 20., t.dim)))
        .child(div().text_size(px(14.)).font_weight(FontWeight::SEMIBOLD).text_color(t.foreground).child(title.into()))
        .child(div().max_w(px(420.)).text_center().text_size(px(12.5)).line_height(px(18.)).text_color(t.muted).child(body.into()))
        .when(!actions.is_empty(), |d| d.child(h_flex().pt(px(6.)).gap(px(8.)).children(actions)))
}

/// An inline notice strip (info / warn / danger).
pub fn notice(t: &Theme, tone: Tone, icon_name: &str, text: impl Into<SharedString>, action: Option<AnyElement>) -> Div {
    let c = tone_color(t, tone);
    h_flex()
        .w_full()
        .gap(px(10.))
        .px(px(12.))
        .py(px(9.))
        .rounded(px(8.))
        .bg(alpha(c, 0.08))
        .border_1()
        .border_color(alpha(c, 0.22))
        .items_center()
        .child(icon(icon_name, 14., c))
        .child(div().flex_grow(1.).min_w_0().text_size(px(12.5)).line_height(px(18.)).text_color(t.foreground).child(text.into()))
        .when_some(action, |d, a| d.child(a))
}

pub fn skeleton(t: &Theme, w: Length, h: f32) -> Div {
    div().w(w).h(px(h)).rounded(px(4.)).bg(t.control)
}

/// A thin horizontal meter. `width` 0 fills the parent.
pub fn meter(t: &Theme, frac: f32, color: Hsla, width: f32) -> Div {
    let f = frac.clamp(0.0, 1.0);
    let d = div().h(px(5.)).rounded_full().bg(t.control).overflow_hidden().child(div().h_full().w(relative(f)).rounded_full().bg(color));
    if width > 0. { d.w(px(width)) } else { d.w_full() }
}

/// Picks a meter colour by how full something is.
pub fn load_color(t: &Theme, frac: f32) -> Hsla {
    if frac >= 0.9 {
        t.blocked
    } else if frac >= 0.75 {
        t.working
    } else {
        t.success
    }
}

/// A ring gauge (0..=1), drawn with paths.
pub fn gauge(t: &Theme, frac: f32, color: Hsla, size: f32, stroke: f32) -> impl IntoElement {
    let track = t.control;
    let frac = frac.clamp(0.0, 1.0);
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let c = bounds.center();
            let r = (bounds.size.width.min(bounds.size.height) - px(stroke)) / 2.;
            // 270° sweep starting bottom-left (135°) to bottom-right (45°).
            let start = 135f32.to_radians();
            let sweep = 270f32.to_radians();
            let arc = |from: f32, to: f32| {
                let mut b = PathBuilder::stroke(px(stroke));
                let steps = 64;
                for i in 0..=steps {
                    let a = from + (to - from) * i as f32 / steps as f32;
                    let p = point(c.x + r * a.cos(), c.y + r * a.sin());
                    if i == 0 { b.move_to(p) } else { b.line_to(p) }
                }
                b.build().ok()
            };
            if let Some(p) = arc(start, start + sweep) {
                window.paint_path(p, track);
            }
            if frac > 0.001 {
                if let Some(p) = arc(start, start + sweep * frac) {
                    window.paint_path(p, color);
                }
            }
        },
    )
    .size(px(size))
}

/// Scales raw samples to 0..=1 for `sparkline`, so small changes stay visible
/// and a flat series sits mid-height instead of filling the whole chart.
pub fn spark_scale(v: &[f32]) -> Vec<f32> {
    let hi = v.iter().cloned().fold(f32::MIN, f32::max);
    let lo = v.iter().cloned().fold(f32::MAX, f32::min);
    if v.is_empty() || !hi.is_finite() {
        return vec![];
    }
    // At least 10% of the peak as the span, centred on the data.
    let span = (hi - lo).max(hi.abs() * 0.1).max(1e-6);
    let mid = (hi + lo) / 2.;
    let base = mid - span / 2. - span * 0.1;
    let span = span * 1.2;
    v.iter().map(|x| ((x - base) / span).clamp(0., 1.)).collect()
}

/// A sparkline of recent samples (0..=1).
pub fn sparkline(samples: Vec<f32>, color: Hsla, w: f32, h: f32) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            if samples.len() < 2 {
                return;
            }
            let n = samples.len();
            let step = bounds.size.width / (n - 1) as f32;
            let y = |v: f32| bounds.origin.y + bounds.size.height * (1.0 - v.clamp(0.0, 1.0));
            let mut line = PathBuilder::stroke(px(1.5));
            let mut fill = PathBuilder::fill();
            fill.move_to(point(bounds.origin.x, bounds.origin.y + bounds.size.height));
            for (i, v) in samples.iter().enumerate() {
                let p = point(bounds.origin.x + step * i as f32, y(*v));
                if i == 0 { line.move_to(p) } else { line.line_to(p) }
                fill.line_to(p);
            }
            fill.line_to(point(bounds.origin.x + bounds.size.width, bounds.origin.y + bounds.size.height));
            fill.close();
            if let Ok(p) = fill.build() {
                window.paint_path(p, alpha(color, 0.12));
            }
            if let Ok(p) = line.build() {
                window.paint_path(p, color);
            }
        },
    )
    .when(w > 0., |d| d.w(px(w)))
    .when(w <= 0., |d| d.w_full())
    .h(px(h))
}

/// A herdr-styled single line text field around a gpui-base input.
pub fn text_field(t: &Theme, id: impl Into<ElementId>, state: &Entity<InputState>) -> Stateful<Div> {
    let s = state.clone();
    let id: ElementId = id.into();
    div().id(id.clone()).w_full().child(
        InputBase::new(id)
            .w_full()
            .h(px(30.))
            .px(px(10.))
            .rounded(px(6.))
            .bg(t.control)
            .border_1()
            .border_color(t.border)
            .text_size(px(12.5))
            .styles({
                let ring = t.ring;
                move |styles| styles.focused(move |style| style.border_color(ring))
            })
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                s.update(cx, |state, cx| state.focus(window, cx));
            })
            .child(Input::new(state)),
    )
}

pub fn mono_field(t: &Theme, id: impl Into<ElementId>, state: &Entity<InputState>) -> Stateful<Div> {
    text_field(t, id, state).font_family(MONO)
}

/// Makes a styled input state.
pub fn input(window: &mut Window, cx: &mut App, placeholder: &str, value: &str) -> Entity<InputState> {
    let t = t(cx);
    let (placeholder, value) = (placeholder.to_owned(), value.to_owned());
    cx.new(|cx| {
        let mut state = InputState::new(window, cx).placeholder(placeholder).default_value(value);
        state.set_editor_style(editor_style(&t));
        state
    })
}

pub fn masked_input(window: &mut Window, cx: &mut App, placeholder: &str) -> Entity<InputState> {
    let t = t(cx);
    let placeholder = placeholder.to_owned();
    cx.new(|cx| {
        let mut state = InputState::new(window, cx).placeholder(placeholder).masked(true);
        state.set_editor_style(editor_style(&t));
        state
    })
}

pub fn editor_style(t: &Theme) -> InputEditorStyle {
    InputEditorStyle {
        foreground: t.foreground.into(),
        muted_foreground: t.dim.into(),
        selection: alpha(t.accent, 0.35),
        caret: t.foreground.into(),
        background: t.rail,
        editor_gutter_background: Some(t.rail),
        editor_active_line: Some(alpha(t.foreground, 0.04)),
        ..InputEditorStyle::default()
    }
}

pub fn value(state: &Entity<InputState>, cx: &App) -> String {
    state.read(cx).value().to_string()
}

/// Field label above an input.
pub fn field(t: &Theme, label: &str, required: bool, control: impl IntoElement) -> Div {
    v_flex()
        .w_full()
        .gap(px(6.))
        .child(
            h_flex()
                .gap(px(3.))
                .child(div().text_size(px(12.)).font_weight(FontWeight::MEDIUM).text_color(t.foreground).child(label.to_owned()))
                .when(required, |d| d.child(div().text_size(px(12.)).text_color(t.danger).child("*"))),
        )
        .child(control)
}

/// Monospace inline code chip.
pub fn code(t: &Theme, text: impl Into<SharedString>) -> Div {
    div().px(px(6.)).py(px(1.)).rounded(px(4.)).bg(t.control).border_1().border_color(t.subtle_border).font_family(MONO).text_size(px(11.5)).text_color(t.foreground).child(text.into())
}

/// A copyable code block.
pub fn code_block(t: &Theme, id: impl Into<ElementId>, text: impl Into<SharedString>) -> Stateful<Div> {
    let text: SharedString = text.into();
    let copy = text.clone();
    h_flex()
        .id(id)
        .w_full()
        .gap(px(10.))
        .px(px(12.))
        .py(px(8.))
        .rounded(px(6.))
        .bg(t.rail)
        .border_1()
        .border_color(t.subtle_border)
        .items_center()
        .child(div().flex_grow(1.).min_w_0().font_family(MONO).text_size(px(11.5)).line_height(px(17.)).text_color(t.foreground).child(text))
        .child(icon_button(t, "copy", "copy", "Copy", move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(copy.to_string()))))
}

/// A table header cell.
pub fn th(t: &Theme, label: impl Into<SharedString>) -> Div {
    div().text_size(px(11.)).font_weight(FontWeight::MEDIUM).text_color(t.dim).whitespace_nowrap().child(label.into())
}

/// A stat tile in the shared `tile` style: `label` above `value`, `sub` as the hint.
pub fn stat(t: &Theme, value: impl Into<SharedString>, label: impl Into<SharedString>, sub: impl Into<SharedString>, color: Hsla, icon_name: &str) -> Div {
    let label: SharedString = label.into();
    tile(t, icon_name, color, &label, value, sub)
}

/// The summary tile every section's stat row uses: icon chip, small label,
/// value, one-line hint. Tiles in a row share the width equally.
pub fn tile(t: &Theme, icon_name: &str, color: Hsla, label: &str, value: impl Into<SharedString>, hint: impl Into<SharedString>) -> Div {
    h_flex()
        .flex_1()
        .flex_basis(px(0.))
        .min_w(px(150.))
        .gap(px(11.))
        .px(px(13.))
        .py(px(10.))
        .rounded(px(8.))
        .border_1()
        .border_color(t.subtle_border)
        .bg(t.card)
        .items_center()
        .child(div().size(px(30.)).flex_none().rounded(px(7.)).bg(alpha(color, 0.12)).flex().items_center().justify_center().child(icon(icon_name, 15., color)))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(div().truncate().text_size(px(10.5)).font_weight(FontWeight::MEDIUM).text_color(t.dim).child(label.to_uppercase()))
                .child(div().truncate().text_size(px(17.)).line_height(px(22.)).font_weight(FontWeight::SEMIBOLD).text_color(t.foreground).child(value.into()))
                .child(div().truncate().text_size(px(11.5)).text_color(t.muted).child(hint.into())),
        )
}

/// Human byte sizes (1024 base, like `ls -h`).
pub fn bytes(n: f64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n;
    let mut i = 0;
    while v >= 1024.0 && i < units.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{} B", v as u64) } else if v >= 100.0 { format!("{:.0} {}", v, units[i]) } else { format!("{:.1} {}", v, units[i]) }
}

pub fn ago(secs: i64) -> String {
    let d = (crate::store::now() - secs).max(0);
    match d {
        0..=44 => "just now".into(),
        45..=3599 => format!("{}m ago", (d + 30) / 60),
        3600..=86399 => format!("{}h ago", d / 3600),
        _ => format!("{}d ago", d / 86400),
    }
}

pub fn duration(secs: u64) -> String {
    let (d, h, m, s) = (secs / 86400, secs / 3600 % 24, secs / 60 % 60, secs % 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{m}m {s:02}s")
    }
}

/// Deterministic avatar colour from a name (Herdr's space letters).
pub fn avatar_color(t: &Theme, name: &str) -> Hsla {
    let h = name.bytes().fold(7u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    let picks = [1, 2, 3, 4, 5, 6, 9, 10, 12, 13, 14];
    t.ansi[picks[(h as usize) % picks.len()]]
}

pub fn avatar(t: &Theme, name: &str, size: f32) -> Div {
    let letter = name.chars().next().map(|c| c.to_ascii_uppercase()).unwrap_or('?').to_string();
    div()
        .size(px(size))
        .flex_none()
        .rounded(px(4.))
        .bg(avatar_color(t, name))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(size * 0.6))
        .font_weight(FontWeight::BOLD)
        .text_color(on_color(avatar_color(t, name)))
        .child(letter)
}

/// Readable text on a solid `bg`: near-black on light colours, white on dark.
pub fn on_color(bg: Hsla) -> Hsla {
    let c = bg.to_rgb();
    let lin = |v: f32| if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) };
    let l = 0.2126 * lin(c.r) + 0.7152 * lin(c.g) + 0.0722 * lin(c.b);
    if l > 0.2 { gpui::hsla(0., 0., 0.08, 1.) } else { gpui::hsla(0., 0., 1., 1.) }
}
