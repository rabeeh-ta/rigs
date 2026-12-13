//! Logs: a rail of every log the server has (web, runtimes, containers,
//! databases, system, custom paths) and a live viewer with levels, search,
//! timestamps, older-line paging, download, truncate and delete.

use super::{Ctx, is_visible, sudo_exec};
use crate::overlay;
use crate::ssh::{Output, StreamHandle, sh_quote};
use crate::theme::{MONO, Theme, alpha};
use crate::ui::{self, Tone};
use crate::workspace::Section;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::input::{InputEvent, InputState};
use gpui_base::{h_flex, v_flex};
use regex::Regex;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::LazyLock;
use std::time::Duration;

const DISCOVER: &str = r#"emit() {
  p="$4"
  if [ -e "$p" ]; then
    sz=$(stat -c%s "$p" 2>/dev/null || echo 0)
    mt=$(stat -c%Y "$p" 2>/dev/null || echo 0)
    rd=0; [ -r "$p" ] && rd=1
    echo "$1||$2||$3||$p||$rd||$sz||$mt"
  fi
}
if [ -f /etc/debian_version ]; then FAM=debian;
elif [ -f /etc/redhat-release ] || [ -f /etc/system-release ]; then FAM=rhel;
else FAM=unknown; fi
echo "!!L!!"
echo "FAM||$FAM"
emit web nginx-access file /var/log/nginx/access.log
emit web nginx-error file /var/log/nginx/error.log
for f in /var/log/nginx/*.log; do case "$f" in */access.log|*/error.log) ;; *) emit web nginx-vhost glob "$f";; esac; done
if [ "$FAM" = "rhel" ]; then
  emit web apache-access file /var/log/httpd/access_log
  emit web apache-error file /var/log/httpd/error_log
else
  emit web apache-access file /var/log/apache2/access.log
  emit web apache-error file /var/log/apache2/error.log
