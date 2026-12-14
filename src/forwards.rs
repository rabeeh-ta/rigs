//! Port Forwarding: saved SSH tunnels. Each tunnel is its own `ssh -N`
//! process (not the server's shared connection), so it keeps working whether
//! or not the server is open in Rigs, and ends when Rigs quits.

use crate::model;
use crate::overlay;
use crate::store::{self, Server};
use crate::theme::{MONO, Theme, alpha};
use crate::ui::{self, Tone};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::input::{InputEvent, InputState};
use gpui_base::{h_flex, v_flex};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use uuid::Uuid;

// ---------------------------------------------------------------- model

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// -L: a port on this Mac reaches a host:port as the server sees it.
    Local,
    /// -R: a port on the server reaches a host:port as this Mac sees it.
    Remote,
    /// -D: a SOCKS proxy on this Mac that browses through the server.
    Dynamic,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Local => "Local",
            Kind::Remote => "Remote",
            Kind::Dynamic => "SOCKS proxy",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Forward {
    pub id: String,
    pub server: Uuid,
    pub name: String,
    pub kind: Kind,
    /// The listening side: this Mac for Local/Dynamic, the server for Remote.
    pub bind: String,
    pub listen_port: u16,
    /// Where connections go (unused for Dynamic).
    pub target_host: String,
    pub target_port: u16,
    /// Start when Rigs opens.
    #[serde(default)]
    pub auto_start: bool,
    /// Reconnect when the tunnel drops.
    #[serde(default = "yes")]
    pub reconnect: bool,
    #[serde(default)]
    pub created_at: i64,
}

fn yes() -> bool {
    true
}

impl Forward {
    /// The `-L` / `-R` / `-D` spec.
    pub fn spec(&self) -> String {
        let bind = if self.bind.contains(':') { format!("[{}]", self.bind) } else { self.bind.clone() };
        let target = if self.target_host.contains(':') { format!("[{}]", self.target_host) } else { self.target_host.clone() };
        match self.kind {
            Kind::Local => format!("{bind}:{}:{target}:{}", self.listen_port, self.target_port),
            Kind::Remote => format!("{bind}:{}:{target}:{}", self.listen_port, self.target_port),
            Kind::Dynamic => format!("{bind}:{}", self.listen_port),
        }
    }

    pub fn flag(&self) -> &'static str {
        match self.kind {
            Kind::Local => "-L",
            Kind::Remote => "-R",
            Kind::Dynamic => "-D",
        }
    }

    /// Where to point a browser or client, for Local and Dynamic.
    pub fn local_addr(&self) -> Option<String> {
        if self.kind == Kind::Remote {
            return None;
        }
        let host = if self.bind == "0.0.0.0" || self.bind == "*" || self.bind.is_empty() { "localhost" } else { self.bind.as_str() };
        Some(format!("{host}:{}", self.listen_port))
    }

    pub fn summary(&self) -> String {
        match self.kind {
            Kind::Local => format!("{}:{}  →  {}:{} on the server", self.bind, self.listen_port, self.target_host, self.target_port),
            Kind::Remote => format!("server {}:{}  →  {}:{} on this Mac", self.bind, self.listen_port, self.target_host, self.target_port),
            Kind::Dynamic => format!("SOCKS5 on {}:{}", self.bind, self.listen_port),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("Give the tunnel a name.".into());
        }
        if self.listen_port == 0 {
            return Err("Pick a port to listen on (1–65535).".into());
        }
        if self.kind != Kind::Dynamic {
            if self.target_host.trim().is_empty() || self.target_host.contains(char::is_whitespace) {
                return Err("Enter the host to forward to (localhost is the usual choice).".into());
            }
            if self.target_port == 0 {
                return Err("Pick the port to forward to (1–65535).".into());
            }
        }
        if self.bind.contains(char::is_whitespace) {
            return Err("The bind address can't contain spaces.".into());
        }
        Ok(())
    }
}

/// ssh arguments (after `ssh`) for a forward to `server`.
pub fn ssh_args(f: &Forward) -> Vec<String> {
    let mut v: Vec<String> = ["-N", "-T", "-o", "ExitOnForwardFailure=yes", "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=3", "-o", "ConnectTimeout=15", "-o", "StrictHostKeyChecking=accept-new", "-o", "LogLevel=ERROR", "-o", "ControlMaster=no", "-o", "ControlPath=none", "-o", "ClearAllForwardings=no"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    v.push(f.flag().into());
    v.push(f.spec());
    v
}

/// The command as you would type it in a terminal.
pub fn command_line(f: &Forward, server: &Server) -> String {
    let mut cmd = Command::new("ssh");
    cmd.args(ssh_args(f));
    crate::ssh::add_target_args(&mut cmd, server);
    let mut parts = vec!["ssh".to_owned()];
    parts.extend(cmd.get_args().map(|a| {
        let a = a.to_string_lossy().to_string();
        if a.chars().all(|c| c.is_ascii_alphanumeric() || "-_=.:/@[]~".contains(c)) { a } else { crate::ssh::sh_quote(&a) }
    }));
    parts.retain(|p| p != "-o" && !p.starts_with("ControlMaster") && !p.starts_with("ControlPath") && !p.starts_with("LogLevel") && !p.starts_with("ClearAll") && !p.starts_with("StrictHost") && !p.starts_with("ConnectTimeout") && !p.starts_with("ServerAlive") && p != "-T");
    // Put "-o" back in front of the options we kept.
    parts.iter().map(|p| if p.starts_with("ExitOnForwardFailure") || p.starts_with("IdentitiesOnly") || p.starts_with("Preferred") || p.starts_with("Pubkey") || p.starts_with("'ProxyCommand") || p.starts_with("ProxyCommand") { format!("-o {p}") } else { p.clone() }).collect::<Vec<_>>().join(" ")
}

/// True when nothing on this Mac listens on `bind:port`.
pub fn port_free(bind: &str, port: u16) -> bool {
    let host = if bind.is_empty() || bind == "*" || bind == "localhost" { "127.0.0.1" } else { bind };
    std::net::TcpListener::bind((host, port)).is_ok()
}

/// A free port near `from` on this Mac.
pub fn suggest_port(from: u16, taken: &[u16]) -> u16 {
    let start = from.max(1024);
    (start..=65535).chain(1024..start).find(|p| !taken.contains(p) && port_free("127.0.0.1", *p)).unwrap_or(from)
}

/// A running tunnel process. Dropping it ends the tunnel.
pub struct Proc {
    child: Child,
    pub stderr: Arc<Mutex<String>>,
}

impl Proc {
    /// Starts `ssh -N` for `f`. It runs under a small shell that ends ssh
    /// when its stdin (held by Rigs) closes, so a crash never leaves it behind.
    pub fn spawn(f: &Forward, server: &Server) -> anyhow::Result<Proc> {
        use std::os::unix::process::CommandExt;
        let mut cmd = Command::new("/bin/sh");
        // Background jobs get /dev/null as stdin, so hand the pipe over on fd 3.
        cmd.arg("-c").arg("exec 3<&0; \"$@\" </dev/null 3<&- & p=$!; { cat <&3 >/dev/null 3<&-; kill $p 2>/dev/null; } & w=$!; exec 3<&-; wait $p; rc=$?; kill $w 2>/dev/null; exit $rc").arg("rigs-forward");
        cmd.arg("ssh").args(ssh_args(f));
        crate::ssh::add_target_args(&mut cmd, server);
        crate::ssh::askpass_env(&mut cmd, server);
        cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped());
        cmd.process_group(0);
        let mut child = cmd.spawn()?;
        let stderr = Arc::new(Mutex::new(String::new()));
        if let Some(mut e) = child.stderr.take() {
            let buf = stderr.clone();
            std::thread::spawn(move || {
                let mut chunk = [0u8; 2048];
                while let Ok(n) = e.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    let mut b = buf.lock();
                    b.push_str(&String::from_utf8_lossy(&chunk[..n]));
                    if b.len() > 8000 {
                        let cut = b.len() - 4000;
                        let cut = (cut..b.len()).find(|i| b.is_char_boundary(*i)).unwrap_or(cut);
                        b.drain(..cut);
                    }
                }
            });
        }
        Ok(Proc { child, stderr })
    }

    /// `Some(error)` once the process has ended.
    pub fn exited(&mut self) -> Option<String> {
        match self.child.try_wait() {
            Ok(Some(status)) => {
                std::thread::sleep(std::time::Duration::from_millis(30));
                let err = self.stderr.lock().trim().to_owned();
                Some(friendly(&err, status.code()))
            }
            Ok(None) => None,
            Err(e) => Some(e.to_string()),
        }
    }

    #[cfg(test)]
    pub fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        // Closing stdin makes the shell end ssh; the signal is the backstop.
        drop(self.child.stdin.take());
        unsafe {
            libc::killpg(self.child.id() as i32, libc::SIGTERM);
        }
        let _ = self.child.wait();
    }
}

