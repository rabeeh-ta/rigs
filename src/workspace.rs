//! One server's workspace: its connection, host facts, and the section views.

use crate::remote;
use crate::sections;
use crate::ssh::Session;
use crate::store::Server;
use crate::theme::MONO;
use crate::ui::{self, Tone};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::{h_flex, v_flex};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Section {
    Overview,
    Terminal,
    Files,
    Logs,
    Docker,
    Pm2,
    Deployments,
    Updates,
    Cron,
    Backup,
    SshKeys,
    Alerts,
    /// A mod's page, by its id in the mod registry.
    Mod(u32),
}

impl Section {
    pub const ALL: [Section; 12] = [
        Section::Overview,
        Section::Terminal,
        Section::Files,
        Section::Logs,
        Section::Docker,
        Section::Pm2,
        Section::Deployments,
        Section::Updates,
        Section::Cron,
        Section::Backup,
        Section::SshKeys,
        Section::Alerts,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Section::Overview => "Overview",
            Section::Terminal => "Terminal",
            Section::Files => "Files",
            Section::Logs => "Logs",
            Section::Docker => "Docker",
            Section::Pm2 => "PM2",
            Section::Deployments => "Deployments",
            Section::Updates => "OS Updates",
            Section::Cron => "Cron Jobs",
            Section::Backup => "Backup",
            Section::SshKeys => "SSH Access",
            Section::Alerts => "Alerts",
            Section::Mod(id) => crate::mods::label(id),
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Section::Overview => "gauge",
            Section::Terminal => "square-terminal",
            Section::Files => "folder",
            Section::Logs => "scroll-text",
            Section::Docker => "container",
            Section::Pm2 => "activity",
            Section::Deployments => "rocket",
            Section::Updates => "package-check",
            Section::Cron => "clock",
            Section::Backup => "archive-restore",
            Section::SshKeys => "key-round",
            Section::Alerts => "bell",
            Section::Mod(id) => crate::mods::icon(id),
        }
    }
}

pub enum Conn {
    Connecting,
    Connected(Arc<Session>),
    Failed(String),
}

/// Facts read once after connecting.
#[derive(Clone, Default, Debug)]
pub struct HostInfo {
    pub hostname: String,
    pub os: String,
    pub kernel: String,
    pub tz: String,
    /// server epoch − local epoch, seconds, at connect time.
    pub clock_skew: i64,
    /// "yes" (root or passwordless sudo), "password" (sudo with a password), "no", or "" before the probe.
    pub sudo: String,
    pub os_id: String,
}

pub struct Workspace {
    pub server: Server,
    pub conn: Conn,
    pub section: Section,
    pub(crate) views: HashMap<Section, AnyView>,
    pub info: HostInfo,
    pub latency_ms: Option<u64>,
    pub lost: bool,
    /// The last failure or drop happened because this Mac is offline.
    pub offline: bool,
    connected_at: Option<Instant>,
    tasks: Vec<Task<()>>,
    /// Waits for the network to come back, then reconnects.
    net_watch: Option<Task<()>>,
    /// Which mods' `when` tests passed here, and for which registry revision.
    mod_ok: std::collections::BTreeMap<u32, bool>,
    mod_rev: u64,
    mod_task: Option<Task<()>>,
    _mods_sub: Option<Subscription>,
}

const HOST_SCRIPT: &str = r#"echo "===HOST==="; hostname
echo "===OS==="; (. /etc/os-release 2>/dev/null && echo "$PRETTY_NAME" && echo "$ID") || uname -s
echo "===KERNEL==="; uname -srm
echo "===TZ==="; (timedatectl show -p Timezone --value 2>/dev/null || cat /etc/timezone 2>/dev/null || date +%Z) | head -1
echo "===EPOCH==="; date +%s
echo "===SUDO==="; if [ "$(id -u)" = 0 ]; then echo yes; elif sudo -n true 2>/dev/null; then echo yes; elif id -nG 2>/dev/null | grep -qwE 'sudo|wheel|admin'; then echo password; else echo no; fi"#;

impl Workspace {
    pub fn new(server: Server, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut w = Workspace {
            server,
            conn: Conn::Connecting,
            section: Section::Overview,
            views: HashMap::new(),
            info: HostInfo::default(),
            latency_ms: None,
            lost: false,
            offline: false,
            connected_at: None,
            tasks: vec![],
            net_watch: None,
            mod_ok: Default::default(),
            mod_rev: u64::MAX,
            mod_task: None,
            _mods_sub: None,
        };
        w._mods_sub = Some(cx.observe(&crate::mods::registry(cx), |w, _, cx| w.mods_changed(cx)));
        w.connect(window, cx);
        w
    }

    pub fn session(&self) -> Option<Arc<Session>> {
        match &self.conn {
            Conn::Connected(s) => Some(s.clone()),
            _ => None,
        }
    }

