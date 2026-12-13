//! Alerts: checks Rigs runs on this server over SSH while it is open, and the
//! messages it sends to Alert Channels and Notification Center when one trips.
//! The engine (templates, probes, state, delivery) is in alerts_engine.rs;
//! this file is the section and the set-alert dialog.

#[path = "alerts_engine.rs"]
pub mod engine;

use super::Ctx;
use crate::model::{HomePage, Route};
use crate::overlay;
use crate::theme::{MONO, Theme, alpha};
use crate::ui::{self, Tone};
use engine::{Hub, Kind, Rule, TEMPLATES, Template};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::input::{InputEvent, InputState};
use gpui_base::{h_flex, v_flex};
use std::collections::BTreeMap;
use std::rc::Rc;
use uuid::Uuid;

#[allow(unused_imports)]
pub use engine::{request_open, template_status};

#[derive(Clone, Default)]
struct Caps {
    user: String,
    root: bool,
    systemd: bool,
    curl: bool,
    openssl: bool,
    journal: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    On,
    NotSet,
    Issues,
}

/// What a rule's row says about it.
struct Health {
    label: &'static str,
    tone: Tone,
    detail: String,
    issue: bool,
}

fn health(r: &Rule, running: bool) -> Health {
    let st = &r.state;
    let h = |label, tone, detail: String, issue| Health { label, tone, detail, issue };
    if !r.enabled {
        return h("Paused", Tone::Muted, "Settings kept. Switch it on to check again.".into(), false);
    }
    if !st.last_error.is_empty() {
        return h("Check failed", Tone::Danger, st.last_error.clone(), true);
    }
    if st.status == "setup" {
        return h("Check failed", Tone::Danger, format!("A tool or permission it needs is missing on the server. {}", st.last_summary), true);
    }
    if !st.delivery_failed.is_empty() {
        return h("Delivery failed", Tone::Danger, format!("{} could not be reached.", st.delivery_failed.join(", ")), true);
    }
    if running && st.last_check == 0 {
        return h("Checking…", Tone::Accent, String::new(), false);
    }
    match st.status.as_str() {
        "alert" => h("Alerting", Tone::Warn, format!("Started {}", ui::ago(st.since)), false),
        "pending" => h("Over the limit", Tone::Warn, format!("Check {} of {} before alerting", st.count, r.param("sustainedChecks")), false),
        _ if st.last_check == 0 => h("First check soon", Tone::Accent, String::new(), false),
        _ if st.last_fired > 0 => h("Watching", Tone::Success, format!("Last alert {}", ui::ago(st.last_fired)), false),
        _ => h("Watching", Tone::Success, format!("Checked {}", ui::ago(st.last_check)), false),
    }
}

pub struct AlertsView {
    ctx: Ctx,
    hub: Entity<Hub>,
    caps: Option<Caps>,
    caps_error: Option<String>,
    loading: bool,
    filter: Filter,
    group: String,
    _obs: Subscription,
    _clock: Task<()>,
}

impl AlertsView {
    pub fn new(ctx: Ctx, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let hub = engine::hub(cx);
        let obs = cx.observe(&hub, |_, _, cx| cx.notify());
        // Repaint now and then so "checked 2m ago" stays true.
        let clock = crate::remote::every(cx, 30, |v: &mut Self, cx| {
            if super::is_visible(&v.ctx, crate::workspace::Section::Alerts, cx) {
                cx.notify();
            }
        });
        let mut v = AlertsView { ctx, hub, caps: None, caps_error: None, loading: false, filter: Filter::All, group: "all".into(), _obs: obs, _clock: clock };
        v.load(cx);
        v
    }

    fn sid(&self) -> Uuid {
        self.ctx.server.id
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.loading = true;
        cx.notify();
        crate::remote::exec(cx, &self.ctx.session, engine::CAPS, |v: &mut Self, out, _| {
            v.loading = false;
            match out {
                Ok(o) if o.stdout.contains("@@USER") => {
                    let has = |k: &str| o.stdout.lines().any(|l| l.trim() == format!("@@{k}"));
                    let user_line = o.stdout.lines().find_map(|l| l.strip_prefix("@@USER ")).unwrap_or("");
                    let mut it = user_line.split_whitespace();
                    let user = it.next().unwrap_or("").to_owned();
                    let root = it.next() == Some("0");
                    v.caps = Some(Caps { user, root, systemd: has("SYSTEMD"), curl: has("CURL"), openssl: has("OPENSSL"), journal: has("JOURNAL") });
                    v.caps_error = None;
                }
                Ok(o) => v.caps_error = Some(if o.stderr.trim().is_empty() { "The server returned nothing.".into() } else { o.stderr.trim().to_owned() }),
                Err(e) => v.caps_error = Some(format!("{e:#}")),
            }
        })
        .detach();
    }

    fn sudo_ok(&self) -> bool {
        self.ctx.info.sudo == "yes" || self.ctx.session.has_sudo_password()
    }

    fn open_dialog(&mut self, tpl: &'static Template, editing: Option<Rule>, duplicate: bool, window: &mut Window, cx: &mut Context<Self>) {
        let caps = self.caps.clone().unwrap_or_default();
        let (sid, server, hub, sudo) = (self.sid(), self.ctx.server.name.clone(), self.hub.clone(), self.sudo_ok());
        let d = cx.new(|cx| SetAlertDialog::new(sid, server, hub, tpl, editing, duplicate, caps, sudo, window, cx));
        overlay::open_modal(cx, d.into());
    }