fi
for f in /var/log/caddy/*.log; do emit web caddy glob "$f"; done
emit web haproxy file /var/log/haproxy.log
for f in "$HOME"/.pm2/logs/*.log; do emit runtime pm2 glob "$f"; done
for f in /var/log/php*-fpm.log /var/log/php-fpm/*.log /var/log/php/*.log; do emit runtime php-fpm glob "$f"; done
for f in /var/log/supervisor/*.log; do emit runtime supervisor glob "$f"; done
for f in /var/log/gunicorn/*.log; do emit runtime gunicorn glob "$f"; done
if command -v systemctl >/dev/null 2>&1 && systemctl cat docker.service >/dev/null 2>&1; then echo "runtime||docker||journal||docker.service||1||0||0"; fi
emit database mysql file /var/log/mysql/error.log
emit database mariadb file /var/log/mariadb/mariadb.log
for f in /var/log/postgresql/*.log; do emit database postgres glob "$f"; done
for f in /var/log/redis/*.log; do emit database redis glob "$f"; done
for f in /var/log/mongodb/*.log; do emit database mongodb glob "$f"; done
if [ "$FAM" = "rhel" ]; then
  emit system syslog file /var/log/messages
  emit system auth file /var/log/secure
else
  emit system syslog file /var/log/syslog
  emit system auth file /var/log/auth.log
fi
emit system kernel file /var/log/kern.log
emit system fail2ban file /var/log/fail2ban.log
emit system ufw file /var/log/ufw.log
if command -v journalctl >/dev/null 2>&1; then echo "system||journal||journal||journalctl||1||0||0"; fi
if command -v systemctl >/dev/null 2>&1; then
  systemctl list-units --type=service --state=running --no-legend --plain 2>/dev/null | awk '{print $1}' | grep -vE '^(systemd-|user@|getty@|serial-getty@|dbus|polkit|ssh|cron|rsyslog|snapd|unattended|multipathd|irqbalance|ModemManager|networkd-dispatcher|udisks2|accounts-daemon|packagekit|chrony|qemu-guest|iscsid|atd|containerd)' | head -40 | while read u; do echo "services||unit||journal||$u||1||0||0"; done
fi
if command -v docker >/dev/null 2>&1 && docker ps >/dev/null 2>&1; then
  docker ps --format "{{.Names}}" | while read name; do
    echo "containers||docker-container||docker||${name}||1||0||0"
  done
fi
echo "!!E!!""#;

const GROUPS: [(&str, &str); 7] = [
    ("services", "Services"),
    ("web", "Web Servers"),
    ("runtime", "Runtime & Apps"),
    ("containers", "Containers"),
    ("database", "Databases"),
    ("system", "System & Auth"),
    ("custom", "Custom Paths"),
];

const SINCE: [(&str, &str, u64); 6] = [("all", "All", 0), ("10m", "10 min", 600), ("1h", "1 hour", 3600), ("6h", "6 hours", 21600), ("24h", "24 hours", 86400), ("7d", "7 days", 604800)];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    File,
    Journal,
    Docker,
}

#[derive(Clone, Debug)]
struct Source {
    group: String,
    kind: Kind,
    path: String,
    unit: Option<String>,
    key: String,
    label: String,
    icon: &'static str,
    readable: bool,
    size: f64,
    mtime: i64,
    custom: bool,
}

impl Source {
    fn deletable(&self) -> bool {
        self.kind == Kind::File
    }
    fn gz(&self) -> bool {
        self.path.to_lowercase().ends_with(".gz")
    }
    fn subtitle(&self) -> String {
        match (self.kind, &self.unit) {
            (Kind::Journal, Some(u)) => format!("journal · {u}"),
            (Kind::Journal, None) => "systemd journal".into(),
            (Kind::Docker, _) => format!("docker · {}", self.path),
            _ => self.path.clone(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) enum Level {
    Inf,
    Wrn,
    Err,
    Dbg,
}

impl Level {
    pub(super) const ALL: [Level; 4] = [Level::Inf, Level::Wrn, Level::Err, Level::Dbg];
    pub(super) fn tag(self) -> &'static str {
        match self {
            Level::Inf => "INF",
            Level::Wrn => "WRN",
            Level::Err => "ERR",
            Level::Dbg => "DBG",
        }
    }
    pub(super) fn color(self) -> Hsla {
        rgb(match self {
            Level::Inf => 0x7ee578,
            Level::Wrn => 0xf5b301,
            Level::Err => 0xff365f,
            Level::Dbg => 0x93c5fd,
        })
        .into()
    }
}

#[derive(Clone)]
struct Line {
    text: SharedString,
    level: Option<Level>,
    ts: Option<i64>,
    live: bool,
}

#[derive(Clone, PartialEq)]
enum Status {
    Idle,
    Loading,
    Ok,
    Permission,
    NotFound,
    Error(String),
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Following,
    Stopped,
    OneTimeGz,
    Disconnected,
}

pub struct LogsView {
    ctx: Ctx,
    sources: Vec<Source>,
    discovering: bool,
    discover_error: Option<String>,
    discovered: bool,
    custom: Vec<String>,
    rail_q: Entity<InputState>,
    add_input: Entity<InputState>,
    add_error: Option<String>,
    adding: bool,
    folded: HashSet<String>,
    active: Option<Source>,
    lines: Vec<Line>,
    partial: String,
    visible: Vec<usize>,
    list: ListState,
    status: Status,
    mode: Mode,
    stream: Option<StreamHandle>,
    _rx: Option<Task<()>>,
    epoch: u64,
    paused: bool,
    held: Vec<Line>,
    user_stopped: bool,
    n_lines: usize,
    since: &'static str,
    levels: HashSet<Level>,
    query: Entity<InputState>,
    q: String,
    show_ts: bool,
    wrap: bool,
    colorize: bool,
    expanded: bool,
    has_more: bool,
    loading_older: bool,
    older_note: Option<String>,
    dropped: usize,
    downloading: bool,
    busy_path: Option<String>,
    server_tz: jiff::tz::TimeZone,
    _subs: Vec<Subscription>,
    _watch: Task<()>,
}

const CAP: usize = 5000;
const OLDER_CAP: usize = 20000;

impl LogsView {
    pub fn new(ctx: Ctx, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let rail_q = ui::input(window, cx, "Search log files…", "");
        let add_input = ui::input(window, cx, "/var/log/app.log", "");
        let query = ui::input(window, cx, "Search logs…", "");
        let subs = vec![
            cx.subscribe(&rail_q, |_, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify()
                }
            }),
            cx.subscribe(&add_input, |v: &mut Self, _, ev: &InputEvent, cx| match ev {
                InputEvent::Change => {
                    if v.add_error.take().is_some() {
                        cx.notify()
                    }
                }
                InputEvent::PressEnter { .. } => v.add_custom(cx),
                _ => {}
            }),
            cx.subscribe(&query, |v: &mut Self, input, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    v.q = ui::value(&input, cx).to_lowercase();
                    v.refilter();
                    cx.notify();
                }
            }),
        ];
        let list = ListState::new(0, ListAlignment::Top, px(400.));
        list.set_follow_mode(FollowMode::Tail);
        let server_tz = jiff::tz::TimeZone::get(&ctx.info.tz).unwrap_or(jiff::tz::TimeZone::UTC);
        let custom = load_custom(&ctx);
        // Stop following while the section is hidden, pick it up on return.
        let watch = cx.spawn(async move |this, cx| {
            let mut was = true;
            loop {
                cx.background_executor().timer(Duration::from_millis(700)).await;
                let Ok(()) = this.update(cx, |v, cx| {
                    let now = is_visible(&v.ctx, Section::Logs, cx);
                    if now != was {
                        was = now;
                        if !now {
                            v.stop_stream();
                        } else if v.active.is_some() && !v.user_stopped {
                            v.open(cx);
                        }
                    }
                    if !v.ctx.session.is_alive() && v.mode != Mode::Disconnected {
                        v.stop_stream();
                        v.mode = Mode::Disconnected;
                        cx.notify();
                    }
                }) else {
                    break;
                };
            }
        });
        let mut v = LogsView {
            ctx,
            sources: vec![],
            discovering: false,
            discover_error: None,
            discovered: false,
            custom,
            rail_q,
            add_input,
            add_error: None,
            adding: false,
            folded: HashSet::new(),
            active: None,
            lines: vec![],
            partial: String::new(),
            visible: vec![],
            list,
            status: Status::Idle,
            mode: Mode::Stopped,
            stream: None,
            _rx: None,
            epoch: 0,
            paused: false,
            held: vec![],
            user_stopped: false,
            n_lines: 200,
            since: "all",
            levels: HashSet::new(),
            query,
            q: String::new(),
            show_ts: false,
            wrap: true,
            colorize: false,
            expanded: false,
            has_more: false,
            loading_older: false,
            older_note: None,
            dropped: 0,
            downloading: false,
            busy_path: None,
            server_tz,
            _subs: subs,
            _watch: watch,
        };
        v.discover(cx);
        v
    }

    fn is_root(&self) -> bool {
        self.ctx.server.user == "root"
    }
    fn can_sudo(&self) -> bool {
        self.is_root() || self.ctx.info.sudo != "no"
    }
    fn needs_sudo(&self, s: &Source) -> bool {
        !s.readable && !self.is_root()
    }

    // ---- discovery & custom paths ----

    fn discover(&mut self, cx: &mut Context<Self>) {
        self.discovering = true;
        cx.notify();
        crate::remote::exec(cx, &self.ctx.session, DISCOVER, |v: &mut Self, out, cx| {
            v.discovering = false;
            v.discovered = true;
            match out {
                Ok(o) => {
                    v.sources = parse_sources(&o.stdout);
                    v.discover_error = None;
                    if v.sources.is_empty() && !o.stderr.trim().is_empty() {
                        v.discover_error = Some(o.stderr.trim().to_owned());
                    }
                }
                Err(e) => v.discover_error = Some(format!("{e:#}")),
            }
            v.merge_custom();
            let still = v.active.as_ref().and_then(|a| v.all_sources().into_iter().find(|s| s.key == a.key));
            match still {
                Some(s) => v.active = Some(s),
                None => {
                    v.active = None;
                    v.pick_default(cx);
                }
            }
        })
        .detach();
    }

    fn merge_custom(&mut self) {
        self.sources.retain(|s| !s.custom);
        for p in &self.custom {
            let label = p.rsplit('/').next().unwrap_or(p).to_owned();
            self.sources.push(Source {
                group: "custom".into(),
                kind: Kind::File,
                path: p.clone(),
                unit: None,
                key: format!("custom:{p}"),
                label,
                icon: "file-text",
                readable: true,
                size: 0.,
                mtime: 0,
                custom: true,
            });
        }
    }

    fn all_sources(&self) -> Vec<Source> {
        self.sources.clone()
    }

    fn pick_default(&mut self, cx: &mut Context<Self>) {
        let ordered = self.ordered(None);
        let pick = if self.can_sudo() {
            ordered.into_iter().next()
        } else {
            ordered.iter().find(|s| s.kind == Kind::Journal && s.readable).cloned().or_else(|| ordered.iter().find(|s| s.readable).cloned()).or(ordered.into_iter().next())
        };
        if let Some(s) = pick {
            self.select(s, cx);
        }
    }

    fn ordered(&self, q: Option<&str>) -> Vec<Source> {
        let mut out = vec![];
        for (g, _) in GROUPS {
            let mut items: Vec<Source> = self
                .sources
                .iter()
                .filter(|s| s.group == g || (g == "custom" && !GROUPS.iter().any(|(k, _)| *k == s.group)))
                .filter(|s| q.is_none_or(|q| q.is_empty() || s.label.to_lowercase().contains(q) || s.path.to_lowercase().contains(q)))
                .cloned()
                .collect();
            items.sort_by(|a, b| b.mtime.cmp(&a.mtime).then(a.label.to_lowercase().cmp(&b.label.to_lowercase())));
            out.extend(items);
        }
        out
    }

    fn add_custom(&mut self, cx: &mut Context<Self>) {
        if self.adding {
            return;
        }
        let path = ui::value(&self.add_input, cx).trim().to_owned();
        let err = if path.is_empty() {
            Some("Enter a file path.")
        } else if !path.starts_with('/') {
            Some("Use an absolute path (starting with /).")
        } else if self.custom.contains(&path) {
            Some("That path is already added.")
        } else {
            None
        };
        if let Some(e) = err {
            self.add_error = Some(e.into());
            cx.notify();
            return;
        }
        let p = sh_quote(&path);
        let script = format!("if [ -d {p} ]; then echo IS_DIR; elif [ ! -e {p} ]; then echo MISSING; elif [ ! -f {p} ]; then echo NOT_FILE; elif [ -r {p} ]; then echo OK_R; else echo OK_NR; fi");
        self.adding = true;
        cx.notify();
        crate::remote::exec(cx, &self.ctx.session, script, move |v: &mut Self, out, cx| {
            v.adding = false;
            let r = out.map(|o| o.stdout.trim().to_owned());
            let err = match r.as_deref() {
                Ok("IS_DIR") => Some("That's a folder, not a log file. Add a file inside it, like /var/log/syslog.".to_owned()),
                Ok("NOT_FILE") => Some("Not a regular file, so it can't be read as a log.".into()),
                Ok("MISSING") => Some("File not found on the server.".into()),
                Ok("OK_R") | Ok("OK_NR") => None,
                Ok(other) => Some(if other.is_empty() { "Could not add path.".into() } else { other.to_owned() }),
                Err(e) => Some(format!("{e:#}")),
            };
            if let Some(e) = err {
                v.add_error = Some(e);
                return;
            }
            let readable = matches!(r.as_deref(), Ok("OK_R"));
            v.custom.push(path.clone());
            save_custom(&v.ctx, &v.custom);
            v.merge_custom();
            if let Some(s) = v.sources.iter_mut().find(|s| s.custom && s.path == path) {
                s.readable = readable;
            }
            let src = v.sources.iter().find(|s| s.custom && s.path == path).cloned();
            v.add_input.update(cx, |_, _| {});
            if let Some(s) = src {
                v.select(s, cx);
            }
            overlay::ok(cx, "Log path added");
        })
        .detach();
    }

    fn remove_custom(&mut self, path: &str, cx: &mut Context<Self>) {
        self.custom.retain(|p| p != path);
        save_custom(&self.ctx, &self.custom);
        self.merge_custom();
        if self.active.as_ref().is_some_and(|a| a.custom && a.path == path) {
            self.stop_stream();
            self.active = None;
            self.pick_default(cx);
        }
        cx.notify();
    }

    // ---- reading ----

    fn select(&mut self, s: Source, cx: &mut Context<Self>) {
        let changed = self.active.as_ref().is_none_or(|a| a.key != s.key);
        self.active = Some(s);
        if changed {
            self.levels.clear();
            self.since = "all";
            self.paused = false;
            self.user_stopped = false;
            self.query.update(cx, |_, _| {});
            self.q.clear();
        }
        self.open(cx);
    }

    fn reset_buffer(&mut self) {
        self.lines.clear();
        self.partial.clear();
        self.visible.clear();
        self.held.clear();
        self.dropped = 0;
        self.has_more = false;
        self.older_note = None;
        self.list.reset(0);
        self.list.set_follow_mode(FollowMode::Tail);
    }

    fn stop_stream(&mut self) {
        self.stream.take();
        self._rx.take();
        if self.mode == Mode::Following {
            self.mode = Mode::Stopped;
        }
    }

    fn open(&mut self, cx: &mut Context<Self>) {
        let Some(src) = self.active.clone() else { return };
        self.stop_stream();
        self.reset_buffer();
        self.epoch += 1;
        self.status = Status::Loading;
        if !self.ctx.session.is_alive() {
            self.mode = Mode::Disconnected;
            cx.notify();
            return;
        }
        if src.gz() {
            self.mode = Mode::OneTimeGz;
            self.snapshot(false, cx);
        } else if self.user_stopped {
            self.mode = Mode::Stopped;
            self.snapshot(false, cx);
        } else if !self.needs_sudo(&src) {
            self.follow(cx);
        } else {
            // Read once with sudo (asks for the password if needed), then follow with it.
            self.mode = Mode::Stopped;
            self.snapshot_then_follow(cx);
        }
        cx.notify();
    }

    fn since_secs(&self) -> u64 {
        SINCE.iter().find(|s| s.0 == self.since).map(|s| s.2).unwrap_or(0)
    }

    fn server_since(&self, src: &Source) -> bool {
        matches!(src.kind, Kind::Journal | Kind::Docker)
    }

    fn journal(&self, src: &Source, extra: &str) -> String {
        let unit = src.unit.as_ref().map(|u| format!(" -u {}", sh_quote(u))).unwrap_or_default();
        let secs = self.since_secs();
        let since = if secs > 0 { format!(" --since \"-{secs}s\"") } else { String::new() };
        format!("journalctl{unit}{extra}{since} --no-pager -o short-iso")
    }

    fn docker_since(&self) -> String {
        let secs = self.since_secs();
        if secs > 0 { format!(" --since {secs}s") } else { String::new() }
    }

    fn snapshot_cmd(&self, src: &Source, n: usize) -> String {
        let p = sh_quote(&src.path);
        match src.kind {
            Kind::Journal => self.journal(src, &format!(" -n {n}")),
            Kind::Docker => format!("docker logs --tail {n}{} {p} 2>&1", self.docker_since()),
            Kind::File if src.gz() => format!("zcat -- {p} | tail -n {n}"),
            Kind::File => format!("tail -n {n} -- {p}"),
        }
    }

    fn follow_cmd(&self, src: &Source) -> String {
        let n = self.n_lines;
        let p = sh_quote(&src.path);
        match src.kind {
            Kind::Journal => format!("{} 2>&1", self.journal(src, &format!(" -n {n} -f"))),
            Kind::Docker => format!("docker logs -f --tail {n}{} {p} 2>&1", self.docker_since()),
            Kind::File => format!("tail -n {n} -F -- {p} 2>&1"),
        }
    }

    fn run_read(&mut self, script: String, sudo: bool, cx: &mut Context<Self>, done: impl FnOnce(&mut Self, anyhow::Result<Output>, &mut Context<Self>) + 'static) {
        if sudo {
            sudo_exec(cx, &self.ctx.session.clone(), script, done);
        } else {
            crate::remote::exec(cx, &self.ctx.session, script, done).detach();
        }
    }

    fn snapshot(&mut self, force_sudo: bool, cx: &mut Context<Self>) {
        let Some(src) = self.active.clone() else { return };
        let sudo = force_sudo || self.needs_sudo(&src);
        let epoch = self.epoch;
        let n = self.n_lines;
        let script = self.snapshot_cmd(&src, n);
        self.status = Status::Loading;
        self.run_read(script, sudo, cx, move |v: &mut Self, out, cx| {
            if v.epoch != epoch {
                return;
            }
            match classify(&out) {
                Status::Permission if !sudo && v.can_sudo() && !v.is_root() => {
                    if let Some(a) = v.active.as_mut() {
                        a.readable = false;
                    }
                    v.snapshot(true, cx);
                }
                Status::Ok => {
                    let text = out.map(|o| o.stdout).unwrap_or_default();
                    v.lines.clear();
                    v.partial.clear();
                    v.ingest(&text, true, false);
                    v.has_more = v.lines.len() >= n && v.lines.len() < OLDER_CAP;
                    v.status = Status::Ok;
                    v.refilter();
                    v.list.scroll_to_end();
                }
                s => v.status = s,
            }
            cx.notify();
        });
    }

    fn snapshot_then_follow(&mut self, cx: &mut Context<Self>) {
        let Some(src) = self.active.clone() else { return };
        let epoch = self.epoch;
        let n = self.n_lines;
        let script = self.snapshot_cmd(&src, n);
        self.run_read(script, true, cx, move |v: &mut Self, out, cx| {
            if v.epoch != epoch {
                return;
            }
            match classify(&out) {
                Status::Ok if !src.gz() => v.follow(cx),
                Status::Ok => {
                    v.ingest(&out.map(|o| o.stdout).unwrap_or_default(), true, false);
                    v.status = Status::Ok;
                    v.refilter();
                }
                s => v.status = s,
            }
            cx.notify();
        });
    }

    fn follow(&mut self, cx: &mut Context<Self>) {
        let Some(src) = self.active.clone() else { return };
        self.stop_stream();
        let sudo = self.needs_sudo(&src);
        let cmd = self.follow_cmd(&src);
        let (tx, rx) = async_channel::unbounded::<String>();
        let handle = match self.ctx.session.stream(&cmd, sudo, move |chunk| tx.send_blocking(chunk.to_owned()).is_ok()) {
            Ok(h) => h,
            Err(e) => {
                self.status = Status::Error(format!("{e:#}"));
                return;
            }
        };
        self.stream = Some(handle);
        self.mode = Mode::Following;
        self.status = Status::Loading;
        self.lines.clear();
        self.partial.clear();
        self.refilter();
        let epoch = self.epoch;
        static FAIL: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?im)^(?:tail: cannot open .*(?:permission denied|no such file)|tail: .*: is a directory|sudo: .*(?:password is required|a terminal is required|no tty)|journalctl: .*permission|error response from daemon|error: no such container)").unwrap()
        });
        self._rx = Some(cx.spawn(async move |this, cx| {
            let started = std::time::Instant::now();
            let mut first = true;
            loop {
                let next = futures::future::select(Box::pin(rx.recv()), Box::pin(cx.background_executor().timer(Duration::from_millis(2000)))).await;
                let mut chunk = match next {
                    futures::future::Either::Left((Ok(c), _)) => c,
                    futures::future::Either::Left((Err(_), _)) => {
                        // The stream ended (the source went away or the command failed).
                        let _ = this.update(cx, |v, cx| {
                            if v.epoch == epoch && v.mode == Mode::Following {
                                v.stream.take();
                                v.mode = Mode::Stopped;
                                if v.lines.is_empty() {
                                    v.snapshot(false, cx);
                                }
                                cx.notify();
                            }
                        });
                        break;
                    }
                    futures::future::Either::Right(_) => {
                        // Quiet log: show the empty-but-live state.
                        let _ = this.update(cx, |v, cx| {
                            if v.epoch == epoch && v.status == Status::Loading {
                                v.status = Status::Ok;
                                cx.notify();
                            }
                        });
                        continue;
                    }
                };
                while let Ok(more) = rx.try_recv() {
                    chunk.push_str(&more);
                }
                let failed = first && FAIL.is_match(&chunk);
                let live = started.elapsed() > Duration::from_millis(1200);
                let stop = this
                    .update(cx, |v, cx| {
                        if v.epoch != epoch {
                            return true;
                        }
                        if failed {
                            v.stop_stream();
                            v.snapshot(false, cx);
                            return true;
                        }
                        v.ingest(&chunk, false, live);
                        v.status = Status::Ok;
                        cx.notify();
                        false
                    })
                    .unwrap_or(true);
                if stop {
                    break;
                }
                first = false;
                cx.background_executor().timer(Duration::from_millis(100)).await;
            }
        }));
    }

    /// Splits `text` into lines and appends them (held while paused).
    fn ingest(&mut self, text: &str, complete: bool, live: bool) {
        let clean = strip_ansi(text);
        self.partial.push_str(&clean);
        let mut parts: Vec<String> = self.partial.split('\n').map(|s| s.trim_end_matches('\r').to_owned()).collect();
        self.partial = if complete { String::new() } else { parts.pop().unwrap_or_default() };
        if complete && parts.last().is_some_and(|l| l.is_empty()) {
            parts.pop();
        }
        if parts.is_empty() {
            return;
        }
        let mut prev = self.lines.last().map(|l| (l.level, l.ts)).unwrap_or((None, None));
        let mut new = Vec::with_capacity(parts.len());
        for raw in parts {
            let text: String = if raw.len() > 10_000 { format!("{}… (cut)", &raw[..raw.floor_char_boundary(10_000)]) } else { raw };
            let cont = is_continuation(&text);
            let level = if cont { prev.0 } else { detect_level(&text) };
            let ts = parse_ts(&text, &self.server_tz).or(prev.1);
            prev = (level, ts);
            new.push(Line { text: text.into(), level, ts, live });
        }
        if self.paused {
            self.held.extend(new);
            if self.held.len() > CAP {
                let extra = self.held.len() - CAP;
                self.held.drain(..extra);
                self.dropped += extra;
            }
            return;
        }
        let start = self.lines.len();
        self.lines.extend(new);
        let cap = if self.has_more || self.lines.len() > CAP + 1000 { OLDER_CAP.max(CAP) } else { CAP };
        if self.lines.len() > cap + 500 {
            let extra = self.lines.len() - cap;
            self.lines.drain(..extra);
            self.dropped += extra;
            self.refilter();
        } else {
            let before = self.visible.len();
            for i in start..self.lines.len() {
                if self.matches(&self.lines[i], None) {
                    self.visible.push(i);
                }
            }
            self.list.splice(before..before, self.visible.len() - before);
        }
    }

    fn matches(&self, l: &Line, cutoff: Option<i64>) -> bool {
        if !self.levels.is_empty() && !l.level.is_some_and(|lv| self.levels.contains(&lv)) {
            return false;
        }
        if !self.q.is_empty() && !l.text.to_lowercase().contains(&self.q) {
            return false;
        }
        if let Some(c) = cutoff {
            if l.ts.is_none_or(|t| t < c) {
                return false;
            }
        }
        true
    }

    fn client_cutoff(&self) -> Option<i64> {
        let src = self.active.as_ref()?;
        let secs = self.since_secs();
        (secs > 0 && !self.server_since(src)).then(|| crate::store::now() - secs as i64)
    }

    fn refilter(&mut self) {
        let cutoff = self.client_cutoff();
        self.visible = (0..self.lines.len()).filter(|&i| self.matches(&self.lines[i], cutoff)).collect();
        let following = self.list.is_following_tail();
        self.list.reset(self.visible.len());
        if following {
            self.list.set_follow_mode(FollowMode::Tail);
        }
    }

    fn set_paused(&mut self, p: bool, cx: &mut Context<Self>) {
        self.paused = p;
        if !p {
            let held = std::mem::take(&mut self.held);
            let start = self.lines.len();
            self.lines.extend(held);
            let before = self.visible.len();
            let cutoff = self.client_cutoff();
            for i in start..self.lines.len() {
                if self.matches(&self.lines[i], cutoff) {
                    self.visible.push(i);
                }
            }
            self.list.splice(before..before, self.visible.len() - before);
            self.list.set_follow_mode(FollowMode::Tail);
        }
        cx.notify();
    }

    fn load_older(&mut self, cx: &mut Context<Self>) {
        let Some(src) = self.active.clone() else { return };
        if self.loading_older {
            return;
        }
        if self.mode == Mode::Following {
            self.user_stopped = true;
            self.stop_stream();
        }
        let loaded = self.lines.len();
        let chunk = self.n_lines;
        let total = loaded + chunk;
        let drop = if loaded > 0 { format!("awk -v k={loaded} '{{ if (NR>k) print buf[NR%k]; buf[NR%k]=$0 }}'") } else { "cat".into() };
        let p = sh_quote(&src.path);
        let script = match src.kind {
            Kind::Journal => format!("{} | {drop}", self.journal(&src, &format!(" -n {total}"))),
            Kind::Docker => format!("docker logs --tail {total}{} {p} 2>&1 | {drop}", self.docker_since()),
            Kind::File if src.gz() => format!("zcat -- {p} | tail -n {total} | {drop}"),
            Kind::File => format!("tail -n {total} -- {p} | {drop}"),
        };
        self.loading_older = true;
        cx.notify();
        let epoch = self.epoch;
        let sudo = self.needs_sudo(&src);
        let server_since = self.server_since(&src) && self.since != "all";
        self.run_read(script, sudo, cx, move |v: &mut Self, out, cx| {
            v.loading_older = false;
            if v.epoch != epoch {
                return;
            }
            match classify(&out) {
                Status::Ok => {
                    let text = out.map(|o| o.stdout).unwrap_or_default();
                    let mut older: Vec<Line> = vec![];
                    let mut prev = (None, None);
                    for raw in strip_ansi(&text).lines() {
                        let cont = is_continuation(raw);
                        let level = if cont { prev.0 } else { detect_level(raw) };
                        let ts = parse_ts(raw, &v.server_tz).or(prev.1);
                        prev = (level, ts);
                        older.push(Line { text: raw.to_owned().into(), level, ts, live: false });
                    }
                    let got = older.len();
                    if got < chunk {
                        v.has_more = false;
                        v.older_note = Some(if server_since { "No older lines in this time range.".into() } else { "Beginning of log".into() });
                    }
                    if v.lines.len() + got >= OLDER_CAP {
                        v.has_more = false;
                        v.older_note = Some("20,000-line limit reached. Download the log to see more.".into());
                    }
                    let following = false;
                    older.extend(std::mem::take(&mut v.lines));
                    v.lines = older;
                    v.refilter();
                    let _ = following;
                    v.list.set_follow_mode(FollowMode::Normal);
                    v.list.scroll_to(ListOffset { item_ix: got.min(v.visible.len()), offset_in_item: px(0.) });
                }
                Status::Permission => overlay::err(cx, "Lost read access to this log."),
                Status::NotFound => overlay::err(cx, "The log was rotated or removed."),
                Status::Error(e) => overlay::err(cx, if e.is_empty() { "Could not read older lines.".into() } else { e }),
                _ => {}
            }
        });
    }

    fn download(&mut self, cx: &mut Context<Self>) {
        let Some(src) = self.active.clone() else { return };
        if self.downloading {
            return;
        }
        let p = sh_quote(&src.path);
        let cmd = match src.kind {
            Kind::Journal => {
                let unit = src.unit.as_ref().map(|u| format!(" -u {}", sh_quote(u))).unwrap_or_default();
                format!("journalctl{unit} --no-pager -o short-iso")
            }
            Kind::Docker => format!("docker logs {p} 2>&1"),
            Kind::File if src.gz() => format!("zcat -- {p}"),
            Kind::File => format!("cat -- {p}"),
        };
        // The last 50 MB is plenty and keeps the transfer sane.
        let script = format!("{{ {cmd}; }} | tail -c 52428800");
        self.downloading = true;
        cx.notify();
        let label: String = src.label.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
        let sudo = self.needs_sudo(&src);
        self.run_read(script, sudo, cx, move |v: &mut Self, out, cx| {
            v.downloading = false;
            match out {
                Ok(o) if o.ok() || !o.stdout.is_empty() => {
                    let stamp = jiff::Zoned::now().strftime("%Y%m%d-%H%M%S").to_string();
                    let dir = dirs::download_dir().unwrap_or_else(|| dirs::home_dir().unwrap_or_default());
                    let path = dir.join(format!("{}-logs-{stamp}.txt", if label.is_empty() { "log".into() } else { label }));
                    match std::fs::write(&path, strip_ansi(&o.stdout)) {
                        Ok(()) => {
                            overlay::ok(cx, format!("Downloaded {}", path.file_name().unwrap_or_default().to_string_lossy()));
                            cx.reveal_path(&path);
                        }
                        Err(e) => overlay::err(cx, format!("Couldn't save the log: {e}")),
                    }
                }
                Ok(o) => overlay::err(cx, format!("Couldn't download the log: {}", o.stderr.trim())),
                Err(e) => overlay::err(cx, format!("{e:#}")),
            }
        });
    }

    fn file_action(&mut self, delete: bool, cx: &mut Context<Self>) {
        let Some(src) = self.active.clone() else { return };
        let p = sh_quote(&src.path);
        let script = if delete { format!("rm -f -- {p}") } else { format!("truncate -s 0 -- {p} || sh -c \": > {}\"", src.path.replace('"', "\\\"")) };
        let weak = cx.entity().downgrade();
        let (title, what, stays) = if delete {
            ("Delete this log file?", "The file is removed from the server.", "The other logs on this server.")
        } else {
            ("Truncate this log file?", "The file becomes empty.", "The file and its permissions.")
        };
        overlay::confirm(
            cx,
            title,
            format!("{what} Kept: {stays} You can't undo this."),
            Some(format!("{}\n\n$ {script}", src.path)),
            if delete { "Delete" } else { "Truncate" },
            true,
            move |_, cx| {
                let script = script.clone();
                let src = src.clone();
                let _ = weak.update(cx, |v, cx| {
                    v.busy_path = Some(src.path.clone());
                    cx.notify();
                    let sudo = v.needs_sudo(&src);
                    v.run_read(script, sudo, cx, move |v: &mut Self, out, cx| {
                        v.busy_path = None;
                        match out {
                            Ok(o) if o.ok() => {
                                if delete {
                                    overlay::ok(cx, "Log file deleted");
                                    if src.custom {
                                        v.remove_custom(&src.path, cx);
                                    }
                                    v.discover(cx);
                                } else {
                                    overlay::ok(cx, "Log cleared");
                                    v.open(cx);
                                }
                            }
                            Ok(o) if delete && src.custom && o.stderr.to_lowercase().contains("is a directory") => {
                                v.remove_custom(&src.path, cx);
                                overlay::ok(cx, "Removed from the list. The folder on the server was not touched.");
                            }
                            Ok(o) => overlay::err(cx, format!("Rigs couldn't {} this log file: {}", if delete { "delete" } else { "truncate" }, o.stderr.trim())),
                            Err(e) => overlay::err(cx, format!("{e:#}")),
                        }
                    });
                });
            },
        );
    }

    // ---- rendering ----

    fn tool(t: &Theme, id: &'static str, icon: &'static str, tip: &str, active: bool, disabled: bool) -> Stateful<Div> {
        let b = ui::icon_button(t, id, icon, tip, |_, _, _| {});
        b.when(active, |d| d.bg(alpha(t.accent, 0.16)).text_color(t.accent)).when(disabled, |d| d.opacity(0.4))
    }

    fn render_rail(&mut self, t: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let q = ui::value(&self.rail_q, cx).to_lowercase();
        let active_key = self.active.as_ref().map(|a| a.key.clone());
        let mut body: Vec<AnyElement> = vec![];
        if self.discovering && self.sources.iter().all(|s| s.custom) {
            for i in 0..8 {
                body.push(div().px(px(12.)).py(px(5.)).child(ui::skeleton(t, relative(if i % 2 == 0 { 0.8 } else { 0.6 }).into(), 14.)).into_any_element());
            }
        } else if self.sources.is_empty() {
            body.push(div().p(px(14.)).text_size(px(12.)).text_color(t.dim).child(self.discover_error.clone().unwrap_or_else(|| "No logs detected".into())).into_any_element());
        }
        let mut any = false;
        for (g, title) in GROUPS {
            let mut items: Vec<Source> = self
                .sources
                .iter()
                .filter(|s| s.group == g)
                .filter(|s| q.is_empty() || s.label.to_lowercase().contains(&q) || s.path.to_lowercase().contains(&q))
                .cloned()
                .collect();
            if items.is_empty() {
                continue;
            }
            any = true;
            items.sort_by(|a, b| b.mtime.cmp(&a.mtime).then(a.label.to_lowercase().cmp(&b.label.to_lowercase())));
            let folded = self.folded.contains(g);
            let gk = g.to_owned();
            body.push(
                h_flex()
                    .id(SharedString::from(format!("grp-{g}")))
                    .px(px(12.))
                    .pt(px(10.))
                    .pb(px(4.))
                    .gap(px(5.))
                    .items_center()
                    .cursor_pointer()
                    .on_click(cx.listener(move |v, _, _, cx| {
                        if !v.folded.remove(&gk) {
                            v.folded.insert(gk.clone());
                        }
                        cx.notify();
                    }))
                    .child(ui::icon(if folded { "chevron-right" } else { "chevron-down" }, 11., t.dim))
                    .child(div().flex_1().text_size(px(10.5)).font_weight(FontWeight::SEMIBOLD).text_color(t.dim).child(title.to_uppercase()))
                    .child(div().text_size(px(10.5)).text_color(t.dim).child(items.len().to_string()))
                    .into_any_element(),
            );
            if folded {
                continue;
            }
            for s in items {
                let active = active_key.as_deref() == Some(&s.key);
                let meta = [if s.size > 0. { short_size(s.size) } else { String::new() }, if s.mtime > 0 { short_age(s.mtime) } else { String::new() }]
                    .into_iter()
                    .filter(|x| !x.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · ");
                let hover = t.hover;
                let s2 = s.clone();
                let busy = self.busy_path.as_deref() == Some(&s.path);
                body.push(
                    h_flex()
                        .id(SharedString::from(format!("src-{}", s.key)))
                        .mx(px(6.))
                        .px(px(8.))
                        .py(px(5.))
                        .gap(px(8.))
                        .rounded(px(6.))
                        .items_center()
                        .cursor_pointer()
                        .when(active, |d| d.bg(t.selected))
                        .when(!active, |d| d.hover(move |st| st.bg(hover)))
                        .on_click(cx.listener(move |v, _, _, cx| v.select(s2.clone(), cx)))
                        .child(ui::icon(s.icon, 13., if active { t.foreground } else { t.dim }))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(div().truncate().text_size(px(12.5)).text_color(if active { t.foreground } else { t.muted }).font_weight(if active { FontWeight::MEDIUM } else { FontWeight::NORMAL }).child(s.label.clone()))
                                .when(!meta.is_empty(), |d| d.child(div().text_size(px(10.5)).text_color(t.dim).child(meta))),
                        )
                        .when(!s.readable, |d| d.child(ui::icon("shield", 11., t.warn)))
                        .when(busy, |d| d.child(ui::spinner(SharedString::from(format!("busy-{}", s.key)), 11., t.dim)))
                        .into_any_element(),
                );
            }
        }
        if !any && !q.is_empty() && !self.sources.is_empty() {
            let rq = self.rail_q.clone();
            body.push(
                v_flex()
                    .p(px(14.))
                    .gap(px(6.))
                    .child(div().text_size(px(12.)).text_color(t.dim).child(format!("No logs match “{q}”")))
                    .child(div().id("clear-rail").text_size(px(12.)).text_color(t.accent).cursor_pointer().child("Clear search").on_click(cx.listener(move |_, _, window, cx| rq.update(cx, |s, cx| s.set_value("", window, cx)))))
                    .into_any_element(),
            );
        }
        let count = self.sources.len();
        v_flex()
            .w(px(250.))
            .h_full()
            .flex_none()
            .border_r_1()
            .border_color(t.border)
            .bg(t.chrome)
            .child(
                h_flex()
                    .h(px(44.))
                    .px(px(12.))
                    .gap(px(6.))
                    .items_center()
                    .border_b_1()
                    .border_color(t.border)
                    .child(div().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).child("Log Sources"))
                    .child(div().flex_1().text_size(px(11.)).font_family(MONO).text_color(t.dim).child(count.to_string()))
                    .child(if self.discovering {
                        ui::spinner("rescan-spin", 13., t.dim).into_any_element()
                    } else {
                        ui::icon_button(t, "rescan", "refresh-cw", "Rescan logs", |_, _, _| {}).on_click(cx.listener(|v, _, _, cx| v.discover(cx))).into_any_element()
                    }),
            )
            .child(div().p(px(8.)).child(ui::text_field(t, "rail-search", &self.rail_q)))
            .child(div().id("rail-list").flex_1().min_h_0().overflow_y_scroll().pb(px(8.)).children(body))
            .child(
                v_flex()
                    .p(px(8.))
                    .gap(px(5.))
                    .border_t_1()
                    .border_color(t.border)
                    .child(div().text_size(px(10.5)).font_weight(FontWeight::SEMIBOLD).text_color(t.dim).child("ADD A LOG FILE"))
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .child(div().flex_1().child(ui::mono_field(t, "add-path", &self.add_input)))
                            .child(if self.adding {
                                div().size(px(26.)).flex().items_center().justify_center().child(ui::spinner("adding", 13., t.dim)).into_any_element()
                            } else {
                                ui::icon_button(t, "add-path-btn", "plus", "Add this path", |_, _, _| {}).on_click(cx.listener(|v, _, _, cx| v.add_custom(cx))).into_any_element()
                            }),
                    )
                    .when_some(self.add_error.clone(), |d, e| d.child(div().text_size(px(11.)).text_color(t.danger).child(e))),
            )
    }

    fn render_line(&self, ix: usize, t: &Theme) -> AnyElement {
        let Some(line) = self.visible.get(ix).and_then(|&i| self.lines.get(i)) else {
            return div().into_any_element();
        };
        let lvl = line.level;
        let warnish = matches!(lvl, Some(Level::Wrn) | Some(Level::Err));
        let text_color = if self.colorize {
            match lvl {
                Some(Level::Err) => rgb(0xf87171).into(),
                Some(Level::Wrn) => rgb(0xfcd34d).into(),
                Some(Level::Dbg) => rgb(0x93c5fd).into(),
                _ => alpha(rgb(0xa6e22e).into(), 0.9),
            }
        } else {
            t.terminal_foreground
        };
        let mut highlights = vec![];
        if !self.q.is_empty() {
            let lower = line.text.to_lowercase();
            if lower.len() == line.text.len() {
                let mut from = 0;
                while let Some(pos) = lower[from..].find(&self.q) {
                    let s = from + pos;
                    highlights.push((s..s + self.q.len(), HighlightStyle { background_color: Some(alpha(t.warn, 0.35)), color: Some(t.foreground), ..Default::default() }));
                    from = s + self.q.len().max(1);
                }
            }
        }
        let text = StyledText::new(line.text.clone()).with_highlights(highlights);
        h_flex()
            .w_full()
            .px(px(12.))
            .py(px(1.))
            .gap(px(10.))
            .items_start()
            .font_family(MONO)
            .text_size(px(12.))
            .line_height(px(18.))
            .when(warnish, |d| d.bg(alpha(lvl.unwrap().color(), 0.06)).border_l_2().border_color(alpha(lvl.unwrap().color(), 0.7)))
            .when(!warnish && line.live, |d| d.border_l_2().border_color(alpha(t.success, 0.5)))
            .when(self.show_ts, |d| {
                let s = line.ts.and_then(|ts| jiff::Timestamp::from_second(ts).ok()).map(|ts| ts.to_zoned(jiff::tz::TimeZone::system()).strftime("%H:%M:%S").to_string()).unwrap_or_else(|| "--:--:--".into());
                d.child(div().flex_none().w(px(58.)).text_color(t.dim).child(s))
            })
            .child(div().flex_none().w(px(26.)).text_size(px(10.5)).font_weight(FontWeight::SEMIBOLD).text_color(lvl.map(|l| l.color()).unwrap_or(t.dim)).child(lvl.map(|l| l.tag()).unwrap_or("")))
            .child(div().flex_1().min_w_0().text_color(text_color).when(!self.wrap, |d| d.whitespace_nowrap().overflow_hidden()).child(text))
            .into_any_element()
    }

    fn panel(t: &Theme, icon: &str, title: &str, body: impl Into<SharedString>, actions: Vec<AnyElement>) -> AnyElement {
        div().size_full().flex().items_center().justify_center().child(ui::empty_state(t, icon, title.to_owned(), body, actions)).into_any_element()
    }

    fn render_viewer(&mut self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let Some(src) = self.active.clone() else {
            return Self::panel(t, "file-text", "Select a log source", "Pick a log on the left, or add a custom path.", vec![]);
        };
        let counts: Vec<usize> = Level::ALL.iter().map(|l| self.lines.iter().filter(|x| x.level == Some(*l)).count()).collect();
        let any_ts = self.lines.iter().any(|l| l.ts.is_some());
        let following = self.mode == Mode::Following;
        let gz = src.gz();
        let server_since = self.server_since(&src);

        // Header
        let path = src.subtitle();
        let header = h_flex()
            .h(px(44.))
            .px(px(14.))
            .gap(px(8.))
            .items_center()
            .border_b_1()
            .border_color(t.border)
            .child(ui::icon(src.icon, 14., t.muted))
            .child(div().text_size(px(13.5)).font_weight(FontWeight::SEMIBOLD).child(src.label.clone()))
            .child(div().min_w_0().truncate().text_size(px(11.5)).font_family(MONO).text_color(t.dim).child(path.clone()))
            .child(ui::icon_button(t, "copy-path", "copy", "Copy path", move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(path.clone()));
                overlay::ok(cx, "Path copied");
            }))
            .child(div().flex_1())
            .child(match self.mode {
                Mode::Following if self.paused => ui::pill(t, format!("Paused · {} new", self.held.len()), Tone::Warn).into_any_element(),
                Mode::Following => h_flex().gap(px(6.)).items_center().child(ui::dot(t.success, 7.)).child(div().text_size(px(11.5)).text_color(t.success).child("Live")).into_any_element(),
                _ => div().into_any_element(),
            });

        // Toolbar
        let weak = cx.entity().downgrade();
        let w1 = weak.clone();
        let lines_dd = ui::dropdown(t, "lines-dd", Some("lines"), [100usize, 200, 500, 1000, 5000].iter().map(|n| (*n, n.to_string())).collect(), &self.n_lines, move |n, _, cx| {
            let _ = w1.update(cx, |v, cx| {
                v.n_lines = n;
                v.open(cx);
            });
        });
        let w2 = weak.clone();
        let since_disabled = !server_since && !any_ts;
        let since_dd = ui::dropdown(t, "since-dd", Some("since"), SINCE.iter().map(|s| (s.0, s.1.to_string())).collect(), &self.since, move |s, _, cx| {
            let _ = w2.update(cx, |v, cx| {
                v.since = s;
                if v.active.as_ref().is_some_and(|a| v.server_since(a)) {
                    v.open(cx);
                } else {
                    v.refilter();
                    cx.notify();
                }
            });
        });
        let chips = h_flex().gap(px(4.)).children(Level::ALL.iter().enumerate().map(|(i, l)| {
            let on = self.levels.contains(l);
            let l2 = *l;
            let hover = t.hover;
            h_flex()
                .id(SharedString::from(format!("lvl-{}", l.tag())))
                .h(px(26.))
                .px(px(7.))
                .gap(px(5.))
                .items_center()
                .rounded(px(6.))
                .border_1()
                .border_color(if on { alpha(l.color(), 0.6) } else { t.subtle_border })
                .bg(if on { alpha(l.color(), 0.12) } else { t.control })
                .hover(move |s| s.bg(hover))
                .cursor_pointer()
                .on_click(cx.listener(move |v, _, _, cx| {
                    if !v.levels.remove(&l2) {
                        v.levels.insert(l2);
                    }
                    v.refilter();
                    cx.notify();
                }))
                .child(ui::dot(l.color(), 6.))
                .child(div().text_size(px(11.)).font_weight(FontWeight::SEMIBOLD).text_color(if on { t.foreground } else { t.muted }).child(l.tag()))
                .child(div().text_size(px(10.5)).font_family(MONO).text_color(t.dim).child(counts[i].to_string()))
        }));
        let follow_btn: AnyElement = if gz {
            Self::tool(t, "follow", "play", "Compressed files cannot follow.", false, true).into_any_element()
        } else if following {
            Self::tool(t, "pause", if self.paused { "play" } else { "pause" }, if self.paused { "Resume" } else { "Pause" }, self.paused, false)
                .on_click(cx.listener(|v, _, _, cx| {
                    let p = !v.paused;
                    v.set_paused(p, cx)
                }))
                .into_any_element()
        } else {
            Self::tool(t, "follow", "play", "Follow live", false, false)
                .on_click(cx.listener(|v, _, _, cx| {
                    v.user_stopped = false;
                    v.open(cx);
                }))
                .into_any_element()
        };
        let w3 = weak.clone();
        let w4 = weak.clone();
        let more: Option<AnyElement> = src.deletable().then(|| {
            let tt = t.clone();
            ui::menu(
                t,
                "log-more",
                move |open| ui::icon_trigger(&tt, "ellipsis", open).into_any_element(),
                vec![
                    ("eraser", "Truncate file…".into(), true, Rc::new(move |_: &mut Window, cx: &mut App| {
                        let _ = w3.update(cx, |v, cx| v.file_action(false, cx));
                    }) as Rc<dyn Fn(&mut Window, &mut App)>),
                    ("trash-2", "Delete file…".into(), true, Rc::new(move |_: &mut Window, cx: &mut App| {
                        let _ = w4.update(cx, |v, cx| v.file_action(true, cx));
                    })),
                ],
            )
            .into_any_element()
        });
        let toolbar = h_flex()
            .px(px(12.))
            .py(px(8.))
            .gap(px(6.))
            .items_center()
            .flex_wrap()
            .border_b_1()
            .border_color(t.border)
            .child(lines_dd)
            .child(div().when(since_disabled, |d| d.opacity(0.5)).child(since_dd))
            .child(chips)
            .child(div().w(px(200.)).child(ui::text_field(t, "log-search", &self.query)))
            .child(div().text_size(px(11.)).font_family(MONO).text_color(t.dim).child(format!("{} of {} lines", self.visible.len(), self.lines.len())))
            .child(div().flex_1())
            .child(follow_btn)
            .child(Self::tool(t, "ts", "clock", if any_ts { "Show timestamps" } else { "These lines have no time." }, self.show_ts, !any_ts).on_click(cx.listener(|v, _, _, cx| {
                v.show_ts = !v.show_ts;
                cx.notify()
            })))
            .child(Self::tool(t, "wrap", "wrap-text", "Wrap long lines", self.wrap, false).on_click(cx.listener(|v, _, _, cx| {
                v.wrap = !v.wrap;
                v.list.remeasure();
                cx.notify()
            })))
            .child(Self::tool(t, "color", "palette", "Color lines by level", self.colorize, false).on_click(cx.listener(|v, _, _, cx| {
                v.colorize = !v.colorize;
                cx.notify()
            })))
            .child(Self::tool(t, "clear", "eraser", "Clear the view (the log on the server stays)", false, false).on_click(cx.listener(|v, _, _, cx| {
                v.lines.clear();
                v.held.clear();
                v.refilter();
                cx.notify()
            })))
            .child(Self::tool(t, "reload", "refresh-cw", "Reload", false, false).on_click(cx.listener(|v, _, _, cx| {
                v.open(cx);
            })))
            .child(if self.downloading {
                div().size(px(26.)).flex().items_center().justify_center().child(ui::spinner("dl", 13., t.dim)).into_any_element()
            } else {
                Self::tool(t, "download", "download", "Download the log (last 50 MB) to Downloads", false, false).on_click(cx.listener(|v, _, _, cx| v.download(cx))).into_any_element()
            })
            .child(Self::tool(t, "expand", if self.expanded { "minimize-2" } else { "maximize-2" }, if self.expanded { "Show sources" } else { "Expand log view" }, false, false).on_click(cx.listener(|v, _, _, cx| {
                v.expanded = !v.expanded;
                cx.notify()
            })))
            .when_some(more, |d, m| d.child(m));

        // Body
        let reload = |id: &'static str| ui::button(id, "Reload").icon("refresh-cw").on_click(cx.listener(|v, _, _, cx| v.open(cx))).render(t).into_any_element();
        let body: AnyElement = match (&self.status, self.mode) {
            (_, Mode::Disconnected) => Self::panel(t, "wifi-off", "Disconnected", "The server connection dropped. Reconnect to continue.", vec![]),
            (Status::Permission, _) if self.can_sudo() => Self::panel(
                t,
                "shield",
                "Permission denied",
                "This log needs sudo. Rigs will ask for the password once and keep it in your Keychain.",
                vec![ui::primary("unlock", "Unlock with sudo").icon("lock-open").on_click(cx.listener(|v, _, _, cx| {
                    if let Some(a) = v.active.as_mut() {
                        a.readable = false;
                    }
                    v.status = Status::Loading;
                    v.snapshot_then_follow(cx);
                    cx.notify();
                })).render(t).into_any_element()],
            ),
            (Status::Permission, _) => Self::panel(t, "shield", "Permission denied", "This log needs elevated access your account doesn't have. Ask an admin, or connect with an account that has sudo.", vec![]),
            (Status::NotFound, _) => Self::panel(t, "file-text", "File not found", "The log may have been rotated or removed. Try Reload.", vec![reload("r-nf")]),
            (Status::Error(e), _) => Self::panel(t, "triangle-alert", "Rigs couldn't read this log", e.clone(), vec![reload("r-err")]),
            (Status::Loading | Status::Idle, _) if self.lines.is_empty() => v_flex()
                .p(px(14.))
                .gap(px(8.))
                .children((0..14).map(|i| ui::skeleton(t, relative([0.9, 0.7, 0.8, 0.55, 0.75][i % 5]).into(), 12.)))
                .into_any_element(),
            (Status::Ok, _) if self.lines.is_empty() && following => Self::panel(t, "scroll-text", "No output yet", "This log has no lines yet. New lines show here as they arrive.", vec![]),
            (Status::Ok, _) if self.lines.is_empty() => Self::panel(t, "file-text", "This log is empty", "There are no lines to show.", vec![reload("r-empty")]),
            _ if self.visible.is_empty() => {
                let mut acts = vec![];
                if !self.q.is_empty() {
                    let qi = self.query.clone();
                    acts.push(ui::button("clr-q", "Clear search").on_click(cx.listener(move |_, _, window, cx| qi.update(cx, |s, cx| s.set_value("", window, cx)))).render(t).into_any_element());
                }
                if !self.levels.is_empty() || (self.since != "all" && !server_since) {
                    acts.push(ui::button("clr-f", "Clear filters").on_click(cx.listener(|v, _, _, cx| {
                        v.levels.clear();
                        if !v.active.as_ref().is_some_and(|a| v.server_since(a)) {
                            v.since = "all";
                        }
                        v.refilter();
                        cx.notify();
                    })).render(t).into_any_element());
                }
                Self::panel(t, "search", if self.q.is_empty() { "No lines match the filters".to_owned() } else { format!("No lines match “{}”", self.q) }.as_str(), "", acts)
            }
            _ => {
                let this = cx.entity().downgrade();
                let tt = t.clone();
                let top: Option<AnyElement> = if self.loading_older {
                    Some(div().text_size(px(11.5)).text_color(t.dim).child("Loading older lines…").into_any_element())
                } else if let Some(n) = self.older_note.clone() {
                    Some(div().text_size(px(11.5)).text_color(t.dim).child(n).into_any_element())
                } else if self.has_more || (self.lines.len() >= self.n_lines && self.dropped == 0) {
                    Some(
                        ui::button("older", if following { format!("Stop live and load {} older lines", self.n_lines) } else { format!("Load {} older lines", self.n_lines) })
                            .icon("arrow-up")
                            .small()
                            .on_click(cx.listener(|v, _, _, cx| v.load_older(cx)))
                            .render(t)
                            .into_any_element(),
                    )
                } else {
                    None
                };
                let at_end = self.list.is_following_tail();
                v_flex()
                    .size_full()
                    .relative()
                    .when_some(top, |d, top| d.child(h_flex().py(px(6.)).justify_center().border_b_1().border_color(t.subtle_border).child(top)))
                    .when(self.dropped > 0, |d| d.child(div().px(px(12.)).py(px(4.)).text_size(px(11.)).text_color(t.dim).child(format!("{} older lines are not shown.", self.dropped))))
                    .when(self.client_cutoff().is_some(), |d| d.child(div().px(px(12.)).py(px(4.)).text_size(px(11.)).text_color(t.dim).child(format!("Looks only at the {} loaded lines. Load older to look further back.", self.lines.len()))))
                    .child(
                        list(self.list.clone(), move |ix, _, cx| match this.upgrade() {
                            Some(e) => e.read(cx).render_line(ix, &tt),
                            None => div().into_any_element(),
                        })
                        .flex_1()
                        .py(px(6.)),
                    )
                    .when(!at_end && following, |d| {
                        d.child(
                            div().absolute().bottom(px(12.)).right(px(16.)).child(
                                ui::primary("jump", "Jump to latest")
                                    .icon("arrow-down")
                                    .small()
                                    .on_click(cx.listener(|v, _, _, cx| {
                                        v.list.set_follow_mode(FollowMode::Tail);
                                        cx.notify();
                                    }))
                                    .render(t),
                            ),
                        )
                    })
                    .into_any_element()
            }
        };

        // Footer
        let footer = h_flex()
            .h(px(28.))
            .px(px(12.))
            .gap(px(8.))
            .items_center()
            .border_t_1()
            .border_color(t.border)
            .text_size(px(11.))
            .child(match self.mode {
                Mode::Following if self.paused => div().text_color(t.warn).child(format!("Stream paused · {} new lines", self.held.len())).into_any_element(),
                Mode::Following => h_flex().gap(px(6.)).items_center().child(ui::dot(t.success, 6.)).child(div().text_color(t.success).child("Streaming — following new output")).into_any_element(),
                Mode::OneTimeGz => div().text_color(t.dim).child("One-time read. Compressed files cannot follow.").into_any_element(),
                Mode::Disconnected => div().text_color(t.danger).child("Disconnected").into_any_element(),
                Mode::Stopped => h_flex()
                    .gap(px(8.))
                    .child(div().text_color(t.dim).child("Not following"))
                    .child(div().id("f-follow").text_color(t.accent).cursor_pointer().child("Follow").on_click(cx.listener(|v, _, _, cx| {
                        v.user_stopped = false;
                        v.open(cx);
                    })))
                    .into_any_element(),
            })
            .child(div().flex_1())
            .when(self.needs_sudo(&src), |d| d.child(h_flex().gap(px(4.)).items_center().child(ui::icon("shield", 11., t.warn)).child(div().text_color(t.dim).child("Read with sudo"))));

        v_flex().flex_1().min_w_0().h_full().child(header).child(toolbar).child(div().flex_1().min_h_0().child(body)).child(footer).into_any_element()
    }
}

impl Render for LogsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let viewer = self.render_viewer(&t, cx);
        h_flex().size_full().when(!self.expanded, |d| d.child(self.render_rail(&t, cx))).child(viewer)
    }
}

// ---- persistence ----

fn custom_file(ctx: &Ctx) -> std::path::PathBuf {
    crate::store::dir().join(format!("logs-{}.json", ctx.server.id))
}

fn load_custom(ctx: &Ctx) -> Vec<String> {
    std::fs::read(custom_file(ctx)).ok().and_then(|b| serde_json::from_slice::<Vec<String>>(&b).ok()).unwrap_or_default().into_iter().filter(|p| !p.is_empty()).collect()
}

fn save_custom(ctx: &Ctx, paths: &[String]) {
    let _ = std::fs::create_dir_all(crate::store::dir());
    let _ = std::fs::write(custom_file(ctx), serde_json::to_vec_pretty(paths).unwrap_or_default());
}

// ---- parsing helpers ----

fn parse_sources(out: &str) -> Vec<Source> {
    let Some(body) = out.split("!!L!!").nth(1).map(|b| b.split("!!E!!").next().unwrap_or("")) else { return vec![] };
    let mut seen = HashSet::new();
    let mut v = vec![];
    for line in body.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let f: Vec<&str> = line.split("||").collect();
        if f.len() < 7 || !seen.insert(f[3].to_owned()) {
            continue;
        }
        let (group, id, kind, path) = (f[0], f[1], f[2], f[3]);
        let kind = match kind {
            "journal" => Kind::Journal,
            "docker" => Kind::Docker,
            _ => Kind::File,
        };
        let unit = (kind == Kind::Journal && path != "journalctl").then(|| path.to_owned());
        let base = path.rsplit('/').next().unwrap_or(path).trim_end_matches(".log").to_owned();
        let fixed = match id {
            "nginx-access" => Some(("Nginx · access", "globe")),
            "nginx-error" => Some(("Nginx · error", "globe")),
            "apache-access" => Some(("Apache · access", "globe")),
            "apache-error" => Some(("Apache · error", "globe")),
            "haproxy" => Some(("HAProxy", "globe")),
            "docker" => Some(("Docker engine", "zap")),
            "mysql" => Some(("MySQL · error", "database")),
            "mariadb" => Some(("MariaDB", "database")),
            "syslog" => Some(("System log", "settings")),
            "auth" => Some(("Auth log", "shield")),
            "kernel" => Some(("Kernel log", "settings")),
            "fail2ban" => Some(("fail2ban", "shield")),
            "ufw" => Some(("UFW firewall", "shield")),
            "journal" => Some(("systemd journal", "settings")),
            _ => None,
        };
        let (label, icon) = match fixed {
            Some((l, i)) => (l.to_owned(), i),
            None => {
                let (prefix, icon) = match id {
                    "pm2" => ("PM2", "zap"),
                    "nginx-vhost" => ("Nginx", "globe"),
                    "php-fpm" => ("PHP", "file-code"),
                    "postgres" => ("PostgreSQL", "database"),
                    "redis" => ("Redis", "database"),
                    "mongodb" => ("MongoDB", "database"),
                    "caddy" => ("Caddy", "globe"),
                    "supervisor" => ("Supervisor", "zap"),
                    "gunicorn" => ("Gunicorn", "zap"),
                    "docker-container" => ("Docker", "container"),
                    "unit" => ("", "server"),
                    _ => ("", "file-text"),
                };
                let name = if id == "unit" { path.trim_end_matches(".service").to_owned() } else { base.clone() };
                (if prefix.is_empty() { name } else { format!("{prefix} · {name}") }, icon)
            }
        };
        v.push(Source {
            group: group.to_owned(),
            kind,
            path: path.to_owned(),
            unit,
            key: format!("{group}:{path}"),
            label,
            icon,
            readable: f[4] == "1",
            size: f[5].parse().unwrap_or(0.),
            mtime: f[6].parse().unwrap_or(0),
            custom: false,
        });
    }
    v
}

fn classify(out: &anyhow::Result<Output>) -> Status {
    static PERM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)permission denied|sudo:\s.*(password is required|no tty|not allowed|a terminal is required)|operation not permitted").unwrap());
    static NF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)no such file or directory|cannot open|does not exist|no such container").unwrap());
    match out {
        Err(e) => Status::Error(format!("{e:#}")),
        Ok(o) => {
            let err = o.stderr.trim();
            // docker logs prints the container's own stderr there; only treat it as an error with a failing exit.
            if PERM.is_match(err) && (o.code != 0 || o.stdout.is_empty()) {
                Status::Permission
            } else if NF.is_match(err) && (o.code != 0 || o.stdout.is_empty()) {
                Status::NotFound
            } else if o.code != 0 && !err.is_empty() && o.stdout.is_empty() {
                Status::Error(err.to_owned())
            } else {
                Status::Ok
            }
        }
    }
}

pub(super) fn strip_ansi(s: &str) -> String {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)?|\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b[()][0-9A-Z]?|\x1b[=>]|\x1b[A-Z\\]").unwrap());
    if s.contains('\x1b') { RE.replace_all(s, "").into_owned() } else { s.to_owned() }
}

pub(super) fn is_continuation(s: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\s+\S|at\s|Caused by|Traceback|\.\.\. \d+ more|\s*\^)").unwrap());
    RE.is_match(s)
}

fn word_level(w: &str) -> Option<Level> {
    match w.to_lowercase().as_str() {
        "error" | "err" | "fatal" | "crit" | "critical" | "panic" | "emerg" | "emergency" | "alert" | "severe" | "e" | "f" => Some(Level::Err),
        "warn" | "warning" | "wrn" | "w" => Some(Level::Wrn),
        "info" | "inf" | "notice" | "information" | "i" | "note" | "system" => Some(Level::Inf),
        "debug" | "dbg" | "trace" | "trc" | "verbose" | "fine" | "debug1" | "debug2" | "debug3" | "debug4" | "debug5" | "d" => Some(Level::Dbg),
        _ => None,
    }
}

pub(super) fn detect_level(s: &str) -> Option<Level> {
    static LOGFMT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)(?:^|\s)(?:level|lvl)="?(\w+)"?"#).unwrap());
    static BRACKET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[([^\[\]\n]{1,24})\]").unwrap());
    static GLOG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([IWEF])\d{4} ").unwrap());
    static PREFIX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\s*(?:(?:\d{4}[-/]\d{2}[-/]\d{2}(?:[T ]\d{2}:\d{2}:\d{2}(?:[.,]\d+)?)?(?:Z|[+-]\d{2}:?\d{2})?|\d{2}:\d{2}:\d{2}(?:[.,]\d+)?|[A-Z][a-z]{2}\s+\d{1,2} \d{2}:\d{2}:\d{2})(?:\s+(?:UTC|GMT))?\s*)?(?:\S+\s+)?(?:[|-]\s*)?(?:\[[^\]\n]*\]:?\s*)*(?:[A-Za-z_][\w.-]*\[\d+\]:\s*|\d+:\s*)?").unwrap()
    });
    static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([A-Za-z]+\d?)(?:[\s:|\[]|$)").unwrap());
    static HTTP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""(?:GET|POST|PUT|PATCH|DELETE|HEAD|OPTIONS|CONNECT|TRACE)\s[^"]*"\s+(\d{3})"#).unwrap());
    static ERRW: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(error|err|fatal|fail(ed|ure)?|critical|crit|emerg|alert|panic|exception|denied|refused|segfault)\b").unwrap());
    static WARNW: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(warn(ing)?|deprecated|notice|retry|slow)\b").unwrap());
    static JSONLVL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)"(?:level|severity|loglevel|lvl|levelname)"\s*:\s*"(\w+)""#).unwrap());
    let t = s.trim_start();
    // JSON, possibly after a syslog/journal prefix ("… app[12]: {...}").
    let json = t.find('{').map(|i| &t[i..]).filter(|j| j.trim_end().ends_with('}'));
    if let Some(j) = json {
        if let Some(c) = JSONLVL.captures(j) {
            if let Some(l) = word_level(&c[1]) {
                return Some(l);
            }
        }
    }
    if let Some(j) = json.filter(|j| j.len() == t.len()) {
        if let Ok(serde_json::Value::Object(m)) = serde_json::from_str::<serde_json::Value>(j) {
            for k in ["level", "severity", "loglevel", "lvl", "levelname"] {
                if let Some(v) = m.iter().find(|(key, _)| key.eq_ignore_ascii_case(k)).map(|(_, v)| v) {
                    return match v {
                        serde_json::Value::Number(n) => {
                            let n = n.as_f64().unwrap_or(0.);
                            Some(if n < 10. {
                                if n <= 3. { Level::Err } else if n == 4. { Level::Wrn } else if n <= 6. { Level::Inf } else { Level::Dbg }
                            } else if n >= 50. { Level::Err } else if n >= 40. { Level::Wrn } else if n >= 30. { Level::Inf } else { Level::Dbg })
                        }
                        serde_json::Value::String(w) => word_level(w),
                        _ => None,
                    };
                }
            }
            return None;
        }
    }
    if let Some(c) = LOGFMT.captures(s) {
        if let Some(l) = word_level(&c[1]) {
            return Some(l);
        }
    }
    let head = &s[..s.floor_char_boundary(80)];
    for m in BRACKET.captures_iter(head) {
        if m.get(0).is_some_and(|x| x.start() < 40) {
            if let Some(l) = word_level(m[1].trim()) {
                return Some(l);
            }
        }
    }
    if let Some(c) = GLOG.captures(s) {
        return Some(match &c[1] {
            "I" => Level::Inf,
            "W" => Level::Wrn,
            _ => Level::Err,
        });
    }
    if let Some(c) = HTTP.captures(s) {
        let code: u16 = c[1].parse().unwrap_or(0);
        return if code >= 500 { Some(Level::Err) } else if code >= 400 { Some(Level::Wrn) } else { None };
    }
    let head = &s[..s.floor_char_boundary(400)];
    let rest = PREFIX.find(head).map(|m| &head[m.end()..]).unwrap_or(head);
    if rest.starts_with("LOG:") {
        return Some(Level::Inf);
    }
    if let Some(c) = WORD.captures(rest) {
        if let Some(l) = word_level(&c[1]) {
            return Some(l);
        }
    }
    let body = &s[..s.floor_char_boundary(2000)];
    if ERRW.is_match(body) {
        Some(Level::Err)
    } else if WARNW.is_match(body) {
        Some(Level::Wrn)
    } else {
        None
    }
}

fn month(m: &str) -> Option<i8> {
    ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"].iter().position(|x| x.eq_ignore_ascii_case(m)).map(|i| i as i8 + 1)
}

/// Epoch seconds of the timestamp at the start of a log line, if any.
fn parse_ts(s: &str, tz: &jiff::tz::TimeZone) -> Option<i64> {
    static ISO: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:^|[\s\[(])(\d{4})[-/](\d{2})[-/](\d{2})[T ](\d{2}):(\d{2}):(\d{2})(?:[.,]\d{1,9})?(?:\s?(Z|UTC|GMT|[+-]\d{2}:?\d{2}))?").unwrap());
    static SYSLOG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([A-Za-z]{3})\s+(\d{1,2}) (\d{2}):(\d{2}):(\d{2})\b").unwrap());
    static CLF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[(\d{2})/([A-Za-z]{3})/(\d{4}):(\d{2}):(\d{2}):(\d{2}) ([+-]\d{4})\]").unwrap());
    let head = &s[..s.floor_char_boundary(160)];
    let mk = |y: i16, mo: i8, d: i8, h: i8, mi: i8, se: i8, off: Option<&str>| -> Option<i64> {
        let dt = jiff::civil::DateTime::new(y, mo, d, h, mi, se.min(59), 0).ok()?;
        let zone = match off {
            Some("Z") | Some("UTC") | Some("GMT") => jiff::tz::TimeZone::UTC,
            Some(o) => {
                let o = o.replace(':', "");
                let sign = if o.starts_with('-') { -1 } else { 1 };
                let hh: i32 = o.get(1..3)?.parse().ok()?;
                let mm: i32 = o.get(3..5)?.parse().ok()?;
                jiff::tz::TimeZone::fixed(jiff::tz::Offset::from_seconds(sign * (hh * 3600 + mm * 60)).ok()?)
            }
            None => tz.clone(),
        };
        dt.to_zoned(zone).ok().map(|z| z.timestamp().as_second())
    };
    if let Some(c) = CLF.captures(head) {
        return mk(c[3].parse().ok()?, month(&c[2])?, c[1].parse().ok()?, c[4].parse().ok()?, c[5].parse().ok()?, c[6].parse().ok()?, Some(&c[7]));
    }
    if let Some(c) = ISO.captures(head) {
        if c.get(0).is_some_and(|m| m.start() <= 40) {
            return mk(c[1].parse().ok()?, c[2].parse().ok()?, c[3].parse().ok()?, c[4].parse().ok()?, c[5].parse().ok()?, c[6].parse().ok()?, c.get(7).map(|m| m.as_str()));
        }
    }
    if let Some(c) = SYSLOG.captures(head) {
        let now = jiff::Zoned::now().with_time_zone(tz.clone());
        let y = now.year();
        let ts = mk(y, month(&c[1])?, c[2].parse().ok()?, c[3].parse().ok()?, c[4].parse().ok()?, c[5].parse().ok()?, None)?;
        return if ts > now.timestamp().as_second() + 86400 { mk(y - 1, month(&c[1])?, c[2].parse().ok()?, c[3].parse().ok()?, c[4].parse().ok()?, c[5].parse().ok()?, None) } else { Some(ts) };
    }
    None
}

fn short_size(n: f64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n;
    let mut i = 0;
    while v >= 1024. && i < 4 {
        v /= 1024.;
        i += 1;
    }
    if i == 0 { format!("{} B", v as u64) } else if v < 10. { format!("{v:.1} {}", units[i]) } else { format!("{v:.0} {}", units[i]) }
}

fn short_age(mtime: i64) -> String {
    let d = (crate::store::now() - mtime).max(0);
    if d < 5 {
        "now".into()
    } else if d < 60 {
        format!("{d}s")
    } else if d < 3600 {
        format!("{}m", d / 60)
    } else if d < 86400 {
        format!("{}h", d / 3600)
    } else {
        format!("{}d", d / 86400)
    }
}

#[cfg(test)]
mod tests {
    use super::{Level, detect_level, parse_sources, parse_ts};

    #[test]
    fn levels() {
        assert!(detect_level(r#"2026-12-13T20:35:50+00:00 host craftit[1]: {"level":"info","msg":"x"}"#) == Some(Level::Inf));
        assert_eq!(detect_level(r#"{"level":"error","msg":"x"}"#), Some(Level::Err));
        assert_eq!(detect_level(r#"{"level":30,"msg":"x"}"#), Some(Level::Inf));
        assert_eq!(detect_level("time=1 level=warn msg=x"), Some(Level::Wrn));
        assert_eq!(detect_level("2024-01-01 10:00:00 [ERROR] boom"), Some(Level::Err));
        assert_eq!(detect_level(r#"1.2.3.4 - - [10/Oct/2024:13:55:36 +0000] "GET /x HTTP/1.1" 502 12"#), Some(Level::Err));
        assert_eq!(detect_level(r#"1.2.3.4 - - [10/Oct/2024:13:55:36 +0000] "GET /x HTTP/1.1" 200 12"#), None);
        assert_eq!(detect_level("Dec 13 20:12:01 host sshd[123]: error: kex"), Some(Level::Err));
    }

    #[test]
    fn timestamps() {
        let utc = jiff::tz::TimeZone::UTC;
        assert_eq!(parse_ts("2024-01-02T03:04:05+0000 host x", &utc), Some(1704164645));
        assert_eq!(parse_ts(r#"1.2.3.4 - - [02/Jan/2024:03:04:05 +0000] "GET""#, &utc), Some(1704164645));
        assert!(parse_ts("Dec 13 20:12:01 host x", &utc).is_some());
    }

    #[test]
    fn sources() {
        let out = "junk\n!!L!!\nFAM||debian\nsystem||syslog||file||/var/log/syslog||0||100||5\nsystem||journal||journal||journalctl||1||0||0\nservices||unit||journal||nginx.service||1||0||0\n!!E!!";
        let s = parse_sources(out);
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].label, "System log");
        assert!(!s[0].readable);
        assert_eq!(s[2].unit.as_deref(), Some("nginx.service"));
        assert_eq!(s[2].label, "nginx");
    }
}