    pub fn connect(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.start(cx);
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        tracing::debug!("connecting to {}", self.server.name);
        self.conn = Conn::Connecting;
        self.lost = false;
        self.offline = false;
        self.views.clear();
        let server = self.server.clone();
        let id = server.id;
        let local = crate::store::now();
        // Read the host facts before showing any section, so every section
        // starts with the server's time zone, OS and sudo mode.
        let t = remote::run(
            cx,
            move || {
                let t0 = Instant::now();
                let session = match Session::connect(server) {
                    Ok(s) => s,
                    // A timeout looks the same whether the server or this Mac
                    // is offline: check our own connection before blaming it.
                    Err(e) => return Err((e, !crate::net::online())),
                };
                let t1 = t0.elapsed();
                let info = session.exec_timeout(HOST_SCRIPT, std::time::Duration::from_secs(20)).ok();
                tracing::debug!("connected in {:?}, host info in {:?}", t1, t0.elapsed() - t1);
                Ok((session, info))
            },
            move |w: &mut Workspace, result, cx| match result {
                Ok((session, info)) => {
                    tracing::debug!("connection applied to the view");
                    if let Some(out) = info {
                        w.apply_host_info(&out.stdout, local);
                    }
                    w.conn = Conn::Connected(session.clone());
                    w.connected_at = Some(Instant::now());
                    crate::model::touch_connected(cx, id);
                    w.start_health(cx);
                    w.mod_rev = u64::MAX;
                    w.mods_changed(cx);
                }
                Err((e, offline)) => {
                    w.conn = Conn::Failed(format!("{e:#}"));
                    w.offline = offline;
                    if offline {
                        w.watch_network(cx);
                    }
                }
            },
        );
        self.tasks = vec![t];
    }

    fn apply_host_info(&mut self, stdout: &str, local: i64) {
        let s = remote::sections(stdout);
        let get = |k: &str| s.get(k).map(|v| v.trim().to_owned()).unwrap_or_default();
        let mut os = get("OS").lines().map(str::to_owned).collect::<Vec<_>>();
        self.info.os_id = if os.len() > 1 { os.pop().unwrap_or_default() } else { String::new() };
        self.info.os = os.first().cloned().unwrap_or_default();
        self.info.hostname = get("HOST");
        self.info.kernel = get("KERNEL");
        self.info.tz = get("TZ");
        self.info.clock_skew = get("EPOCH").parse::<i64>().map(|e| e - local).unwrap_or(0);
        self.info.sudo = match get("SUDO").trim() {
            s @ ("yes" | "password") => s.to_owned(),
            _ => "no".to_owned(),
        };
    }

