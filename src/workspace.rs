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
    Backup,
    SshKeys,
    Alerts,
}

impl Section {
    pub const ALL: [Section; 11] = [
        Section::Overview,
        Section::Terminal,
        Section::Files,
        Section::Logs,
        Section::Docker,
        Section::Pm2,
        Section::Deployments,
        Section::Updates,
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
            Section::Backup => "Backup",
            Section::SshKeys => "SSH Access",
            Section::Alerts => "Alerts",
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
            Section::Backup => "archive-restore",
            Section::SshKeys => "key-round",
            Section::Alerts => "bell",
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
    pub sudo: Option<bool>,
    pub os_id: String,
}

pub struct Workspace {
    pub server: Server,
    pub conn: Conn,
    pub section: Section,
    views: HashMap<Section, AnyView>,
    pub info: HostInfo,
    pub latency_ms: Option<u64>,
    pub lost: bool,
    connected_at: Option<Instant>,
    tasks: Vec<Task<()>>,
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
            connected_at: None,
            tasks: vec![],
        };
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
        self.conn = Conn::Connecting;
        self.lost = false;
        self.views.clear();
        let server = self.server.clone();
        let id = server.id;
        let t = remote::run(
            cx,
            move || Session::connect(server),
            move |w: &mut Workspace, result, cx| match result {
                Ok(session) => {
                    w.conn = Conn::Connected(session.clone());
                    w.connected_at = Some(Instant::now());
                    crate::model::touch_connected(cx, id);
                    w.load_host_info(session, cx);
                    w.start_health(cx);
                }
                Err(e) => w.conn = Conn::Failed(format!("{e:#}")),
            },
        );
        self.tasks = vec![t];
    }

    fn load_host_info(&mut self, session: Arc<Session>, cx: &mut Context<Self>) {
        let local = crate::store::now();
        let t = remote::exec(cx, &session, HOST_SCRIPT, move |w: &mut Workspace, out, _| {
            let Ok(out) = out else { return };
            let s = remote::sections(&out.stdout);
            let get = |k: &str| s.get(k).map(|v| v.trim().to_owned()).unwrap_or_default();
            let mut os = get("OS").lines().map(str::to_owned).collect::<Vec<_>>();
            w.info.os_id = if os.len() > 1 { os.pop().unwrap_or_default() } else { String::new() };
            w.info.os = os.first().cloned().unwrap_or_default();
            w.info.hostname = get("HOST");
            w.info.kernel = get("KERNEL");
            w.info.tz = get("TZ");
            w.info.clock_skew = get("EPOCH").parse::<i64>().map(|e| e - local).unwrap_or(0);
            w.info.sudo = match get("SUDO").as_str() {
                "yes" => Some(true),
                "password" => Some(session_has_password(&w.conn)),
                _ => Some(false),
            };
        });
        self.tasks.push(t);
    }

    fn start_health(&mut self, cx: &mut Context<Self>) {
        let secs = crate::model::settings(cx).health_interval.max(5);
        let t = remote::every(cx, secs, |w: &mut Workspace, cx| {
            let Some(s) = w.session() else { return };
            let t = remote::run(
                cx,
                move || (s.ping(), s.is_alive()),
                |w: &mut Workspace, (ping, alive), _| match ping {
                    Ok(d) => {
                        w.latency_ms = Some(d.as_millis() as u64);
                        w.lost = false;
                    }
                    Err(_) => w.lost = !alive || w.lost,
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

    pub fn disconnect(&mut self) {
        self.tasks.clear();
        self.views.clear();
        if let Conn::Connected(s) = &self.conn {
            s.disconnect();
        }
        self.conn = Conn::Failed("Disconnected".into());
    }

    pub fn select(&mut self, section: Section, _window: &mut Window, cx: &mut Context<Self>) {
        self.section = section;
        cx.notify();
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

    pub fn status(&self) -> (Hsla, &'static str) {
        let t_ok = |c: Hsla| c;
        match &self.conn {
            Conn::Connecting => (t_ok(gpui::yellow()), "Connecting"),
            Conn::Connected(_) if self.lost => (t_ok(gpui::red()), "Connection lost"),
            Conn::Connected(_) => (t_ok(gpui::green()), "Connected"),
            Conn::Failed(_) => (t_ok(gpui::red()), "Not connected"),
        }
    }

    pub fn status_color(&self, t: &crate::theme::Theme) -> Hsla {
        match &self.conn {
            Conn::Connecting => t.working,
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

    fn render_top(&self, t: &crate::theme::Theme, cx: &mut Context<Self>) -> impl IntoElement {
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
            .when(self.info.sudo == Some(true), |d| d.child(ui::pill(t, "SUDO", Tone::Danger)))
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
                    .child(div().text_size(px(10.5)).font_weight(FontWeight::SEMIBOLD).text_color(self.status_color(t)).child(self.status().1.to_uppercase())),
            )
            .child(ui::icon_button(t, "disconnect", "power", "Disconnect", move |_, _, cx| crate::model::close_server(cx, id)))
            .when(!connected, |d| d)
            .map(|d| {
                let _ = cx;
                d
            })
    }
}

fn session_has_password(conn: &Conn) -> bool {
    matches!(conn, Conn::Connected(s) if s.has_sudo_password())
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
        let lost_bar = self.lost.then(|| {
            ui::notice(
                &t,
                Tone::Danger,
                "wifi-off",
                "The connection to this server dropped.",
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