fn friendly(err: &str, code: Option<i32>) -> String {
    let l = err.to_lowercase();
    let line = err.lines().filter(|l| !l.trim().is_empty()).last().unwrap_or("").trim().to_owned();
    if l.contains("address already in use") || l.contains("cannot listen to port") || l.contains("could not request local forwarding") {
        "That port is already taken on this Mac. Pick another local port.".into()
    } else if l.contains("remote port forwarding failed") {
        "The server refused to listen on that port (it may be taken, or below 1024 without root).".into()
    } else if l.contains("administratively prohibited") || l.contains("forwarding disabled") {
        "The server doesn't allow port forwarding (AllowTcpForwarding in sshd_config).".into()
    } else if err.is_empty() {
        format!("The tunnel closed (ssh exit {}).", code.unwrap_or(-1))
    } else {
        crate::ssh::friendly_error(line).lines().next().unwrap_or("").to_owned()
    }
}

#[derive(Default, Serialize, Deserialize)]
struct File {
    forwards: Vec<Forward>,
}

pub fn load() -> Vec<Forward> {
    store::load::<File>("forwards.json").forwards
}

fn save(list: &[Forward]) {
    store::save("forwards.json", &File { forwards: list.to_vec() });
}

// ---------------------------------------------------------------- manager

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Stopped,
    Starting,
    Active { since: i64 },
    /// Dropped; trying again at `at`.
    Retrying { at: i64, error: String, attempt: u32 },
    Failed(String),
}

impl Status {
    pub fn running(&self) -> bool {
        matches!(self, Status::Starting | Status::Active { .. } | Status::Retrying { .. })
    }
}

struct Live {
    proc: Option<Proc>,
    status: Status,
    started: i64,
    attempt: u32,
}

pub struct Manager {
    pub forwards: Vec<Forward>,
    live: HashMap<String, Live>,
    _tick: Option<Task<()>>,
}

struct Handle(Entity<Manager>);
impl Global for Handle {}

pub fn init(cx: &mut App) {
    let entity = cx.new(|cx| {
        let tick = crate::remote::every(cx, 1, |m: &mut Manager, cx| m.tick(cx));
        Manager { forwards: load(), live: HashMap::new(), _tick: Some(tick) }
    });
    cx.set_global(Handle(entity.clone()));
    // Bring up the tunnels marked to start with Rigs.
    entity.update(cx, |m, cx| {
        let ids: Vec<String> = m.forwards.iter().filter(|f| f.auto_start).map(|f| f.id.clone()).collect();
        for id in ids {
            m.start(&id, cx);
        }
    });
}

pub fn manager(cx: &App) -> Entity<Manager> {
    cx.global::<Handle>().0.clone()
}

/// How many tunnels are up or coming up (for the sidebar badge).
pub fn running(cx: &App) -> usize {
    let m = manager(cx);
    let m = m.read(cx);
    m.forwards.iter().filter(|f| m.status(&f.id).running()).count()
}

impl Manager {
    pub fn status(&self, id: &str) -> Status {
        self.live.get(id).map(|l| l.status.clone()).unwrap_or(Status::Stopped)
    }

    fn server(&self, id: Uuid, cx: &App) -> Option<Server> {
        model::model(cx).read(cx).servers.iter().find(|s| s.id == id).cloned()
    }

    pub fn start(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(f) = self.forwards.iter().find(|f| f.id == id).cloned() else { return };
        let Some(server) = self.server(f.server, cx) else {
            self.live.insert(id.to_owned(), Live { proc: None, status: Status::Failed("Its server was removed from Rigs.".into()), started: 0, attempt: 0 });
            cx.notify();
            return;
        };
        if f.kind != Kind::Remote && !port_free(&f.bind, f.listen_port) {
            self.live.insert(id.to_owned(), Live { proc: None, status: Status::Failed(format!("Port {} is already in use on this Mac.", f.listen_port)), started: 0, attempt: 0 });
            cx.notify();
            return;
        }
        let attempt = self.live.get(id).map(|l| l.attempt).unwrap_or(0);
        let live = match Proc::spawn(&f, &server) {
            Ok(p) => Live { proc: Some(p), status: Status::Starting, started: store::now(), attempt },
            Err(e) => Live { proc: None, status: Status::Failed(format!("Could not start ssh: {e}")), started: 0, attempt },
        };
        self.live.insert(id.to_owned(), live);
        cx.notify();
    }

    pub fn stop(&mut self, id: &str, cx: &mut Context<Self>) {
        self.live.remove(id);
        cx.notify();
    }

    pub fn restart(&mut self, id: &str, cx: &mut Context<Self>) {
        self.live.remove(id);
        self.start(id, cx);
    }

    pub fn upsert(&mut self, f: Forward, cx: &mut Context<Self>) {
        let was_running = self.status(&f.id).running();
        match self.forwards.iter_mut().find(|x| x.id == f.id) {
            Some(x) => *x = f.clone(),
            None => self.forwards.push(f.clone()),
        }
        save(&self.forwards);
        if was_running {
            self.restart(&f.id, cx);
        }
        cx.notify();
    }