    fn open_for_template(&mut self, tid: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tpl) = engine::template(tid) else { return };
        let rules: Vec<Rule> = self.hub.read(cx).rules(self.sid()).into_iter().filter(|r| r.template == tid).collect();
        match rules.len() {
            0 => self.open_dialog(tpl, None, false, window, cx),
            1 => self.open_dialog(tpl, rules.into_iter().next(), false, window, cx),
            _ => {
                self.group = tpl.group.into();
                self.filter = Filter::All;
                cx.notify();
            }
        }
    }

    fn remove(&mut self, r: Rule, cx: &mut Context<Self>) {
        let names: Vec<String> = r.channels.iter().filter_map(|id| self.hub.read(cx).channels().iter().find(|c| c.id == *id).map(|c| c.name.clone())).collect();
        let body = format!(
            "Rigs stops checking it{}. Switching it off instead keeps its settings.",
            if names.is_empty() { String::new() } else { format!(", and {} stop hearing from it", names.join(", ")) }
        );
        let (hub, sid, label) = (self.hub.clone(), self.sid(), r.label());
        overlay::confirm(cx, format!("Remove {label}?"), body, None, "Remove", true, move |_, cx| {
            hub.update(cx, |h, cx| h.remove(sid, r.id, cx));
            overlay::ok(cx, format!("{label} removed."));
        });
    }

    fn toggle(&mut self, r: Rule, cx: &mut Context<Self>) {
        let on = !r.enabled;
        let label = r.label();
        let sid = self.sid();
        self.hub.update(cx, |h, cx| h.set_enabled(sid, r.id, on, cx));
        overlay::ok(cx, if on { format!("{label} is on again.") } else { format!("{label} paused.") });
    }

    fn render_card(&self, t: &Theme, tpl: &'static Template, rule: Option<&Rule>, idx: usize, cx: &mut Context<Self>) -> AnyElement {
        let hub = self.hub.read(cx);
        let caps = self.caps.clone().unwrap_or_default();
        let no_systemd = tpl.systemd && !caps.systemd;
        let color = match rule {
            Some(r) if r.enabled => t.success,
            Some(_) => t.dim,
            None => t.dim,
        };
        let title = match rule.and_then(|r| engine::chip(&r.template, &r.params)) {
            Some(c) => h_flex().gap(px(6.)).items_center().min_w_0().child(div().text_size(px(13.)).font_weight(FontWeight::MEDIUM).text_color(t.foreground).child(tpl.name)).child(ui::pill(t, c, Tone::Muted)),
            None => h_flex().child(div().text_size(px(13.)).font_weight(FontWeight::MEDIUM).text_color(t.foreground).child(tpl.name)),
        };
        let line = match rule {
            Some(r) => engine::watching(r),
            None => tpl.summary.to_owned(),
        };
        let toggle: AnyElement = match rule {
            Some(r) => {
                let r2 = r.clone();
                ui::toggle(t, ("al-on", idx), r.enabled, cx.listener(move |v, _, _, cx| v.toggle(r2.clone(), cx))).into_any_element()
            }
            None if no_systemd => div().child(ui::toggle(t, ("al-on", idx), false, |_, _, _| {}).opacity(0.4)).into_any_element(),
            None => ui::toggle(t, ("al-on", idx), false, cx.listener(move |v, _, window, cx| v.open_dialog(tpl, None, false, window, cx))).into_any_element(),
        };
        let mut card = v_flex()
            .id(("al-card", idx))
            .min_w_0()
            .p(px(12.))
            .gap(px(10.))
            .rounded(px(10.))
            .border_1()
            .border_color(t.subtle_border)
            .bg(t.card)
            .child(
                h_flex()
                    .gap(px(10.))
                    .items_start()
                    .child(div().size(px(30.)).flex_none().rounded(px(7.)).bg(alpha(color, 0.12)).flex().items_center().justify_center().child(ui::icon(tpl.icon, 14., color)))
                    .child(v_flex().flex_1().min_w_0().gap(px(2.)).child(title).child(div().text_size(px(11.5)).line_height(px(16.)).text_color(t.muted).child(line)))
                    .child(toggle),
            );
        match rule {
            None => {
                let mut foot = h_flex().mt_auto().gap(px(8.)).items_center().child(ui::icon("clock", 12., t.dim)).child(div().text_size(px(11.5)).text_color(t.dim).child(engine::schedule_label(tpl.interval))).child(div().flex_1());
                if no_systemd {
                    foot = foot.child(div().text_size(px(11.5)).text_color(t.dim).child("No systemd on this server"));
                } else {
                    foot = foot.child(ui::button(("al-setup", idx), "Set up").icon("bell").small().on_click(cx.listener(move |v, _, window, cx| v.open_dialog(tpl, None, false, window, cx))).render(t));
                }
                card = card.child(foot);
            }
            Some(r) => {
                let running = hub.is_running(r.id);
                let testing = hub.is_testing(r.id);
                let hl = health(r, running);
                let chans: Vec<(String, &'static str, Hsla, bool)> = r
                    .channels
                    .iter()
                    .map(|id| match hub.channels().iter().find(|c| c.id == *id) {
                        Some(c) => (c.name.clone(), crate::channels::kind_icon(&c.kind), crate::channels::kind_color(t, &c.kind), c.enabled),
                        None => ("Unknown channel".into(), "circle-alert", t.danger, false),
                    })
                    .collect();
                let mac = r.notify_mac;
                let mut dest = h_flex().gap(px(6.)).items_center().min_w_0();
                if chans.is_empty() && !mac {
                    dest = dest.child(ui::pill(t, "No channels", Tone::Danger));
                }
                for (name, icon, c, enabled) in chans.iter().take(2) {
                    dest = dest.child(h_flex().gap(px(4.)).items_center().child(ui::icon(icon, 11., *c)).child(div().text_size(px(11.5)).text_color(if *enabled { t.muted } else { t.dim }).child(name.clone())));
                }
                if chans.len() > 2 {
                    dest = dest.child(div().text_size(px(11.5)).text_color(t.dim).child(format!("+{}", chans.len() - 2)));
                }
                if mac {
                    dest = dest.child(h_flex().gap(px(4.)).items_center().child(ui::icon("monitor", 11., t.dim)).child(div().text_size(px(11.5)).text_color(t.dim).child("Mac")));
                }
                if !r.state.last_summary.is_empty() && r.enabled {
                    card = card.child(div().px(px(8.)).py(px(5.)).rounded(px(6.)).bg(t.control).truncate().text_size(px(11.5)).font_family(MONO).text_color(t.muted).child(r.state.last_summary.clone()));
                }
                let tc = ui::tone_color(t, hl.tone);
                let status = h_flex()
                    .gap(px(6.))
                    .items_center()
                    .min_w_0()
                    .child(if running { ui::spinner(SharedString::from(format!("al-spin-{idx}")), 11., t.accent).into_any_element() } else { ui::dot(tc, 7.).into_any_element() })
                    .child(div().flex_none().text_size(px(11.5)).font_weight(FontWeight::MEDIUM).text_color(tc).child(hl.label))
                    .when(!hl.detail.is_empty(), |d| d.child(div().truncate().text_size(px(11.5)).text_color(t.dim).child(hl.detail.clone())));
                let (r1, r2, r3, r4, r5, r6) = (r.clone(), r.clone(), r.clone(), r.clone(), r.clone(), r.clone());
                let weak = cx.entity().downgrade();
                let (hub_e, sid) = (self.hub.clone(), self.sid());
                let mut items: Vec<(&'static str, String, bool, Rc<dyn Fn(&mut Window, &mut App)>)> = vec![];
                items.push(("refresh-cw", "Check now".into(), false, Rc::new(move |_, cx| hub_e.update(cx, |h, cx| h.check(sid, r3.id, false, cx)))));
                if engine::repeatable(tpl) {
                    let w = weak.clone();
                    items.push(("copy", "Duplicate".into(), false, Rc::new(move |window, cx| {
                        let r = r4.clone();
                        let _ = w.update(cx, |v, cx| v.open_dialog(tpl, Some(r), true, window, cx));
                    })));
                    let w = weak.clone();
                    items.push(("plus", "Add another".into(), false, Rc::new(move |window, cx| {
                        let _ = w.update(cx, |v, cx| v.open_dialog(tpl, None, false, window, cx));
                    })));
                }
                let w = weak.clone();
                items.push(("trash-2", "Remove".into(), true, Rc::new(move |_, cx| {
                    let r = r5.clone();
                    let _ = w.update(cx, |v, cx| v.remove(r, cx));
                })));
                let tt = t.clone();
                let menu_id: SharedString = format!("al-menu-{idx}").into();
                card = card
                    .child(h_flex().mt_auto().gap(px(10.)).items_center().child(ui::icon("clock", 12., t.dim)).child(div().flex_none().text_size(px(11.5)).text_color(t.dim).child(engine::schedule_label(r.interval))).child(div().w(px(1.)).h(px(12.)).bg(t.subtle_border)).child(dest))
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .items_center()
                            .child(div().flex_1().min_w_0().child(status))
                            .child(ui::button(("al-test", idx), "Send test").icon("send").small().loading(testing).disabled(running || !r.enabled).tooltip("Runs the check once now and sends the result to its channels, marked as a test").on_click(cx.listener(move |v, _, _, cx| {
                                let sid = v.sid();
                                v.hub.update(cx, |h, cx| h.check(sid, r1.id, true, cx));
                            })).render(t))
                            .child(ui::icon_button(t, ("al-edit", idx), "pencil", "Edit", cx.listener(move |v, _, window, cx| v.open_dialog(tpl, Some(r2.clone()), false, window, cx))))
                            .child(ui::menu(t, menu_id.clone(), move |_| ui::icon_button(&tt, menu_id.clone(), "ellipsis", "More", |_, _, _| {}).into_any_element(), items)),
                    );
                let _ = r6;
            }
        }
        card.into_any_element()
    }
}