    fn start_health(&mut self, cx: &mut Context<Self>) {
        let secs = crate::model::settings(cx).health_interval.max(5);
        let t = remote::every(cx, secs, |w: &mut Workspace, cx| {
            let Some(s) = w.session() else { return };
            let t = remote::run(
                cx,
                move || {
                    let ping = s.ping();
                    let offline = ping.is_err() && !crate::net::online();
                    (ping, s.is_alive(), offline)
                },
                |w: &mut Workspace, (ping, alive, offline), cx| match ping {
                    Ok(d) => {
                        w.latency_ms = Some(d.as_millis() as u64);
                        w.lost = false;
                        w.offline = false;
                    }
                    Err(_) => {
                        w.lost = !alive || offline || w.lost;
                        w.offline = offline;
                        if offline {
                            w.watch_network(cx);
                        }
                    }
                },
            );
            t.detach();
        });
        self.tasks.push(t);
        // Repaint the session clock once a second.
        self.tasks.push(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_secs(1)).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        }));
    }

    /// Polls the network every few seconds while this Mac is offline; when it
    /// is back, reconnects (or keeps the session if it survived).
    fn watch_network(&mut self, cx: &mut Context<Self>) {
        if self.net_watch.is_some() {
            return;
        }
        self.net_watch = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_secs(3)).await;
                let up = cx.background_executor().spawn(async { crate::net::online() }).await;
                if up {
                    let _ = this.update(cx, |w, cx| w.back_online(cx));
                    break;
                }
            }
        }));
    }

    fn back_online(&mut self, cx: &mut Context<Self>) {
        self.offline = false;
        // This runs inside the watcher's own task, so detach it instead of
        // dropping it here.
        if let Some(t) = self.net_watch.take() {
            t.detach();
        }
        match &self.conn {
            Conn::Failed(_) => self.start(cx),
            Conn::Connected(s) => {
                let s = s.clone();
                remote::run(cx, move || s.ping().is_ok(), |w: &mut Workspace, ok, cx| if ok { w.lost = false } else { w.start(cx) }).detach();
            }
            Conn::Connecting => {}
        }
        cx.notify();
    }

    pub fn disconnect(&mut self) {
        self.net_watch = None;
        self.offline = false;
        self.tasks.clear();
        self.views.clear();
        if let Conn::Connected(s) = &self.conn {
            s.disconnect();
        }
        self.conn = Conn::Failed("Disconnected".into());
    }

    pub fn select(&mut self, section: Section, _window: &mut Window, cx: &mut Context<Self>) {
        self.show(section, cx);
    }

    pub fn show(&mut self, section: Section, cx: &mut Context<Self>) {
        self.section = section;
        cx.notify();
    }

    /// The mod pages this server shows, in sidebar order.
    pub fn mod_sections(&self, cx: &App) -> Vec<Section> {
        crate::mods::registry(cx).read(cx).server_mods().filter(|m| m.when.is_none() || self.mod_ok.get(&m.id) == Some(&true)).map(|m| Section::Mod(m.id)).collect()
    }

    /// Drops pages of mods that went away and re-runs the `when` tests when
    /// the set of mods changed.
    fn mods_changed(&mut self, cx: &mut Context<Self>) {
        let reg = crate::mods::registry(cx);
        let live: std::collections::BTreeSet<u32> = reg.read(cx).server_mods().map(|m| m.id).collect();
        self.views.retain(|s, _| !matches!(s, Section::Mod(id) if !live.contains(id)));
        if matches!(self.section, Section::Mod(id) if !live.contains(&id)) {
            self.section = Section::Overview;
        }
        let rev = reg.read(cx).revision;
        if rev == self.mod_rev {
            cx.notify();
            return;
        }
        self.mod_rev = rev;
        let Some(session) = self.session() else { return };
        let Some((script, ids)) = crate::mods::when_script(reg.read(cx)) else {
            self.mod_ok.clear();
            cx.notify();
            return;
        };
        self.mod_task = Some(remote::run(
            cx,
            move || session.exec_timeout(&script, std::time::Duration::from_secs(20)).map(|o| crate::mods::parse_when(&o.stdout)).unwrap_or_default(),
            move |w: &mut Workspace, found, cx| {
                w.mod_ok = ids.iter().map(|id| (*id, found.get(id) == Some(&true))).collect();
                if matches!(w.section, Section::Mod(id) if w.mod_ok.get(&id) == Some(&false)) {
                    w.section = Section::Overview;
                }
                cx.notify();
            },
        ));
    }

    fn view_for(&mut self, section: Section, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyView> {
        let session = self.session()?;
        if let Some(v) = self.views.get(&section) {
            return Some(v.clone());
        }
        let ctx = sections::Ctx { session, server: self.server.clone(), workspace: cx.entity().downgrade(), info: self.info.clone() };
        let v = sections::make(section, ctx, window, cx);
        self.views.insert(section, v.clone());
        Some(v)
    }

    pub fn status_label(&self) -> &'static str {
        match &self.conn {
            Conn::Connecting => "Connecting",
            _ if self.offline => "Offline",
            Conn::Connected(_) if self.lost => "Connection lost",
            Conn::Connected(_) => "Connected",
            Conn::Failed(_) => "Not connected",
        }
    }

    pub fn status_color(&self, t: &crate::theme::Theme) -> Hsla {
        match &self.conn {
            Conn::Connecting => t.working,
            _ if self.offline => t.warn,
            Conn::Connected(_) if self.lost => t.blocked,
            Conn::Connected(_) => t.success,
            Conn::Failed(_) => t.idle,
        }
    }

    fn server_clock(&self) -> String {
        let now = crate::store::now() + self.info.clock_skew;
        let tz = jiff::tz::TimeZone::get(&self.info.tz).unwrap_or(jiff::tz::TimeZone::UTC);
        jiff::Timestamp::from_second(now).map(|ts| ts.to_zoned(tz).strftime("%b %-d, %H:%M:%S").to_string()).unwrap_or_default()
    }

    fn render_top(&self, t: &crate::theme::Theme, _cx: &mut Context<Self>) -> impl IntoElement {
        let section = self.section;
        let connected = matches!(self.conn, Conn::Connected(_));
        let uptime = self.connected_at.map(|c| ui::duration(c.elapsed().as_secs())).unwrap_or_default();
        let id = self.server.id;
        let addr = self.server.address();
        h_flex()
            .h(px(44.))
            .flex_none()
            .px(px(16.))
            .gap(px(10.))
            .items_center()
            .border_b_1()
            .border_color(t.subtle_border)
            .child(ui::icon(section.icon(), 15., t.dim))
            .child(div().text_size(px(13.5)).font_weight(FontWeight::SEMIBOLD).text_color(t.foreground).child(section.label()))
            .child(div().text_size(px(12.)).text_color(t.dim).child("·"))
            .child(div().text_size(px(12.)).text_color(t.muted).child(self.server.name.clone()))
            .child(
                div()
                    .id("copy-addr")
                    .text_size(px(11.5))
                    .font_family(MONO)
                    .text_color(t.dim)
                    .cursor_pointer()
                    .tooltip(|_, cx| cx.new(|_| ui::Tip("Copy address".into())).into())
                    .on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(addr.clone()));
                        crate::overlay::ok(cx, "Address copied");
                    })
                    .child(self.server.address()),
            )
            .when(self.info.sudo == "yes", |d| d.child(ui::pill(t, "SUDO", Tone::Danger)))
            .when(self.info.sudo == "password", |d| d.child(ui::pill(t, "SUDO · PASSWORD", Tone::Warn)))
            .child(div().flex_grow(1.))
            .when(connected, |d| {
                d.child(
                    h_flex()
                        .gap(px(12.))
                        .text_size(px(11.5))
                        .font_family(MONO)
                        .text_color(t.dim)
                        .child(h_flex().gap(px(5.)).items_center().child(ui::icon("calendar", 12., t.dim)).child(self.server_clock()).when(!self.info.tz.is_empty(), |d| d.child(div().text_color(t.chrome_dim).child(self.info.tz.clone()))))
                        .child(h_flex().gap(px(5.)).items_center().child(ui::icon("timer", 12., t.dim)).child(uptime))
                        .when_some(self.latency_ms, |d, ms| d.child(h_flex().gap(px(5.)).items_center().child(ui::icon("activity", 12., t.dim)).child(format!("{ms}ms")))),
                )
            })
            .child(
                h_flex()
                    .gap(px(6.))
                    .px(px(8.))
                    .h(px(22.))
                    .rounded_full()
                    .items_center()
                    .bg(crate::theme::alpha(self.status_color(t), 0.12))
                    .child(ui::dot(self.status_color(t), 6.))
                    .child(div().text_size(px(10.5)).font_weight(FontWeight::SEMIBOLD).text_color(self.status_color(t)).child(self.status_label().to_uppercase())),
            )
            .child(ui::icon_button(t, "disconnect", "power", "Disconnect", move |_, _, cx| crate::model::close_server(cx, id)))
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let body: AnyElement = match &self.conn {
            Conn::Connecting => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap(px(12.))
                .child(ui::spinner("connecting", 22., t.dim))
                .child(div().text_size(px(13.)).text_color(t.muted).child(format!("Connecting to {}…", self.server.address())))
                .into_any_element(),
            Conn::Failed(_) if self.offline => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .child(ui::empty_state(
                    &t,
                    "wifi-off",
                    "This Mac is offline",
                    format!("Rigs can't reach {} because your Mac has no internet connection. It reconnects by itself as soon as you're back online.", self.server.name),
                    vec![
                        ui::button("retry", "Try again")
                            .icon("refresh-cw")
                            .on_click(cx.listener(|w, _, window, cx| w.connect(window, cx)))
                            .render(&t)
                            .into_any_element(),
                    ],
                ))
                .into_any_element(),
            Conn::Failed(e) => {
                let e = e.clone();
                v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .child(ui::empty_state(
                        &t,
                        "plug-zap",
                        format!("Could not connect to {}", self.server.name),
                        e,
                        vec![
                            ui::primary("retry", "Try again")
                                .icon("refresh-cw")
                                .on_click(cx.listener(|w, _, window, cx| w.connect(window, cx)))
                                .render(&t)
                                .into_any_element(),
                            ui::button("edit", "Edit server")
                                .on_click({
                                    let s = self.server.clone();
                                    move |_, window, cx| crate::connection::open(window, cx, Some(s.clone()))
                                })
                                .render(&t)
                                .into_any_element(),
                        ],
                    ))
                    .into_any_element()
            }
            Conn::Connected(_) => match self.view_for(self.section, window, cx) {
                Some(v) => div().size_full().min_h_0().child(v).into_any_element(),
                None => div().into_any_element(),
            },
        };
        let offline = self.offline;
        let lost_bar = self.lost.then(|| {
            ui::notice(
                &t,
                if offline { Tone::Warn } else { Tone::Danger },
                "wifi-off",
                if offline { "This Mac is offline. Rigs reconnects by itself when the internet is back." } else { "The connection to this server dropped." },
                Some(ui::button("reconnect", "Reconnect").on_click(cx.listener(|w, _, window, cx| w.connect(window, cx))).render(&t).into_any_element()),
            )
        });
        v_flex()
            .size_full()
            .child(self.render_top(&t, cx))
            .when_some(lost_bar, |d, n| d.child(div().p(px(10.)).child(n)))
            .child(div().flex_1().min_h_0().child(body))
    }
}