    pub fn delete(&mut self, id: &str, cx: &mut Context<Self>) {
        self.live.remove(id);
        self.forwards.retain(|f| f.id != id);
        save(&self.forwards);
        cx.notify();
    }

    pub fn set_auto(&mut self, id: &str, on: bool, cx: &mut Context<Self>) {
        if let Some(f) = self.forwards.iter_mut().find(|f| f.id == id) {
            f.auto_start = on;
        }
        save(&self.forwards);
        cx.notify();
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        let now = store::now();
        let mut changed = false;
        let mut restart: Vec<String> = vec![];
        for f in &self.forwards {
            let Some(l) = self.live.get_mut(&f.id) else { continue };
            match l.status.clone() {
                Status::Retrying { at, .. } if now >= at => restart.push(f.id.clone()),
                Status::Starting | Status::Active { .. } => {
                    let Some(p) = l.proc.as_mut() else { continue };
                    if let Some(err) = p.exited() {
                        let was_up = matches!(l.status, Status::Active { .. });
                        l.proc = None;
                        changed = true;
                        // Only retry a tunnel that had worked; a bad setup fails at once.
                        if f.reconnect && (was_up || l.attempt > 0) && l.attempt < 30 {
                            l.attempt += 1;
                            let wait = [3, 5, 10, 20, 30, 60][(l.attempt as usize - 1).min(5)];
                            l.status = Status::Retrying { at: now + wait, error: err, attempt: l.attempt };
                        } else {
                            l.status = Status::Failed(err);
                        }
                        continue;
                    }
                    if matches!(l.status, Status::Starting) {
                        // Listening locally means ssh is up; Remote has no local
                        // sign, so a few quiet seconds count as up.
                        let up = match f.kind {
                            Kind::Remote => now - l.started >= 3,
                            _ => !port_free(&f.bind, f.listen_port),
                        };
                        if up {
                            l.status = Status::Active { since: now };
                            l.attempt = 0;
                            changed = true;
                        } else if now - l.started > 45 {
                            l.proc = None;
                            l.status = Status::Failed("Timed out opening the tunnel.".into());
                            changed = true;
                        }
                    }
                }
                _ => {}
            }
        }
        for id in restart {
            self.start(&id, cx);
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }
}

// ---------------------------------------------------------------- page

const PRESETS: &[(&str, u16, &str)] = &[
    ("PostgreSQL", 5432, "database"),
    ("MySQL", 3306, "database"),
    ("MongoDB", 27017, "database"),
    ("Redis", 6379, "database"),
    ("HTTP", 80, "globe"),
    ("HTTPS", 443, "globe"),
    ("App", 3000, "globe"),
    ("App", 8080, "globe"),
];

pub struct ForwardsPage {
    search: Entity<InputState>,
    server_filter: Option<Uuid>,
    _subs: Vec<Subscription>,
}

impl ForwardsPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = ui::input(window, cx, "Search name, port or host", "");
        let mut subs = vec![cx.subscribe(&search, |_, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        })];
        subs.push(cx.observe(&manager(cx), |_, _, cx| cx.notify()));
        ForwardsPage { search, server_filter: None, _subs: subs }
    }

    pub(crate) fn open_editor(&mut self, f: Option<Forward>, window: &mut Window, cx: &mut Context<Self>) {
        let server = self.server_filter;
        let d = cx.new(|cx| ForwardDialog::new(f, server, window, cx));
        overlay::open_modal(cx, d.into());
    }

    fn row(&self, t: &Theme, f: &Forward, status: Status, i: usize, cx: &mut Context<Self>) -> AnyElement {
        let m = manager(cx);
        let now = store::now();
        let (dot, label, tone_color): (Hsla, String, Hsla) = match &status {
            Status::Stopped => (t.idle, "Stopped".into(), t.dim),
            Status::Starting => (t.warn, "Connecting…".into(), t.warn),
            Status::Active { since } => (t.success, format!("Active · {}", ui::duration((now - since).max(0) as u64)), t.success),
            Status::Retrying { at, attempt, .. } => (t.warn, format!("Reconnecting in {}s (try {attempt})", (at - now).max(0)), t.warn),
            Status::Failed(_) => (t.danger, "Failed".into(), t.danger),
        };
        let error = match &status {
            Status::Failed(e) => Some(e.clone()),
            Status::Retrying { error, .. } => Some(error.clone()),
            _ => None,
        };
        let running = status.running();
        let tt = t.clone();
        let id = f.id.clone();
        let mut items: Vec<(&'static str, String, bool, Rc<dyn Fn(&mut Window, &mut App)>)> = vec![];
        {
            let (w, ff) = (cx.entity().downgrade(), f.clone());
            items.push(("pencil", "Edit".into(), false, Rc::new(move |window, cx: &mut App| {
                let _ = w.update(cx, |p, cx| p.open_editor(Some(ff.clone()), window, cx));
            })));
        }
        {
            let ff = f.clone();
            items.push(("copy", "Duplicate".into(), false, Rc::new(move |_, cx: &mut App| {
                let mut c = ff.clone();
                c.id = Uuid::new_v4().to_string();
                c.name = format!("{} (copy)", ff.name);
                c.auto_start = false;
                if c.kind != Kind::Remote {
                    let taken: Vec<u16> = manager(cx).read(cx).forwards.iter().map(|f| f.listen_port).collect();
                    c.listen_port = suggest_port(ff.listen_port + 1, &taken);
                }
                c.created_at = store::now();
                manager(cx).update(cx, |m, cx| m.upsert(c, cx));
            })));
        }
        if let Some(server) = self.server_of(f.server, cx) {
            let cmd = command_line(f, &server);
            items.push(("clipboard-copy", "Copy ssh command".into(), false, Rc::new(move |_, cx: &mut App| {
                cx.write_to_clipboard(ClipboardItem::new_string(cmd.clone()));
                overlay::ok(cx, "Command copied");
            })));
        }
        {
            let (on, idd) = (f.auto_start, f.id.clone());
            items.push((if on { "circle-minus" } else { "zap" }, if on { "Don't start with Rigs".into() } else { "Start with Rigs".into() }, false, Rc::new(move |_, cx: &mut App| {
                manager(cx).update(cx, |m, cx| m.set_auto(&idd, !on, cx));
            })));
        }
        {
            let (idd, name) = (f.id.clone(), f.name.clone());
            items.push(("trash-2", "Delete".into(), true, Rc::new(move |_, cx: &mut App| {
                let idd = idd.clone();
                overlay::confirm(cx, format!("Delete “{name}”?"), "The tunnel stops and is removed from Rigs.", None, "Delete", true, move |_, cx| {
                    manager(cx).update(cx, |m, cx| m.delete(&idd, cx));
                });
            })));
        }
        let open_url = f.local_addr().filter(|_| f.kind == Kind::Local && matches!(status, Status::Active { .. })).map(|a| {
            let https = f.target_port == 443 || f.target_port == 8443;
            format!("{}://{a}", if https { "https" } else { "http" })
        });
        let addr = f.local_addr();
        let kind_tone = match f.kind {
            Kind::Local => Tone::Accent,
            Kind::Remote => Tone::Warn,
            Kind::Dynamic => Tone::Success,
        };
        let hover = t.row_hover;
        let (mm, idd) = (m.clone(), id.clone());
        h_flex()
            .id(SharedString::from(format!("fw-{i}")))
            .px(px(14.))
            .py(px(11.))
            .gap(px(14.))
            .items_center()
            .hover(move |s| s.bg(hover))
            .child(ui::toggle(t, SharedString::from(format!("fw-on-{i}")), running, move |_, _, cx| {
                mm.update(cx, |m, cx| if running { m.stop(&idd, cx) } else { m.start(&idd, cx) });
            }))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(3.))
                    .child(h_flex().gap(px(8.)).items_center().child(div().truncate().text_size(px(13.)).font_weight(FontWeight::MEDIUM).child(f.name.clone())).child(ui::pill(t, f.kind.label(), kind_tone)).when(f.auto_start, |d| d.child(ui::pill(t, "starts with Rigs", Tone::Muted))))
                    .child(div().truncate().text_size(px(11.5)).font_family(MONO).text_color(t.dim).child(f.summary()))
                    .when_some(error, |d, e| d.child(div().text_size(px(11.5)).text_color(t.danger).child(e))),
            )
            .child(
                h_flex()
                    .w(px(190.))
                    .flex_none()
                    .gap(px(7.))
                    .items_center()
                    .child(ui::dot(dot, 7.))
                    .child(div().truncate().text_size(px(12.)).text_color(tone_color).child(label)),
            )
            .child(
                h_flex()
                    .w(px(170.))
                    .flex_none()
                    .gap(px(6.))
                    .justify_end()
                    .when_some(addr.filter(|_| running), |d, a| {
                        d.child(ui::icon_button(t, SharedString::from(format!("fw-cp-{i}")), "clipboard-copy", "Copy address", move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(a.clone()));
                            overlay::ok(cx, format!("Copied {a}"));
                        }))
                    })
                    .when_some(open_url, |d, u| {
                        d.child(ui::icon_button(t, SharedString::from(format!("fw-open-{i}")), "external-link", "Open in browser", move |_, _, cx| cx.open_url(&u)))
                    })
                    .when(matches!(status, Status::Failed(_) | Status::Retrying { .. }), |d| {
                        let (mm, idd) = (m.clone(), id.clone());
                        d.child(ui::button(SharedString::from(format!("fw-retry-{i}")), "Retry").small().icon("refresh-cw").on_click(move |_, _, cx| mm.update(cx, |m, cx| m.restart(&idd, cx))).render(t))
                    })
                    .child(ui::menu(t, format!("fwm-{i}"), move |open| ui::icon_trigger(&tt, "ellipsis", open).into_any_element(), items)),
            )
            .into_any_element()
    }

    fn server_of(&self, id: Uuid, cx: &App) -> Option<Server> {
        model::model(cx).read(cx).servers.iter().find(|s| s.id == id).cloned()
    }
}

