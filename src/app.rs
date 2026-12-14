//! The window: Herdr's chrome sidebar (servers with their sections, then the
//! workspace pages), a rounded content pane, and a quiet status bar.

use crate::home::Home;
use crate::model::{self, HomePage, Model, Route};
use crate::overlay::Overlay;
use crate::theme::Theme;
use crate::ui;
use crate::workspace::{Conn, Section};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::{h_flex, v_flex};

actions!(rigs, [NewServer, ShowSettings, ToggleSidebar, ShowServers, CloseServer]);

#[cfg(debug_assertions)]
impl RigsApp {
    pub fn debug_start(&mut self, spec: String, window: &mut Window, cx: &mut Context<Self>) {
        // server:<name>[:cron[+new]]
        if let Some(rest) = spec.strip_prefix("server:") {
            let mut parts = rest.splitn(2, ':');
            let name = parts.next().unwrap_or("").to_owned();
            let tail = parts.next().unwrap_or("").to_owned();
            let Some(id) = self.model.read(cx).servers.iter().find(|s| s.name == name).map(|s| s.id) else { return };
            let (section, action) = tail.split_once('+').map(|(a, b)| (a.to_owned(), b.to_owned())).unwrap_or((tail.clone(), String::new()));
            let section = crate::workspace::Section::ALL
                .into_iter()
                .find(|s| s.label().eq_ignore_ascii_case(&section) || format!("{s:?}").eq_ignore_ascii_case(&section))
                .or_else(|| crate::mods::registry(cx).read(cx).by_name(&section).map(|m| crate::workspace::Section::Mod(m.id)));
            crate::model::open_server(window, cx, id, section);
            if !action.is_empty() {
                let action = action.clone();
                cx.spawn_in(window, async move |_, cx| {
                    for _ in 0..80 {
                        cx.background_executor().timer(std::time::Duration::from_millis(250)).await;
                        let done = cx
                            .update(|window, cx| {
                                let Some(w) = crate::model::model(cx).read(cx).workspaces.get(&id).cloned() else { return false };
                                let Some(view) = w.read(cx).views.get(&crate::workspace::Section::Cron).cloned() else { return false };
                                let Ok(v) = view.downcast::<crate::sections::cron::CronView>() else { return true };
                                v.update(cx, |v, cx| v.debug_action(&action, window, cx))
                            })
                            .unwrap_or(true);
                        if done {
                            break;
                        }
                    }
                })
                .detach();
            }
            return;
        }
        self.home.update(cx, |h, cx| h.debug_start(&spec, window, cx));
    }
}

pub struct RigsApp {
    model: Entity<Model>,
    overlay: Entity<Overlay>,
    home: Entity<Home>,
}

impl RigsApp {
    pub fn new(model: Entity<Model>, overlay: Entity<Overlay>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        cx.observe(&model, |_, _, cx| cx.notify()).detach();
        cx.observe(&overlay, |_, _, cx| cx.notify()).detach();
        cx.observe(&crate::forwards::manager(cx), |_, _, cx| cx.notify()).detach();
        cx.observe(&crate::mods::registry(cx), |_, _, cx| cx.notify()).detach();
        let home = cx.new(|cx| Home::new(window, cx));
        RigsApp { model, overlay, home }
    }

    fn drag_region(id: &'static str) -> Stateful<Div> {
        div().id(id).on_mouse_down(MouseButton::Left, |e, window, _| {
            if e.click_count >= 2 {
                window.titlebar_double_click();
            } else {
                window.start_window_move();
            }
        })
    }

    fn nav_item(t: &Theme, id: impl Into<ElementId>, icon: &'static str, label: impl Into<SharedString>, active: bool, indent: f32, trailing: Option<AnyElement>) -> Stateful<Div> {
        let hover = t.hover;
        h_flex()
            .id(id)
            .h(px(28.))
            .mx(px(6.))
            .pl(px(8. + indent))
            .pr(px(8.))
            .gap(px(8.))
            .rounded(px(6.))
            .items_center()
            .cursor_pointer()
            .when(active, |d| d.bg(t.selected))
            .when(!active, |d| d.hover(move |s| s.bg(hover)))
            .child(ui::icon(icon, 14., if active { t.foreground } else { t.muted }))
            .child(
                div()
                    .flex_grow(1.)
                    .min_w_0()
                    .truncate()
                    .text_size(px(13.))
                    .font_weight(if active { FontWeight::MEDIUM } else { FontWeight::NORMAL })
                    .text_color(if active { t.foreground } else { t.muted })
                    .child(label.into()),
            )
            .when_some(trailing, |d, x| d.child(x))
    }

    fn section_label(t: &Theme, label: &str, action: Option<AnyElement>) -> Div {
        h_flex()
            .h(px(26.))
            .px(px(14.))
            .mt(px(10.))
            .items_center()
            .justify_between()
            .child(div().text_size(px(11.5)).font_weight(FontWeight::MEDIUM).text_color(t.chrome_dim).child(label.to_owned()))
            .when_some(action, |d, a| d.child(a))
    }