impl Render for AlertsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let sid = self.sid();
        // A "Set alert" button elsewhere asked for a template.
        if let Some((s, tid)) = self.hub.read(cx).pending_open.clone() {
            if s == sid && self.caps.is_some() {
                self.hub.update(cx, |h, _| h.pending_open = None);
                cx.defer_in(window, move |v, window, cx| v.open_for_template(&tid, window, cx));
            }
        }
        if self.caps.is_none() {
            if let Some(e) = &self.caps_error {
                return super::page("alerts")
                    .child(ui::empty_state(
                        &t,
                        "triangle-alert",
                        "Couldn't load this server's alerts",
                        format!("{e} Nothing on the server was changed."),
                        vec![ui::button("al-retry", "Retry").icon("refresh-cw").loading(self.loading).on_click(cx.listener(|v, _, _, cx| v.load(cx))).render(&t).into_any_element()],
                    ))
                    .into_any_element();
            }
            return super::page("alerts")
                .child(
                    v_flex()
                        .gap(px(14.))
                        .child(h_flex().justify_between().child(ui::skeleton(&t, px(160.).into(), 24.)).child(ui::skeleton(&t, px(220.).into(), 26.)))
                        .child(ui::skeleton(&t, relative(1.).into(), 54.))
                        .child(ui::skeleton(&t, px(360.).into(), 28.))
                        .child(div().grid().grid_cols(3).gap(px(12.)).children((0..6).map(|_| ui::skeleton(&t, relative(1.).into(), 120.)))),
                )
                .into_any_element();
        }
        let caps = self.caps.clone().unwrap_or_default();
        let hub = self.hub.read(cx);
        let rules = hub.rules(sid);
        let events = hub.events(sid);
        let channels_n = hub.channels().len();
        let any_running = hub.any_running(sid);
        let notifications = crate::model::settings(cx).notifications;

        // Rows: each template's rules, or one "not set up" placeholder.
        let mut rows: Vec<(&'static Template, Option<Rule>)> = vec![];
        for tpl in TEMPLATES {
            let mut mine: Vec<Rule> = rules.iter().filter(|r| r.template == tpl.id).cloned().collect();
            mine.sort_by_key(|r| tpl.keys.iter().map(|k| format!("{:0>6}", r.param(k))).collect::<Vec<_>>());
            if mine.is_empty() {
                rows.push((tpl, None));
            } else {
                rows.extend(mine.into_iter().map(|r| (tpl, Some(r))));
            }
        }
        let is_issue = |r: &Option<Rule>| r.as_ref().is_some_and(|r| health(r, false).issue);
        let n_on = rows.iter().filter(|(_, r)| r.as_ref().is_some_and(|r| r.enabled)).count();
        let n_notset = rows.iter().filter(|(_, r)| r.is_none()).count();
        let n_issues = rows.iter().filter(|(_, r)| is_issue(r)).count();
        let filter = self.filter;
        let group = self.group.clone();
        let shown: Vec<(usize, &'static Template, Option<Rule>)> = rows
            .iter()
            .enumerate()
            .filter(|(_, (tpl, _))| group == "all" || tpl.group == group)
            .filter(|(_, (_, r))| match filter {
                Filter::All => true,
                Filter::On => r.as_ref().is_some_and(|r| r.enabled),
                Filter::NotSet => r.is_none(),
                Filter::Issues => is_issue(r),
            })
            .map(|(i, (tpl, r))| (i, *tpl, r.clone()))
            .collect();

        // Header.
        let mut pills = h_flex().gap(px(6.)).items_center().child(ui::pill(&t, if n_on > 0 { format!("{n_on} on") } else { "Nothing on yet".into() }, if n_on > 0 { Tone::Success } else { Tone::Muted }));
        if n_issues > 0 {
            pills = pills.child(ui::pill(&t, format!("{n_issues} need{} attention", if n_issues == 1 { "s" } else { "" }), Tone::Danger));
        }
        let add_items: Vec<(&'static str, String, bool, Rc<dyn Fn(&mut Window, &mut App)>)> = TEMPLATES
            .iter()
            .filter(|tpl| engine::repeatable(tpl) || !rules.iter().any(|r| r.template == tpl.id))
            .filter(|tpl| !(tpl.systemd && !caps.systemd))
            .map(|tpl| {
                let w = cx.entity().downgrade();
                let f: Rc<dyn Fn(&mut Window, &mut App)> = Rc::new(move |window, cx| {
                    let _ = w.update(cx, |v, cx| v.open_dialog(tpl, None, false, window, cx));
                });
                (tpl.icon, tpl.name.to_string(), false, f)
            })
            .collect();
        let tt = t.clone();
        let add_menu = ui::menu(&t, "al-add", move |_| ui::primary("al-add-btn", "Add alert").icon("plus").render(&tt).into_any_element(), add_items).into_any_element();
        let header = ui::page_header(
            &t,
            "Alerts",
            Some(format!("Checks Rigs runs on {} over SSH, as {}. Nothing is installed on the server.", self.ctx.server.name, if caps.user.is_empty() { self.ctx.server.user.clone() } else { caps.user.clone() }).into()),
            vec![
                pills.into_any_element(),
                ui::button("al-channels", "Alert Channels").icon("bell").on_click(|_, _, cx| crate::model::go(cx, Route::Home(HomePage::Channels))).render(&t).into_any_element(),
                ui::button("al-check", "Check now").icon("refresh-cw").loading(any_running).disabled(n_on == 0).tooltip("Runs every alert that is on, now").on_click(cx.listener(|v, _, _, cx| {
                    let sid = v.sid();
                    v.hub.update(cx, |h, cx| h.check_all(sid, cx));
                    v.load(cx);
                })).render(&t).into_any_element(),
                add_menu,
            ],
        );

        let mut page = v_flex().gap(px(16.)).child(header);
        page = page.when(channels_n > 0, |p| p.child(ui::notice(
            &t,
            Tone::Accent,
            "info",
            "Alerts fire only while Rigs is running and connected to this server. Rigs runs each check over SSH on its schedule and sends the message from this Mac; when Rigs quits or the connection drops, checks pause.",
            None,
        )));
        if channels_n == 0 {
            let text = if notifications {
                "No alert channels yet, so alerts only show as notifications on this Mac. Add Slack, Discord, Telegram or a webhook to hear about them elsewhere. Checks run from this Mac over SSH while Rigs is open."
            } else {
                "No alert channels yet, and macOS notifications are off in Settings, so alerts would reach no one. Add a channel first."
            };
            page = page.child(ui::notice(
                &t,
                if notifications { Tone::Warn } else { Tone::Danger },
                "bell-off",
                text,
                Some(ui::button("al-go-ch", "Add a channel").small().on_click(|_, _, cx| crate::model::go(cx, Route::Home(HomePage::Channels))).render(&t).into_any_element()),
            ));
        }
        let needs_logs_note = !caps.root && !caps.journal && !self.sudo_ok();
        if needs_logs_note && rules.iter().any(|r| r.tpl().is_some_and(|t| t.needs_logs)) {
            page = page.child(ui::notice(&t, Tone::Warn, "lock", format!("{} can't read the system log and has no passwordless sudo, so the OOM, SSH and backup checks may fail. Add {} to the adm and systemd-journal groups, or enter the sudo password once in another section.", caps.user, caps.user), None));
        }

        // Filters.
        let w = cx.entity().downgrade();
        let mut opts: Vec<(Filter, String)> = vec![(Filter::All, format!("All {}", rows.len())), (Filter::On, format!("On {n_on}")), (Filter::NotSet, format!("Not set up {n_notset}"))];
        if n_issues > 0 || filter == Filter::Issues {
            opts.push((Filter::Issues, format!("Issues {n_issues}")));
        }
        let opt_refs: Vec<(Filter, &str)> = opts.iter().map(|(f, l)| (*f, l.as_str())).collect();
        let seg = ui::segmented(&t, "al-filter", &opt_refs, &filter, {
            let w = w.clone();
            move |f, _, cx| {
                let _ = w.update(cx, |v, cx| {
                    v.filter = f;
                    cx.notify();
                });
            }
        });
        let mut groups: Vec<(String, String)> = vec![("all".into(), "All categories".into())];
        groups.extend(engine::GROUPS.iter().map(|(id, l)| (id.to_string(), l.to_string())));
        let cat = ui::dropdown(&t, "al-cat", Some("Category"), groups, &group, {
            let w = w.clone();
            move |g, _, cx| {
                let _ = w.update(cx, |v, cx| {
                    v.group = g;
                    cx.notify();
                });
            }
        });
        page = page.child(h_flex().gap(px(10.)).items_center().child(seg).child(cat));

        // Cards by group.
        if shown.is_empty() {
            let (title, body) = match filter {
                Filter::On => ("No alerts are on yet", "Switch one on and it shows up here."),
                Filter::NotSet => ("Every alert is set up", "Use Add alert to watch another service, site, disk or limit."),
                Filter::Issues => ("Nothing needs attention", "Every alert that is on is healthy."),
                Filter::All => ("No alerts in this category", "Pick another category to see more."),
            };
            page = page.child(ui::card(
                &t,
                vec![ui::empty_state(
                    &t,
                    "bell",
                    title,
                    body,
                    vec![ui::button("al-show-all", "Show all alerts").on_click(cx.listener(|v, _, _, cx| {
                        v.filter = Filter::All;
                        v.group = "all".into();
                        cx.notify();
                    })).render(&t).into_any_element()],
                )
                .into_any_element()],
            ));
        } else {
            for (gid, glabel) in engine::GROUPS {
                let in_group: Vec<&(usize, &'static Template, Option<Rule>)> = shown.iter().filter(|(_, tpl, _)| tpl.group == gid).collect();
                if in_group.is_empty() {
                    continue;
                }
                let total = rows.iter().filter(|(tpl, _)| tpl.group == gid).count();
                let cards: Vec<AnyElement> = in_group.iter().map(|(i, tpl, r)| self.render_card(&t, tpl, r.as_ref(), *i, cx)).collect();
                page = page.child(v_flex().child(ui::heading(&t, glabel, Some(format!("{total}").into()))).child(div().grid().grid_cols(3).gap(px(12.)).children(cards)));
            }
        }

        // Recent alerts.
        let ev_rows: Vec<AnyElement> = if events.is_empty() {
            vec![div().px(px(14.)).py(px(14.)).text_size(px(12.)).text_color(t.muted).child("Nothing sent yet. Messages Rigs sends for this server show up here.").into_any_element()]
        } else {
            events
                .iter()
                .take(15)
                .enumerate()
                .map(|(i, e)| {
                    let (label, tone) = match e.kind.as_str() {
                        "alert" => ("Alert", Tone::Danger),
                        "still" => ("Still", Tone::Warn),
                        "recovered" => ("Recovered", Tone::Success),
                        "setup" => ("Can't run", Tone::Muted),
                        _ => ("Test", Tone::Accent),
                    };
                    let mut sent = vec![];
                    if e.delivered > 0 {
                        sent.push(format!("{} channel{}", e.delivered, if e.delivered == 1 { "" } else { "s" }));
                    }
                    if e.mac {
                        sent.push("Mac".into());
                    }
                    let delivery = if !e.failed.is_empty() {
                        (format!("Failed: {}", e.failed.join(", ")), t.danger)
                    } else if sent.is_empty() {
                        ("Not sent anywhere".into(), t.warn)
                    } else {
                        (format!("Sent to {}", sent.join(" and ")), t.dim)
                    };
                    h_flex()
                        .id(("al-ev", i))
                        .px(px(14.))
                        .py(px(8.))
                        .gap(px(10.))
                        .items_center()
                        .child(div().w(px(64.)).flex_none().text_size(px(11.5)).text_color(t.dim).child(ui::ago(e.at)))
                        .child(div().w(px(76.)).flex_none().child(ui::pill(&t, label, tone)))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(div().truncate().text_size(px(12.5)).font_weight(FontWeight::MEDIUM).text_color(t.foreground).child(e.label.clone()))
                                .child(div().truncate().text_size(px(11.5)).font_family(MONO).text_color(t.muted).child(e.text.clone())),
                        )
                        .child(div().max_w(px(260.)).truncate().text_size(px(11.5)).text_color(delivery.1).child(delivery.0))
                        .into_any_element()
                })
                .collect()
        };
        let clear = (!events.is_empty()).then(|| {
            ui::button("al-clear", "Clear").small().on_click(cx.listener(|v, _, _, cx| {
                let sid = v.sid();
                v.hub.update(cx, |h, cx| h.clear_events(sid, cx));
            }))
            .render(&t)
            .into_any_element()
        });
        page = page.child(
            v_flex()
                .child(h_flex().justify_between().items_center().child(ui::heading(&t, "Recent alerts", Some("Kept on this Mac".into()))).when_some(clear, |d, c| d.child(div().pb(px(6.)).child(c))))
                .child(ui::card(&t, ev_rows)),
        );
        super::page("alerts").child(page).into_any_element()
    }
}

// ---------------------------------------------------------------- set-alert dialog

struct SetAlertDialog {
    sid: Uuid,
    server: String,
    hub: Entity<Hub>,
    tpl: &'static Template,
    editing: Option<Rule>,
    duplicate: bool,
    inputs: Vec<(&'static engine::Param, Entity<InputState>)>,
    yesno: BTreeMap<String, bool>,
    interval: u32,
    channels: Vec<Uuid>,
    notify_mac: bool,
    caps: Caps,
    sudo: bool,
    error: Option<String>,
    _subs: Vec<Subscription>,
}

impl SetAlertDialog {
    #[allow(clippy::too_many_arguments)]
    fn new(sid: Uuid, server: String, hub: Entity<Hub>, tpl: &'static Template, editing: Option<Rule>, duplicate: bool, caps: Caps, sudo: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let base = editing.clone().unwrap_or_else(|| Rule::new(tpl));
        let last_key = tpl.keys.last().copied();
        let mut inputs = vec![];
        let mut yesno = BTreeMap::new();
        let mut subs = vec![];
        for p in tpl.params {
            if p.kind == Kind::YesNo {
                yesno.insert(p.name.to_owned(), base.param(p.name) == "yes");
                continue;
            }
            let mut v = base.param(p.name).to_owned();
            if duplicate && Some(p.name) == last_key {
                v.clear();
            }
            let input = ui::input(window, cx, p.placeholder, &v);
            subs.push(cx.subscribe(&input, |d: &mut Self, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    d.error = None;
                    cx.notify();
                }
            }));
            inputs.push((p, input));
        }
        if let Some((_, first)) = inputs.first() {
            first.update(cx, |s, cx| s.focus(window, cx));
        }
        let editing = if duplicate { None } else { editing };
        let channels = if editing.is_some() || duplicate {
            base.channels.clone()
        } else {
            // New alerts start with every enabled channel picked when there are only a few.
            let chans: Vec<Uuid> = hub.read(cx).channels().iter().filter(|c| c.enabled).map(|c| c.id).collect();
            if chans.len() <= 2 { chans } else { vec![] }
        };
        SetAlertDialog { sid, server, hub, tpl, editing, duplicate, inputs, yesno, interval: base.interval, channels, notify_mac: base.notify_mac, caps, sudo, error: None, _subs: subs }
    }

    /// Raw values, and per-field validation results.
    fn values(&self, cx: &App) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
        let mut vals = BTreeMap::new();
        let mut errs = BTreeMap::new();
        for (p, input) in &self.inputs {
            let raw = ui::value(input, cx);
            match engine::validate(p.kind, &raw) {
                Ok(v) => {
                    vals.insert(p.name.to_owned(), v);
                }
                Err(e) => {
                    vals.insert(p.name.to_owned(), raw.trim().to_owned());
                    errs.insert(p.name.to_owned(), e);
                }
            }
        }
        for (k, on) in &self.yesno {
            vals.insert(k.clone(), if *on { "yes".into() } else { "no".into() });
        }
        (vals, errs)
    }

    fn preview(&self, vals: &BTreeMap<String, String>, errs: &BTreeMap<String, String>) -> Rule {
        let mut r = Rule::new(self.tpl);
        for (k, v) in vals {
            if !errs.contains_key(k) {
                r.params.insert(k.clone(), v.clone());
            }
        }
        r.interval = self.interval;
        r
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let (vals, errs) = self.values(cx);
        if let Some((k, e)) = errs.iter().next() {
            let label = self.tpl.params.iter().find(|p| p.name == k).map(|p| p.label).unwrap_or(k);
            self.error = Some(if e == "Required" { format!("Enter {}.", label.to_lowercase()) } else { e.clone() });
            cx.notify();
            return;
        }
        let rules = self.hub.read(cx).rules(self.sid);
        if let Some(d) = engine::duplicate_of(&rules, self.tpl, &vals, self.editing.as_ref().map(|r| r.id)) {
            self.error = Some(format!("{} already has an alert{}. Edit that one instead.", d.label(), if d.enabled { "" } else { " (paused)" }));
            cx.notify();
            return;
        }
        let known: Vec<Uuid> = self.channels.iter().copied().filter(|id| self.hub.read(cx).channels().iter().any(|c| c.id == *id)).collect();
        if known.is_empty() && !self.notify_mac {
            self.error = Some("Pick at least one channel, or keep the macOS notification on. An alert with nowhere to go reaches no one.".into());
            cx.notify();
            return;
        }
        let editing = self.editing.is_some();
        let mut rule = self.editing.clone().unwrap_or_else(|| Rule::new(self.tpl));
        rule.params = vals;
        rule.interval = self.interval;
        rule.channels = known;
        rule.notify_mac = self.notify_mac;
        let label = rule.label();
        let sid = self.sid;
        self.hub.update(cx, |h, cx| h.upsert(sid, rule, cx));
        overlay::close_modal(cx);
        overlay::ok(cx, if editing { format!("{label} alert updated.") } else { format!("{label} alert is on.") });
    }

    fn add_channel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let me = cx.entity();
        crate::channels::open_editor(
            None,
            Some(Rc::new(move |ch, _, cx| {
                me.update(cx, |d, cx| {
                    if !d.channels.contains(&ch.id) {
                        d.channels.push(ch.id);
                    }
                    d.error = None;
                    cx.notify();
                });
                overlay::open_modal(cx, me.clone().into());
            })),
            window,
            cx,
        );
    }
}