impl Render for ForwardsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let m = manager(cx);
        let forwards = m.read(cx).forwards.clone();
        let servers = model::model(cx).read(cx).servers.clone();
        let q = ui::value(&self.search, cx).to_lowercase();
        let active = forwards.iter().filter(|f| m.read(cx).status(&f.id).running()).count();
        let header = ui::page_header(
            &t,
            "Port Forwarding",
            Some(format!("{} tunnel{} · {active} running. Reach a server's private ports from this Mac, or share a Mac port with the server.", forwards.len(), if forwards.len() == 1 { "" } else { "s" }).into()),
            vec![
                ui::button("fw-stop-all", "Stop all").icon("square").disabled(active == 0).on_click(|_, _, cx| {
                    manager(cx).update(cx, |m, cx| {
                        m.live.clear();
                        cx.notify();
                    })
                }).render(&t).into_any_element(),
                ui::primary("fw-new", "New tunnel").icon("plus").disabled(servers.is_empty()).tooltip(if servers.is_empty() { "Add a server first" } else { "Forward a port" }).on_click(cx.listener(|p, _, window, cx| p.open_editor(None, window, cx))).render(&t).into_any_element(),
            ],
        );
        if forwards.is_empty() {
            let body = ui::empty_state(
                &t,
                "network",
                "No tunnels yet",
                "Open a database, admin panel or any private port on a server as if it ran on this Mac. Tunnels use your saved SSH login and can start with Rigs.",
                vec![ui::primary("fw-first", "New tunnel").icon("plus").disabled(servers.is_empty()).on_click(cx.listener(|p, _, window, cx| p.open_editor(None, window, cx))).render(&t).into_any_element()],
            );
            return div().id("fw-scroll").size_full().overflow_y_scroll().child(v_flex().px(px(28.)).py(px(24.)).gap(px(18.)).child(header).child(body)).into_any_element();
        }
        let mut opts: Vec<(Option<Uuid>, String)> = vec![(None, "All servers".into())];
        let mut with: Vec<&Server> = servers.iter().filter(|s| forwards.iter().any(|f| f.server == s.id)).collect();
        with.sort_by_key(|s| s.name.to_lowercase());
        opts.extend(with.iter().map(|s| (Some(s.id), s.name.clone())));
        let weak = cx.entity().downgrade();
        let toolbar = h_flex()
            .gap(px(8.))
            .items_center()
            .child(div().w(px(280.)).child(ui::text_field(&t, "fw-q", &self.search)))
            .child(ui::dropdown(&t, "fw-server", None, opts, &self.server_filter, move |v, _, cx| {
                let _ = weak.update(cx, |p, cx| {
                    p.server_filter = v;
                    cx.notify();
                });
            }));
        let mut groups: Vec<AnyElement> = vec![];
        let mut i = 0;
        let mut ids: Vec<Uuid> = forwards.iter().map(|f| f.server).collect();
        ids.dedup();
        let mut ids_sorted: Vec<Uuid> = vec![];
        for id in ids {
            if !ids_sorted.contains(&id) {
                ids_sorted.push(id);
            }
        }
        ids_sorted.sort_by_key(|id| servers.iter().find(|s| s.id == *id).map(|s| s.name.to_lowercase()).unwrap_or_default());
        for sid in ids_sorted {
            if self.server_filter.is_some_and(|f| f != sid) {
                continue;
            }
            let list: Vec<&Forward> = forwards
                .iter()
                .filter(|f| f.server == sid)
                .filter(|f| q.is_empty() || f.name.to_lowercase().contains(&q) || f.summary().to_lowercase().contains(&q) || f.listen_port.to_string().contains(&q) || f.target_port.to_string().contains(&q))
                .collect();
            if list.is_empty() {
                continue;
            }
            let server = servers.iter().find(|s| s.id == sid);
            let name = server.map(|s| s.name.clone()).unwrap_or_else(|| "Removed server".into());
            let host = server.map(|s| format!("{}@{}", s.user, s.host)).unwrap_or_default();
            let mut rows = vec![];
            for f in list {
                let st = m.read(cx).status(&f.id);
                rows.push(self.row(&t, f, st, i, cx));
                i += 1;
            }
            groups.push(
                v_flex()
                    .gap(px(8.))
                    .child(h_flex().gap(px(8.)).items_center().child(ui::icon("server", 13., t.muted)).child(div().text_size(px(12.5)).font_weight(FontWeight::SEMIBOLD).child(name)).child(div().text_size(px(11.5)).font_family(MONO).text_color(t.dim).child(host)))
                    .child(ui::card(&t, rows))
                    .into_any_element(),
            );
        }
        if groups.is_empty() {
            groups.push(ui::empty_state(&t, "search", "No tunnels match", "Try another word or server.", vec![]).into_any_element());
        }
        div()
            .id("fw-scroll")
            .size_full()
            .overflow_y_scroll()
            .child(v_flex().px(px(28.)).py(px(24.)).gap(px(18.)).child(header).child(toolbar).children(groups).child(div().text_size(px(11.5)).text_color(t.dim).child("Tunnels run as their own ssh processes and stop when Rigs quits.")))
            .into_any_element()
    }
}