    fn render_sidebar(&self, t: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let m = self.model.read(cx);
        let route = m.route;
        let mut list: Vec<AnyElement> = vec![];
        let mut servers = m.servers.clone();
        servers.sort_by_key(|s| s.name.to_lowercase());
        for s in &servers {
            let id = s.id;
            let ws = m.workspaces.get(&id).cloned();
            let open = ws.is_some();
            let folded = m.folded.contains(&id);
            let active_server = route == Route::Server(id);
            let (status, sec) = match &ws {
                Some(w) => {
                    let w = w.read(cx);
                    (Some(w.status_color(t)), Some(w.section))
                }
                None => (None, None),
            };
            let hover = t.hover;
            let row = h_flex()
                .id(SharedString::from(format!("srv-{id}")))
                .h(px(30.))
                .mx(px(6.))
                .px(px(8.))
                .gap(px(8.))
                .rounded(px(6.))
                .items_center()
                .cursor_pointer()
                .when(active_server && !open, |d| d.bg(t.selected))
                .hover(move |st| st.bg(hover))
                .on_click(move |e, window, cx| {
                    if open && e.click_count() == 1 && cx.global_model_route() == Route::Server(id) {
                        model::model(cx).update(cx, |m, cx| {
                            if !m.folded.remove(&id) {
                                m.folded.insert(id);
                            }
                            cx.notify();
                        });
                    } else {
                        model::open_server(window, cx, id, None);
                    }
                })
                .child(ui::avatar(t, &s.name, 16.))
                .child(div().flex_grow(1.).min_w_0().truncate().text_size(px(13.)).font_weight(FontWeight::MEDIUM).text_color(t.foreground).child(s.name.clone()))
                .when_some(status, |d, c| d.child(ui::dot(c, 6.)))
                .when(open, |d| d.child(ui::icon(if folded { "chevron-right" } else { "chevron-down" }, 12., t.chrome_dim)));
            list.push(row.into_any_element());
            if open && !folded {
                let mod_sections = ws.as_ref().map(|w| w.read(cx).mod_sections(cx)).unwrap_or_default();
                for section in Section::ALL.into_iter().chain(mod_sections) {
                    let active = active_server && sec == Some(section);
                    list.push(
                        Self::nav_item(t, SharedString::from(format!("sec-{id}-{section:?}")), section.icon(), section.label(), active, 14., None)
                            .on_click(move |_, window, cx| model::open_server(window, cx, id, Some(section)))
                            .into_any_element(),
                    );
                }
            }
        }
        if servers.is_empty() {
            list.push(div().px(px(14.)).py(px(6.)).text_size(px(12.)).text_color(t.chrome_dim).child("No servers yet").into_any_element());
        }

        let home_item = |page: HomePage, icon: &'static str, label: &'static str, trailing: Option<AnyElement>| {
            Self::nav_item(t, SharedString::from(format!("home-{page:?}")), icon, label, route == Route::Home(page), 0., trailing).on_click(move |_, _, cx| model::go(cx, Route::Home(page)))
        };
        let count = servers.len();
        let workspace_mods: Vec<(u32, &'static str, &'static str)> = crate::mods::registry(cx).read(cx).workspace_mods().map(|m| (m.id, crate::mods::label(m.id), crate::mods::icon(m.id))).collect();
        v_flex()
            .w(px(236.))
            .h_full()
            .flex_none()
            .bg(t.chrome)
            .child(
                Self::drag_region("sidebar-top")
                    .h(px(38.))
                    .flex_none()
                    .pl(px(80.))
                    .pr(px(8.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(h_flex().gap(px(5.)).items_center().child(ui::logo(20.)).child(div().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).text_color(t.foreground).child("Rigs")))
                    .child(ui::icon_button(t, "hide-sidebar", "panel-left", "Hide sidebar  ⌘\\", |_, _, cx| model::update_settings(cx, |s| s.sidebar_collapsed = true))),
            )
            .child(
                div()
                    .id("sidebar-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .pb(px(8.))
                    .child(Self::section_label(t, "Servers", Some(ui::icon_button(t, "add-server", "plus", "Add server  ⌘N", |_, window, cx| crate::connection::open(window, cx, None)).into_any_element())))
                    .children(list)
                    .child(Self::section_label(t, "Workspace", None))
                    .child(home_item(HomePage::Servers, "layout-grid", "All Servers", Some(div().text_size(px(11.)).text_color(t.chrome_dim).child(count.to_string()).into_any_element())))
                    .child(home_item(HomePage::SshSetup, "key-round", "SSH Setup", None))
                    .child(home_item(HomePage::Forwards, "network", "Port Forwarding", {
                        let n = crate::forwards::running(cx);
                        (n > 0).then(|| h_flex().gap(px(4.)).items_center().child(ui::dot(t.success, 6.)).child(div().text_size(px(11.)).text_color(t.chrome_dim).child(n.to_string())).into_any_element())
                    }))
                    .child(home_item(HomePage::Scripts, "file-code", "Script Directory", None))
                    .child(home_item(HomePage::Access, "users", "Access", None))
                    .child(home_item(HomePage::Channels, "bell", "Alert Channels", None))
                    .children(workspace_mods.into_iter().map(|(id, title, icon)| {
                        Self::nav_item(t, SharedString::from(format!("home-mod-{id}")), icon, title, route == Route::Home(HomePage::Mod(id)), 0., None)
                            .on_click(move |_, _, cx| model::go(cx, Route::Home(HomePage::Mod(id))))
                    }))
                    .child(home_item(HomePage::Mods, "puzzle", "Mods", {
                        let n = crate::mods::registry(cx).read(cx).mods.iter().filter(|m| m.enabled).count();
                        (n > 0).then(|| div().text_size(px(11.)).text_color(t.chrome_dim).child(n.to_string()).into_any_element())
                    })),
            )
            .child(
                v_flex()
                    .flex_none()
                    .py(px(8.))
                    .border_t_1()
                    .border_color(t.border)
                    .child(home_item(HomePage::Settings, "settings", "Settings", None))
                    .child(Self::nav_item(t, "add-machine", "plus", "Add server", false, 0., None).on_click(|_, window, cx| crate::connection::open(window, cx, None))),
            )
    }

    fn render_status(&self, t: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let m = self.model.read(cx);
        let connected = m.workspaces.values().filter(|w| matches!(w.read(cx).conn, Conn::Connected(_))).count();
        let left = match m.route {
            Route::Server(id) => m.workspaces.get(&id).map(|w| {
                let w = w.read(cx);
                let os = w.info.os.clone();
                h_flex()
                    .gap(px(8.))
                    .items_center()
                    .child(ui::icon("server", 12., t.dim))
                    .child(w.server.address())
                    .when(!os.is_empty(), |d| d.child(div().text_color(t.chrome_dim).child("·")).child(os))
                    .when(!w.info.kernel.is_empty(), |d| d.child(div().text_color(t.chrome_dim).child("·")).child(w.info.kernel.clone()))
                    .into_any_element()
            }),
            Route::Home(_) => None,
        }
        .unwrap_or_else(|| h_flex().gap(px(6.)).items_center().child(ui::icon("monitor", 12., t.dim)).child("This Mac").into_any_element());
        h_flex()
            .h(px(26.))
            .flex_none()
            .px(px(12.))
            .items_center()
            .justify_between()
            .text_size(px(11.5))
            .text_color(t.dim)
            .child(left)
            .child(
                h_flex()
                    .gap(px(10.))
                    .items_center()
                    .child(h_flex().gap(px(5.)).items_center().child(ui::dot(if connected > 0 { t.success } else { t.idle }, 6.)).child(format!("{connected} connected")))
                    .child(div().text_color(t.chrome_dim).child("⌘N add server")),
            )
    }
}

trait RouteExt {
    fn global_model_route(&self) -> Route;
}

impl RouteExt for App {
    fn global_model_route(&self) -> Route {
        model::model(self).read(self).route
    }
}

impl Render for RigsApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let m = self.model.read(cx);
        let collapsed = m.settings.sidebar_collapsed;
        let main: AnyElement = match m.route {
            Route::Home(_) => self.home.clone().into_any_element(),
            Route::Server(id) => match m.workspaces.get(&id) {
                Some(w) => w.clone().into_any_element(),
                None => self.home.clone().into_any_element(),
            },
        };
        div()
            .size_full()
            .relative()
            .bg(t.chrome)
            .font_family(crate::theme::SANS)
            .text_color(t.foreground)
            .key_context("Rigs")
            .on_action(|_: &NewServer, window, cx| crate::connection::open(window, cx, None))
            .on_action(|_: &ShowSettings, _, cx| model::go(cx, Route::Home(HomePage::Settings)))
            .on_action(|_: &ShowServers, _, cx| model::go(cx, Route::Home(HomePage::Servers)))
            .on_action(|_: &ToggleSidebar, _, cx| model::update_settings(cx, |s| s.sidebar_collapsed = !s.sidebar_collapsed))
            .on_action(|_: &CloseServer, _, cx| {
                if let Route::Server(id) = model::model(cx).read(cx).route {
                    model::close_server(cx, id);
                }
            })
            .child(
                h_flex()
                    .size_full()
                    .when(!collapsed, |d| d.child(self.render_sidebar(&t, cx)))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .when(collapsed, |d| {
                                d.child(
                                    Self::drag_region("collapsed-top")
                                        .h(px(34.))
                                        .flex_none()
                                        .pl(px(80.))
                                        .flex()
                                        .items_center()
                                        .child(ui::icon_button(&t, "show-sidebar", "panel-left", "Show sidebar  ⌘\\", |_, _, cx| model::update_settings(cx, |s| s.sidebar_collapsed = false))),
                                )
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .when(!collapsed, |d| d.pt(px(8.)))
                                    .pr(px(8.))
                                    .when(collapsed, |d| d.pl(px(8.)))
                                    .child(div().size_full().rounded(px(11.)).border_1().border_color(t.border).bg(t.background).overflow_hidden().child(main)),
                            )
                            .child(self.render_status(&t, cx)),
                    ),
            )
            .child(self.overlay.clone())
    }
}