impl Render for SetAlertDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let tpl = self.tpl;
        let weak = cx.entity().downgrade();
        let (vals, errs) = self.values(cx);
        let preview = self.preview(&vals, &errs);
        let rules = self.hub.read(cx).rules(self.sid);
        let dup = if errs.is_empty() { engine::duplicate_of(&rules, tpl, &vals, self.editing.as_ref().map(|r| r.id)).cloned() } else { None };
        let last_key = tpl.keys.last().copied();

        let mut body = v_flex().gap(px(14.)).child(div().text_size(px(12.5)).line_height(px(18.)).text_color(t.muted).child(tpl.summary));
        if tpl.needs_logs && !self.caps.root && !self.caps.journal {
            body = body.child(ui::notice(
                &t,
                Tone::Warn,
                "lock",
                if self.sudo { "Reads the system log. Rigs runs this check with sudo." } else { "Reads the system log, which this login can't read. Add it to the adm and systemd-journal groups, or give Rigs the sudo password." },
                None,
            ));
        }
        if tpl.systemd && !self.caps.systemd {
            body = body.child(ui::notice(&t, Tone::Danger, "circle-alert", "This server has no systemd, so this alert cannot run here.", None));
        }
        if tpl.id == "website-down" && !self.caps.curl {
            body = body.child(ui::notice(&t, Tone::Warn, "circle-alert", "curl is not installed on this server; the check will report a setup problem.", None));
        }
        if tpl.id == "ssl-expiry" && !self.caps.openssl {
            body = body.child(ui::notice(&t, Tone::Warn, "circle-alert", "openssl is not installed on this server; the check will report a setup problem.", None));
        }

        // Fields.
        if tpl.params.is_empty() {
            body = body.child(div().text_size(px(12.)).text_color(t.dim).child("Nothing to tune for this one. Pick where it should be sent."));
        } else {
            let mut grid = h_flex().flex_wrap().gap(px(12.));
            for (i, (p, input)) in self.inputs.iter().enumerate() {
                let raw = ui::value(input, cx);
                let err = errs.get(p.name).filter(|_| !raw.trim().is_empty()).cloned();
                let dup_err = (Some(p.name) == last_key).then(|| dup.as_ref().map(|d| format!("{} already has an alert{}. Pick another value, or edit that one.", d.label(), if d.enabled { "" } else { " (paused)" }))).flatten();
                let wide = matches!(p.kind, Kind::Url | Kind::Service | Kind::Host | Kind::Mount);
                let control = h_flex()
                    .gap(px(6.))
                    .items_center()
                    .child(div().flex_1().child(if wide { ui::mono_field(&t, ("sa-f", i), input) } else { ui::text_field(&t, ("sa-f", i), input) }))
                    .when_some(engine::unit(p.kind), |d, u| d.child(div().text_size(px(12.)).text_color(t.dim).child(u)));
                grid = grid.child(
                    v_flex()
                        .gap(px(4.))
                        .when(wide, |d| d.w_full())
                        .when(!wide, |d| d.w(px(250.)))
                        .child(ui::field(&t, p.label, true, control))
                        .when_some(err.or(dup_err), |d, e| d.child(div().text_size(px(11.5)).text_color(t.danger).child(e))),
                );
            }
            for (i, (k, on)) in self.yesno.iter().enumerate() {
                let label = tpl.params.iter().find(|p| p.name == k).map(|p| p.label).unwrap_or("");
                let k2 = k.clone();
                grid = grid.child(
                    h_flex()
                        .w_full()
                        .gap(px(10.))
                        .items_center()
                        .child(ui::toggle(&t, ("sa-yn", i), *on, cx.listener(move |d, _, _, cx| {
                            if let Some(v) = d.yesno.get_mut(&k2) {
                                *v = !*v;
                            }
                            cx.notify();
                        })))
                        .child(div().text_size(px(12.5)).text_color(t.foreground).child(label))
                        .child(div().text_size(px(11.5)).text_color(t.dim).child(if self.sudo { "Uses sudo on the server." } else { "Needs passwordless sudo, or the sudo password saved in Rigs." })),
                );
            }
            body = body.child(grid);
        }

        // Schedule.
        let mut intervals: Vec<(u32, String)> = engine::INTERVALS.iter().map(|m| (*m, engine::schedule_label(*m))).collect();
        if !engine::INTERVALS.contains(&self.interval) {
            intervals.push((self.interval, engine::schedule_label(self.interval)));
        }
        body = body.child(
            h_flex()
                .gap(px(10.))
                .items_center()
                .child(ui::icon("clock", 13., t.dim))
                .child(div().text_size(px(12.5)).font_weight(FontWeight::MEDIUM).text_color(t.foreground).child("Check"))
                .child(ui::dropdown(&t, "sa-int", None, intervals, &self.interval, {
                    let w = weak.clone();
                    move |m, _, cx| {
                        let _ = w.update(cx, |d, cx| {
                            d.interval = m;
                            cx.notify();
                        });
                    }
                }))
                .child(div().flex_1().text_size(px(11.5)).text_color(t.muted).child(engine::window_text(&preview))),
        );

        // Destinations.
        let channels = self.hub.read(cx).channels().to_vec();
        let unknown = self.channels.iter().filter(|id| !channels.iter().any(|c| c.id == **id)).count();
        let picked = self.channels.iter().filter(|id| channels.iter().any(|c| c.id == **id)).count();
        let mut dest = v_flex().gap(px(6.)).child(
            h_flex()
                .justify_between()
                .items_center()
                .child(div().text_size(px(12.5)).font_weight(FontWeight::MEDIUM).text_color(t.foreground).child("Where should this alert go?"))
                .child(div().text_size(px(11.5)).text_color(t.dim).child(format!("{picked} of {} channels", channels.len()))),
        );
        if channels.is_empty() {
            dest = dest.child(ui::notice(
                &t,
                Tone::Warn,
                "bell-off",
                "No alert channels yet. Add Slack, Discord, Telegram or a webhook once and every server can use it.",
                Some(
                    h_flex()
                        .gap(px(6.))
                        .child(ui::button("sa-new-ch", "Add a channel").small().icon("plus").on_click(cx.listener(|d, _, window, cx| d.add_channel(window, cx))).render(&t))
                        .child(ui::button("sa-go-ch", "Alert Channels").small().on_click(|_, _, cx| {
                            overlay::close_modal(cx);
                            crate::model::go(cx, Route::Home(HomePage::Channels));
                        }).render(&t))
                        .into_any_element(),
                ),
            ));
        } else {
            let mut list = vec![];
            for (i, c) in channels.iter().enumerate() {
                let on = self.channels.contains(&c.id);
                let id = c.id;
                let color = crate::channels::kind_color(&t, &c.kind);
                let hover = t.row_hover;
                list.push(
                    h_flex()
                        .id(("sa-ch", i))
                        .px(px(12.))
                        .py(px(8.))
                        .gap(px(10.))
                        .items_center()
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover))
                        .on_click(cx.listener(move |d, _, _, cx| {
                            if let Some(p) = d.channels.iter().position(|x| *x == id) {
                                d.channels.remove(p);
                            } else {
                                d.channels.push(id);
                            }
                            d.error = None;
                            cx.notify();
                        }))
                        .child(ui::icon(if on { "square-check" } else { "square" }, 14., if on { t.accent } else { t.dim }))
                        .child(div().size(px(24.)).rounded(px(6.)).bg(alpha(color, 0.14)).flex().items_center().justify_center().child(ui::icon(crate::channels::kind_icon(&c.kind), 12., color)))
                        .child(v_flex().flex_1().min_w_0().child(div().text_size(px(12.5)).text_color(t.foreground).child(c.name.clone())).child(div().truncate().text_size(px(11.)).text_color(t.dim).child(format!("{} · {}", crate::channels::kind_label(&c.kind), crate::channels::target(c)))))
                        .when(!c.enabled, |d| d.child(ui::pill(&t, "Paused", Tone::Warn)))
                        .into_any_element(),
                );
            }
            list.push(
                h_flex()
                    .id("sa-add-ch")
                    .px(px(12.))
                    .py(px(8.))
                    .gap(px(8.))
                    .items_center()
                    .cursor_pointer()
                    .hover({
                        let h = t.row_hover;
                        move |s| s.bg(h)
                    })
                    .on_click(cx.listener(|d, _, window, cx| d.add_channel(window, cx)))
                    .child(ui::icon("plus", 13., t.dim))
                    .child(div().text_size(px(12.)).text_color(t.muted).child("Add a channel"))
                    .into_any_element(),
            );
            dest = dest.child(div().id("sa-ch-list").max_h(px(200.)).overflow_y_scroll().child(ui::card(&t, list)));
        }
        if unknown > 0 {
            dest = dest.child(div().text_size(px(11.5)).text_color(t.warn).child(format!("{unknown} channel{} on this alert {} no longer saved. Saving drops {}.", if unknown == 1 { "" } else { "s" }, if unknown == 1 { "is" } else { "are" }, if unknown == 1 { "it" } else { "them" })));
        }
        let notifications = crate::model::settings(cx).notifications;
        dest = dest.child(
            h_flex()
                .gap(px(10.))
                .items_center()
                .pt(px(2.))
                .child(ui::toggle(&t, "sa-mac", self.notify_mac, cx.listener(|d, _, _, cx| {
                    d.notify_mac = !d.notify_mac;
                    d.error = None;
                    cx.notify();
                })))
                .child(div().text_size(px(12.5)).text_color(t.foreground).child("Also notify this Mac"))
                .when(self.notify_mac && !notifications, |d| d.child(div().text_size(px(11.5)).text_color(t.warn).child("Notifications are off in Settings."))),
        );
        body = body.child(dest);

        // Sample.
        body = body.child(
            v_flex()
                .gap(px(6.))
                .child(div().text_size(px(12.)).font_weight(FontWeight::MEDIUM).text_color(t.dim).child("What the message looks like"))
                .child(div().px(px(12.)).py(px(10.)).rounded(px(8.)).bg(t.rail).border_1().border_color(t.subtle_border).font_family(MONO).text_size(px(11.5)).line_height(px(17.)).text_color(t.foreground).child(engine::sample(&preview, &self.server))),
        );
        body = body.child(div().text_size(px(11.5)).text_color(t.dim).child("Rigs runs this check over SSH while it is open and connected. Nothing is installed on the server, so it pauses while Rigs is closed."));

        let can_save = errs.is_empty() && dup.is_none();
        let mut footer = vec![div().flex_1().text_size(px(11.5)).text_color(t.danger).child(self.error.clone().unwrap_or_default()).into_any_element()];
        if let Some(r) = self.editing.clone().filter(|r| r.enabled) {
            let (hub, sid) = (self.hub.clone(), self.sid);
            footer.push(
                ui::button("sa-off", "Turn off")
                    .on_click(move |_, _, cx| {
                        let label = r.label();
                        hub.update(cx, |h, cx| h.set_enabled(sid, r.id, false, cx));
                        overlay::close_modal(cx);
                        overlay::ok(cx, format!("{label} alert turned off."));
                    })
                    .render(&t)
                    .into_any_element(),
            );
        }
        footer.push(ui::button("sa-cancel", "Cancel").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element());
        footer.push(
            ui::primary("sa-save", if self.editing.is_some() { "Save changes" } else { "Turn on alert" })
                .icon("bell")
                .disabled(!can_save)
                .on_click(cx.listener(|d, _, _, cx| d.submit(cx)))
                .render(&t)
                .into_any_element(),
        );
        let (eyebrow, title) = match (&self.editing, self.duplicate) {
            (Some(r), _) => ("Edit alert", r.label()),
            (None, true) => ("Duplicate alert", tpl.name.to_owned()),
            (None, false) => ("Turn on alert", tpl.name.to_owned()),
        };
        let head = h_flex()
            .gap(px(10.))
            .items_center()
            .pb(px(4.))
            .child(div().size(px(34.)).rounded(px(8.)).bg(alpha(t.success, 0.12)).flex().items_center().justify_center().child(ui::icon(tpl.icon, 16., t.success)))
            .child(v_flex().child(div().text_size(px(10.5)).font_weight(FontWeight::MEDIUM).text_color(t.dim).child(eyebrow.to_uppercase())).child(div().text_size(px(12.5)).text_color(t.muted).child(engine::group_label(tpl.group))));
        overlay::frame(&t, title, 620., div().id("sa-scroll").max_h(px(580.)).overflow_y_scroll().child(v_flex().gap(px(12.)).child(head).child(body)), footer)
    }
}