// ---------------------------------------------------------------- dialog

struct ForwardDialog {
    existing: Option<Forward>,
    servers: Vec<Server>,
    server: Option<Uuid>,
    kind: Kind,
    name: Entity<InputState>,
    bind: Entity<InputState>,
    listen: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    auto_start: bool,
    reconnect: bool,
    start_now: bool,
    lan: bool,
    /// Ports listening on the server, for quick picks.
    remote_ports: Option<Result<Vec<(String, u16, String)>, String>>,
    loading_ports: bool,
    error: Option<String>,
    _subs: Vec<Subscription>,
}

impl ForwardDialog {
    fn new(f: Option<Forward>, server: Option<Uuid>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut servers = model::model(cx).read(cx).servers.clone();
        servers.sort_by_key(|s| s.name.to_lowercase());
        let taken: Vec<u16> = manager(cx).read(cx).forwards.iter().map(|f| f.listen_port).collect();
        let connected: Vec<Uuid> = model::model(cx).read(cx).workspaces.keys().copied().collect();
        let server = f.as_ref().map(|f| f.server).or(server).or_else(|| servers.iter().find(|s| connected.contains(&s.id)).map(|s| s.id)).or_else(|| servers.first().map(|s| s.id));
        let base = f.clone().unwrap_or(Forward {
            id: String::new(),
            server: server.unwrap_or_default(),
            name: String::new(),
            kind: Kind::Local,
            bind: "127.0.0.1".into(),
            listen_port: suggest_port(15432, &taken),
            target_host: "localhost".into(),
            target_port: 5432,
            auto_start: false,
            reconnect: true,
            created_at: store::now(),
        });
        let lan = base.bind == "0.0.0.0";
        let name = ui::input(window, cx, "Production database", &base.name);
        let bind = ui::input(window, cx, "127.0.0.1", &base.bind);
        let listen = ui::input(window, cx, "15432", &base.listen_port.to_string());
        let host = ui::input(window, cx, "localhost", &base.target_host);
        let port = ui::input(window, cx, "5432", &base.target_port.to_string());
        name.update(cx, |n, cx| n.focus(window, cx));
        let mut subs = vec![];
        for i in [&name, &bind, &listen, &host, &port] {
            subs.push(cx.subscribe(i, |d: &mut Self, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    d.error = None;
                    cx.notify();
                }
            }));
        }
        let mut d = ForwardDialog { existing: f.clone(), servers, server, kind: base.kind, name, bind, listen, host, port, auto_start: base.auto_start, reconnect: base.reconnect, start_now: true, lan, remote_ports: None, loading_ports: false, error: None, _subs: subs };
        d.load_ports(cx);
        d
    }

    /// Lists what listens on the server, if it is open in Rigs (read only).
    fn load_ports(&mut self, cx: &mut Context<Self>) {
        self.remote_ports = None;
        let Some(id) = self.server else { return };
        let Some(session) = crate::scripts::live_session(cx, id).filter(|s| s.is_alive()) else { return };
        self.loading_ports = true;
        crate::remote::exec(cx, &session, "ss -ltnpH 2>/dev/null || ss -ltnH 2>/dev/null", |d: &mut Self, out, cx| {
            d.loading_ports = false;
            d.remote_ports = Some(match out {
                Ok(o) => Ok(parse_ss(&o.stdout)),
                Err(e) => Err(format!("{e:#}")),
            });
            cx.notify();
        })
        .detach();
    }

    fn set_kind(&mut self, k: Kind, window: &mut Window, cx: &mut Context<Self>) {
        if self.kind == k {
            return;
        }
        self.kind = k;
        let taken: Vec<u16> = manager(cx).read(cx).forwards.iter().map(|f| f.listen_port).collect();
        match k {
            Kind::Dynamic => self.listen.update(cx, |s, cx| s.set_value(suggest_port(1080, &taken).to_string(), window, cx)),
            Kind::Remote => {
                self.bind.update(cx, |s, cx| s.set_value("127.0.0.1", window, cx));
                self.listen.update(cx, |s, cx| s.set_value("9000", window, cx));
                self.port.update(cx, |s, cx| s.set_value("3000", window, cx));
                self.lan = false;
            }
            Kind::Local => self.listen.update(cx, |s, cx| s.set_value(suggest_port(15432, &taken).to_string(), window, cx)),
        }
        self.error = None;
        cx.notify();
    }

    fn pick(&mut self, name: &str, port: u16, window: &mut Window, cx: &mut Context<Self>) {
        let taken: Vec<u16> = manager(cx).read(cx).forwards.iter().filter(|f| Some(&f.id) != self.existing.as_ref().map(|e| &e.id)).map(|f| f.listen_port).collect();
        self.port.update(cx, |s, cx| s.set_value(port.to_string(), window, cx));
        let local = if port < 1024 { 8000 + port } else if port < 10000 { 10000 + port } else { port + 1 };
        self.listen.update(cx, |s, cx| s.set_value(suggest_port(local, &taken).to_string(), window, cx));
        if ui::value(&self.name, cx).trim().is_empty() {
            let server = self.servers.iter().find(|s| Some(s.id) == self.server).map(|s| s.name.clone()).unwrap_or_default();
            self.name.update(cx, |s, cx| s.set_value(format!("{server} {name}").trim().to_owned(), window, cx));
        }
        self.error = None;
        cx.notify();
    }

    fn build_named(&self, cx: &App) -> Result<Forward, String> {
        let mut f = self.build_raw(cx)?;
        if f.name.is_empty() {
            f.name = "tunnel".into();
        }
        Ok(f)
    }

    fn build_raw(&self, cx: &App) -> Result<Forward, String> {
        let server = self.server.ok_or("Pick a server.")?;
        let p = |s: &Entity<InputState>| -> Result<u16, String> { ui::value(s, cx).trim().parse::<u16>().ok().filter(|p| *p > 0).ok_or_else(|| "port".to_owned()) };
        Ok(Forward {
            id: String::new(),
            server,
            name: ui::value(&self.name, cx).trim().to_owned(),
            kind: self.kind,
            bind: if self.kind != Kind::Remote && self.lan { "0.0.0.0".to_owned() } else { Some(ui::value(&self.bind, cx).trim().to_owned()).filter(|b| !b.is_empty()).unwrap_or_else(|| "127.0.0.1".into()) },
            listen_port: p(&self.listen)?,
            target_host: if self.kind == Kind::Dynamic { String::new() } else { ui::value(&self.host, cx).trim().to_owned() },
            target_port: if self.kind == Kind::Dynamic { 0 } else { p(&self.port)? },
            auto_start: false,
            reconnect: true,
            created_at: 0,
        })
    }

    fn build(&self, cx: &App) -> Result<Forward, String> {
        let server = self.server.ok_or("Pick a server.")?;
        let p = |s: &Entity<InputState>, what: &str| -> Result<u16, String> { ui::value(s, cx).trim().parse::<u16>().ok().filter(|p| *p > 0).ok_or_else(|| format!("{what} must be a port from 1 to 65535.")) };
        let listen_port = p(&self.listen, if self.kind == Kind::Remote { "The server port" } else { "The local port" })?;
        let target_port = if self.kind == Kind::Dynamic { 0 } else { p(&self.port, "The target port")? };
        let bind = if self.kind != Kind::Remote && self.lan { "0.0.0.0".to_owned() } else { ui::value(&self.bind, cx).trim().to_owned() };
        let f = Forward {
            id: self.existing.as_ref().map(|e| e.id.clone()).unwrap_or_else(|| Uuid::new_v4().to_string()),
            server,
            name: ui::value(&self.name, cx).trim().to_owned(),
            kind: self.kind,
            bind: if bind.is_empty() { "127.0.0.1".into() } else { bind },
            listen_port,
            target_host: if self.kind == Kind::Dynamic { String::new() } else { ui::value(&self.host, cx).trim().to_owned() },
            target_port,
            auto_start: self.auto_start,
            reconnect: self.reconnect,
            created_at: self.existing.as_ref().map(|e| e.created_at).unwrap_or_else(store::now),
        };
        f.validate()?;
        let m = manager(cx);
        let m = m.read(cx);
        if let Some(other) = m.forwards.iter().find(|o| o.id != f.id && o.kind != Kind::Remote && f.kind != Kind::Remote && o.listen_port == f.listen_port) {
            return Err(format!("“{}” already uses local port {}.", other.name, f.listen_port));
        }
        let ours_running = self.existing.as_ref().is_some_and(|e| e.listen_port == f.listen_port && m.status(&e.id).running());
        if f.kind != Kind::Remote && !ours_running && !port_free(&f.bind, f.listen_port) {
            return Err(format!("Port {} is already in use on this Mac.", f.listen_port));
        }
        if f.kind != Kind::Remote && f.listen_port < 1024 {
            return Err("Ports below 1024 need root on this Mac. Use a higher local port.".into());
        }
        Ok(f)
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let f = match self.build(cx) {
            Ok(f) => f,
            Err(e) => {
                self.error = Some(e);
                cx.notify();
                return;
            }
        };
        let start = self.start_now;
        let new = self.existing.is_none();
        let id = f.id.clone();
        let name = f.name.clone();
        manager(cx).update(cx, |m, cx| {
            let running = m.status(&id).running();
            m.upsert(f, cx);
            if start && !running {
                m.start(&id, cx);
            }
        });
        overlay::close_modal(cx);
        overlay::ok(cx, if new { format!("Added “{name}”") } else { format!("Saved “{name}”") });
    }
}

/// `ss -ltn` lines as (address, port, program).
pub fn parse_ss(out: &str) -> Vec<(String, u16, String)> {
    let re = regex::Regex::new(r#"users:\(\("([^"]+)""#).unwrap();
    let mut v: Vec<(String, u16, String)> = vec![];
    for l in out.lines() {
        let cols: Vec<&str> = l.split_whitespace().collect();
        let Some(local) = cols.iter().find(|c| c.contains(':') && c.rsplit(':').next().is_some_and(|p| p.parse::<u16>().is_ok())) else { continue };
        let Some((addr, port)) = local.rsplit_once(':') else { continue };
        let Ok(port) = port.parse::<u16>() else { continue };
        let prog = re.captures(l).map(|c| c[1].to_owned()).unwrap_or_default();
        let addr = addr.trim_matches(|c| c == '[' || c == ']').to_owned();
        if !v.iter().any(|(_, p, _)| *p == port) {
            v.push((addr, port, prog));
        }
    }
    v.sort_by_key(|x| x.1);
    v
}

impl Render for ForwardDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let weak = cx.entity().downgrade();
        let opts: Vec<(Option<Uuid>, String)> = self.servers.iter().map(|s| (Some(s.id), format!("{}  ·  {}@{}", s.name, s.user, s.host))).collect();
        let server_pick = ui::dropdown(&t, "fd-server", None, opts, &self.server, {
            let w = weak.clone();
            move |v, _, cx| {
                let _ = w.update(cx, |d, cx| {
                    d.server = v;
                    d.load_ports(cx);
                    cx.notify();
                });
            }
        });
        let kinds = ui::segmented(&t, "fd-kind", &[(Kind::Local, "Local → server"), (Kind::Remote, "Server → this Mac"), (Kind::Dynamic, "SOCKS proxy")], &self.kind, {
            let w = weak.clone();
            move |k, window, cx| {
                let _ = w.update(cx, |d, cx| d.set_kind(k, window, cx));
            }
        });
        let explain = match self.kind {
            Kind::Local => "A port on this Mac that reaches a host and port as the server sees them. Use it for databases and admin panels that only listen on the server.",
            Kind::Remote => "A port on the server that reaches a host and port as this Mac sees them. Use it to show the server something running on your Mac.",
            Kind::Dynamic => "A SOCKS5 proxy on this Mac. Point a browser at it to browse as if you were on the server's network.",
        };
        let (listen_label, target_label) = match self.kind {
            Kind::Remote => ("Port on the server", "Host as this Mac sees it"),
            _ => ("Port on this Mac", "Host as the server sees it"),
        };
        // The command preview shows before a name is typed.
        let preview = self.build(cx).or_else(|_| {
            self.build_named(cx)
        }).ok().map(|f| {
            let s = self.servers.iter().find(|s| Some(s.id) == self.server).cloned();
            s.map(|s| command_line(&f, &s)).unwrap_or_default()
        });
        let presets = h_flex().gap(px(5.)).flex_wrap().children(PRESETS.iter().enumerate().map(|(i, (name, port, icon))| {
            let (name, port) = (*name, *port);
            let hover = t.control_hover;
            h_flex()
                .id(("fd-pre", i))
                .gap(px(5.))
                .items_center()
                .px(px(8.))
                .h(px(24.))
                .rounded(px(6.))
                .border_1()
                .border_color(t.subtle_border)
                .bg(t.control)
                .text_size(px(11.5))
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .on_click(cx.listener(move |d, _, window, cx| d.pick(name, port, window, cx)))
                .child(ui::icon(icon, 11., t.muted))
                .child(format!("{name} {port}"))
        }));
        let detected: AnyElement = match &self.remote_ports {
            _ if self.loading_ports => h_flex().gap(px(6.)).items_center().child(ui::spinner("fd-ports", 11., t.dim)).child(div().text_size(px(11.5)).text_color(t.dim).child("Looking at the server's ports…")).into_any_element(),
            Some(Ok(ports)) if !ports.is_empty() => h_flex()
                .gap(px(5.))
                .flex_wrap()
                .child(div().text_size(px(11.5)).text_color(t.dim).child("Listening on the server:"))
                .children(ports.iter().take(16).enumerate().map(|(i, (addr, port, prog))| {
                    let (port, label) = (*port, if prog.is_empty() { port.to_string() } else { format!("{port} {prog}") });
                    let name = if prog.is_empty() { format!("port {port}") } else { prog.clone() };
                    let hover = t.control_hover;
                    div()
                        .id(("fd-det", i))
                        .px(px(7.))
                        .h(px(22.))
                        .flex()
                        .items_center()
                        .rounded(px(5.))
                        .bg(alpha(t.accent, 0.1))
                        .text_size(px(11.))
                        .font_family(MONO)
                        .text_color(t.accent)
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover))
                        .tooltip(ui::tip(format!("listens on {addr}")))
                        .on_click(cx.listener(move |d, _, window, cx| d.pick(&name, port, window, cx)))
                        .child(label)
                }))
                .into_any_element(),
            Some(Err(e)) => div().text_size(px(11.5)).text_color(t.dim).child(format!("Couldn't list the server's ports: {e}")).into_any_element(),
            _ => div().text_size(px(11.5)).text_color(t.dim).child("Open the server in Rigs to see the ports it listens on.").into_any_element(),
        };
        let content = v_flex()
            .gap(px(14.))
            .child(h_flex().gap(px(12.)).child(div().flex_1().child(ui::field(&t, "Name", true, ui::text_field(&t, "fd-name", &self.name)))).child(div().w(px(300.)).child(ui::field(&t, "Server", true, server_pick))))
            .child(v_flex().gap(px(8.)).child(h_flex().child(kinds)).child(div().text_size(px(12.)).line_height(px(17.)).text_color(t.muted).child(explain)))
            .when(self.kind == Kind::Local, |d| d.child(v_flex().gap(px(6.)).child(presets).child(detected)))
            .child(
                h_flex()
                    .gap(px(10.))
                    .items_end()
                    .child(div().w(px(130.)).child(ui::field(&t, listen_label, true, ui::mono_field(&t, "fd-listen", &self.listen))))
                    .when(self.kind != Kind::Dynamic, |d| {
                        d.child(div().pb(px(8.)).child(ui::icon("arrow-right", 14., t.dim)))
                            .child(div().flex_1().child(ui::field(&t, target_label, true, ui::mono_field(&t, "fd-host", &self.host))))
                            .child(div().w(px(110.)).child(ui::field(&t, "Port", true, ui::mono_field(&t, "fd-port", &self.port))))
                    }),
            )
            .child(
                v_flex()
                    .gap(px(9.))
                    .when(self.kind != Kind::Remote, |d| {
                        d.child(h_flex().gap(px(8.)).items_center().child(ui::toggle(&t, "fd-lan", self.lan, cx.listener(|d, _, _, cx| {
                            d.lan = !d.lan;
                            cx.notify();
                        }))).child(div().text_size(px(12.5)).child("Let other devices on my network use it")).when(self.lan, |d| d.child(ui::pill(&t, "listens on 0.0.0.0", Tone::Warn))))
                    })
                    .when(self.kind == Kind::Remote, |d| d.child(h_flex().gap(px(8.)).items_center().child(div().w(px(130.)).child(ui::mono_field(&t, "fd-bind", &self.bind))).child(div().text_size(px(11.5)).text_color(t.dim).child("Address on the server. 0.0.0.0 needs GatewayPorts in sshd_config."))))
                    .child(h_flex().gap(px(8.)).items_center().child(ui::toggle(&t, "fd-auto", self.auto_start, cx.listener(|d, _, _, cx| {
                        d.auto_start = !d.auto_start;
                        cx.notify();
                    }))).child(div().text_size(px(12.5)).child("Start when Rigs opens")))
                    .child(h_flex().gap(px(8.)).items_center().child(ui::toggle(&t, "fd-re", self.reconnect, cx.listener(|d, _, _, cx| {
                        d.reconnect = !d.reconnect;
                        cx.notify();
                    }))).child(div().text_size(px(12.5)).child("Reconnect if it drops"))),
            )
            .when_some(preview, |d, p| {
                d.child(v_flex().gap(px(4.)).child(div().text_size(px(10.5)).font_weight(FontWeight::MEDIUM).text_color(t.dim).child("SAME AS RUNNING")).child(div().px(px(10.)).py(px(7.)).rounded(px(6.)).bg(t.rail).border_1().border_color(t.subtle_border).font_family(MONO).text_size(px(11.)).text_color(t.muted).child(p)))
            });
        let running = self.existing.as_ref().is_some_and(|e| manager(cx).read(cx).status(&e.id).running());
        let footer = vec![
            if running {
                div().flex_1().text_size(px(11.5)).text_color(if self.error.is_some() { t.danger } else { t.dim }).child(self.error.clone().unwrap_or_else(|| "Saving restarts the running tunnel.".into())).into_any_element()
            } else {
                div().flex_1().text_size(px(11.5)).text_color(t.danger).child(self.error.clone().unwrap_or_default()).into_any_element()
            },
            ui::button("fd-cancel", "Cancel").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element(),
            if self.existing.is_some() {
                ui::primary("fd-save", "Save").icon("check").on_click(cx.listener(|d, _, _, cx| {
                    d.start_now = false;
                    d.save(cx)
                })).render(&t).into_any_element()
            } else {
                ui::primary("fd-save", "Save and start").icon("play").on_click(cx.listener(|d, _, _, cx| d.save(cx))).render(&t).into_any_element()
            },
        ];
        overlay::frame(&t, if self.existing.is_some() { "Edit tunnel" } else { "New tunnel" }, 700., content, footer)
    }
}

#[cfg(test)]
mod tests {
    use super::{Forward, Kind, parse_ss, port_free, ssh_args, suggest_port};
    use uuid::Uuid;

    fn fw(kind: Kind) -> Forward {
        Forward { id: "x".into(), server: Uuid::nil(), name: "db".into(), kind, bind: "127.0.0.1".into(), listen_port: 15432, target_host: "localhost".into(), target_port: 5432, auto_start: false, reconnect: true, created_at: 0 }
    }

    #[test]
    fn specs() {
        assert_eq!(fw(Kind::Local).spec(), "127.0.0.1:15432:localhost:5432");
        assert_eq!(fw(Kind::Dynamic).spec(), "127.0.0.1:15432");
        let mut r = fw(Kind::Remote);
        r.target_host = "::1".into();
        assert_eq!(r.spec(), "127.0.0.1:15432:[::1]:5432");
        assert!(ssh_args(&fw(Kind::Local)).windows(2).any(|w| w == ["-o", "ExitOnForwardFailure=yes"]));
        assert_eq!(fw(Kind::Local).local_addr().as_deref(), Some("127.0.0.1:15432"));
        assert_eq!(fw(Kind::Remote).local_addr(), None);
    }

    #[test]
    fn validation() {
        assert!(fw(Kind::Local).validate().is_ok());
        let mut f = fw(Kind::Local);
        f.target_host = "".into();
        assert!(f.validate().is_err());
        let mut f = fw(Kind::Dynamic);
        f.target_host = "".into();
        f.target_port = 0;
        assert!(f.validate().is_ok());
        let mut f = fw(Kind::Local);
        f.name = " ".into();
        assert!(f.validate().is_err());
    }

    #[test]
    fn parses_ss() {
        let out = "LISTEN 0 4096 127.0.0.1:5432 0.0.0.0:* users:((\"postgres\",pid=1,fd=5))\nLISTEN 0 511 0.0.0.0:80 0.0.0.0:*\nLISTEN 0 511 [::]:80 [::]:*\nLISTEN 0 128 [::1]:6379 [::]:*\n";
        let v = parse_ss(out);
        assert_eq!(v, vec![("0.0.0.0".into(), 80, "".into()), ("127.0.0.1".into(), 5432, "postgres".into()), ("::1".into(), 6379, "".into())]);
    }

    #[test]
    fn ports() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let p = l.local_addr().unwrap().port();
        assert!(!port_free("127.0.0.1", p));
        drop(l);
        assert!(port_free("127.0.0.1", p));
        assert_ne!(suggest_port(p, &[p]), p);
    }
}

#[cfg(test)]
mod live {
    use super::{Forward, Kind, Proc, port_free, suggest_port};
    use std::io::{Read as _, Write as _};
    use std::time::{Duration, Instant};

    fn wait_listen(port: u16) -> bool {
        let end = Instant::now() + Duration::from_secs(15);
        while Instant::now() < end {
            if !port_free("127.0.0.1", port) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    }

    fn http_get(stream: &mut std::net::TcpStream) -> String {
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        stream.write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n").unwrap();
        let mut s = String::new();
        let _ = stream.read_to_string(&mut s);
        s
    }

    #[test]
    #[ignore]
    fn live_forwards() {
        let Some(s) = crate::testkit::session() else { return };
        let server = s.server.clone();
        // Local: a Mac port reaches the container's private http.server.
        let lp = suggest_port(25800, &[]);
        let mut f = Forward { id: "t".into(), server: server.id, name: "web".into(), kind: Kind::Local, bind: "127.0.0.1".into(), listen_port: lp, target_host: "127.0.0.1".into(), target_port: 8000, auto_start: false, reconnect: true, created_at: 0 };
        let mut p = Proc::spawn(&f, &server).unwrap();
        assert!(wait_listen(lp), "local forward never listened: {}", p.stderr.lock());
        let mut c = std::net::TcpStream::connect(("127.0.0.1", lp)).unwrap();
        let body = http_get(&mut c);
        assert!(body.starts_with("HTTP/1.0 200"), "{body}");
        assert!(p.exited().is_none());
        // A second tunnel on the same port fails cleanly, with a clear reason.
        let mut dup = Proc::spawn(&f, &server).unwrap();
        let end = Instant::now() + Duration::from_secs(15);
        let err = loop {
            if let Some(e) = dup.exited() {
                break e;
            }
            assert!(Instant::now() < end, "duplicate tunnel kept running");
            std::thread::sleep(Duration::from_millis(100));
        };
        assert!(err.contains("already taken"), "{err}");
        let pid = p.pid();
        drop(p);
        assert!(port_free("127.0.0.1", lp), "port still held after stop");
        assert!(unsafe { libc::kill(pid as i32, 0) } != 0, "shell still alive");

        // If Rigs dies (its end of the pipe closes, no signal), ssh ends too.
        let mut p = Proc::spawn(&f, &server).unwrap();
        assert!(wait_listen(lp));
        drop(p.child.stdin.take());
        let end = Instant::now() + Duration::from_secs(10);
        while !port_free("127.0.0.1", lp) {
            assert!(Instant::now() < end, "tunnel outlived its parent");
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(p.exited().is_some());
        drop(p);

        // Dynamic: a SOCKS5 CONNECT to the container's 127.0.0.1:8000.
        f.kind = Kind::Dynamic;
        f.listen_port = suggest_port(lp + 1, &[]);
        let p = Proc::spawn(&f, &server).unwrap();
        assert!(wait_listen(f.listen_port));
        let mut c = std::net::TcpStream::connect(("127.0.0.1", f.listen_port)).unwrap();
        c.write_all(&[5, 1, 0]).unwrap();
        let mut b = [0u8; 2];
        c.read_exact(&mut b).unwrap();
        assert_eq!(b, [5, 0]);
        c.write_all(&[5, 1, 0, 1, 127, 0, 0, 1, 0x1f, 0x40]).unwrap();
        let mut r = [0u8; 10];
        c.read_exact(&mut r).unwrap();
        assert_eq!(r[1], 0, "SOCKS connect refused");
        assert!(http_get(&mut c).starts_with("HTTP/1.0 200"));
        drop(p);

        // Remote: the container reaches a listener on this Mac.
        let mac = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mac_port = mac.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut c, _)) = mac.accept() {
                let mut buf = [0u8; 512];
                let _ = c.read(&mut buf);
                let _ = c.write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 8\r\n\r\nfrom-mac");
            }
        });
        f.kind = Kind::Remote;
        f.listen_port = 19099;
        f.target_host = "127.0.0.1".into();
        f.target_port = mac_port;
        let mut p = Proc::spawn(&f, &server).unwrap();
        std::thread::sleep(Duration::from_secs(3));
        assert!(p.exited().is_none(), "remote forward ended: {}", p.stderr.lock());
        let out = crate::testkit::sh(&s, "python3 -c \"import urllib.request as u; print(u.urlopen('http://127.0.0.1:19099/', timeout=10).read().decode())\"");
        assert!(out.contains("from-mac"), "{out}");
        drop(p);
        std::thread::sleep(Duration::from_millis(500));
        let out = crate::testkit::sh(&s, "python3 -c \"import socket; s=socket.socket(); s.settimeout(3); print('open' if s.connect_ex(('127.0.0.1', 19099)) == 0 else 'closed')\"");
        assert_eq!(out.trim(), "closed", "remote port still open");
        s.disconnect();
    }
}
