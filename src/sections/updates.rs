//! OS Updates (CtrlOps "OS Updates"): the apt / dnf / yum update list with
//! security and regular updates, per-package and bulk installs that run as
//! detached jobs on the server (they survive a dropped connection), the
//! reboot-required banner with a watched reboot, automatic security updates,
//! and the OS release offer (as instructions; Rigs does not run it).
//!
//! Spec: docs/spec/monitoring.md §5.

#[path = "updates_model.rs"]
mod model;
#[path = "updates_sh.rs"]
mod sh;

use super::{Ctx, is_visible, sudo_exec};
use crate::overlay;
use crate::ssh::Output;
use crate::theme::{MONO, Theme, alpha};
use crate::ui::{self, Tone};
use crate::workspace::Section;
use base64::Engine;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::input::{InputEvent, InputState};
use gpui_base::{h_flex, v_flex};
use model::*;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

// ---- reboot watches survive the view (a reconnect rebuilds every section) ----

#[derive(Clone, Debug, PartialEq)]
enum WPhase {
    Waiting,
    Reconnecting,
    Failed(String),
}

#[derive(Clone, Debug)]
struct Watch {
    boot_id: String,
    kernel: String,
    sent_at: i64,
    deadline: i64,
    phase: WPhase,
    seen_down: bool,
    tries: u32,
    last_try: String,
    old_boot: bool,
}

static WATCHES: LazyLock<Mutex<HashMap<uuid::Uuid, Watch>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

const WINDOW_SECS: i64 = 300;

enum Probe {
    Back(String),
    OldBoot,
    LoginOnly,
    Down(String),
}

/// One fresh SSH login (not the shared master) that reads the boot id.
fn probe(server: &crate::store::Server, before: &str) -> Probe {
    use std::process::{Command, Stdio};
    let mut cmd = Command::new("ssh");
    cmd.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=6", "-o", "ControlMaster=no", "-o", "ControlPath=none", "-o", "StrictHostKeyChecking=accept-new", "-o", "LogLevel=ERROR"]);
    crate::ssh::add_target_args(&mut cmd, server);
    cmd.arg("--").arg("cat /proc/sys/kernel/random/boot_id; uname -r");
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let Ok(child) = cmd.spawn() else { return Probe::Down("ssh could not start".into()) };
    let id = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let out = match rx.recv_timeout(Duration::from_secs(15)) {
        Ok(Ok(o)) => o,
        _ => {
            unsafe { libc::kill(id as i32, libc::SIGKILL) };
            return Probe::Down("no answer".into());
        }
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.success() {
        let mut lines = stdout.lines();
        let boot = lines.next().unwrap_or("").trim().to_owned();
        let kernel = lines.next().unwrap_or("").trim().to_owned();
        if !boot.is_empty() && boot != before {
            return Probe::Back(kernel);
        }
        return Probe::OldBoot;
    }
    let e = stderr.to_lowercase();
    if e.contains("permission denied") || e.contains("too many authentication failures") || e.contains("host key") {
        return Probe::LoginOnly;
    }
    Probe::Down(stderr.lines().next().unwrap_or("no answer").trim().to_owned())
}

// ---- view state ----

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Security,
    Other,
}

enum Phase {
    Detecting,
    Unsupported(String),
    Failed { heading: String, kind: &'static str, cause: &'static str, fix: &'static str, tail: String },
    Ready,
}

#[derive(Clone, PartialEq)]
enum JobKind {
    Apply { pkgs: Vec<String>, repair: bool },
    Auto { on: bool },
}

enum JobEnd {
    Ok,
    Failed { kind: &'static str, cause: &'static str, fix: &'static str, rc: i32 },
    Lost,
}

struct Job {
    id: String,
    kind: JobKind,
    title: String,
    read_sudo: bool,
    offset: u64,
    pending: Vec<u8>,
    partial: String,
    progress: Progress,
    log: ListState,
    log_open: bool,
    started: i64,
    ended: Option<i64>,
    end: Option<JobEnd>,
    in_flight: bool,
    conn_err: Option<String>,
    foreign: bool,
}

pub struct UpdatesView {
    ctx: Ctx,
    phase: Phase,
    detect: Option<Detect>,
    mgr: Option<Mgr>,
    listing: Option<Listing>,
    auto: Option<Auto>,
    loading: Option<Instant>,
    checking: Option<Instant>,
    checked_at: Option<i64>,
    last_error: Option<String>,
    refresh_warn: Option<(Failure, Vec<String>)>,
    filter: Filter,
    filter_touched: bool,
    search: Entity<InputState>,
    toggled: HashMap<String, bool>,
    job: Option<Job>,
    launching: Option<Instant>,
    window: Option<AnyWindowHandle>,
    watch_busy: bool,
    back_notice: Option<(Tone, String)>,
    release_open: bool,
    ticks: u64,
    _tick: Task<()>,
    _subs: Vec<Subscription>,
}

fn now() -> i64 {
    crate::store::now()
}

fn last_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

fn output_text(o: &Output) -> String {
    format!("{}\n{}", o.stdout, o.stderr)
}

impl UpdatesView {
    pub fn new(ctx: Ctx, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = ui::input(window, cx, "Search packages", "");
        let subs = vec![cx.subscribe(&search, |_: &mut Self, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        })];
        let tick = crate::remote::every(cx, 1, |v: &mut Self, cx| v.tick(cx));
        let mut v = UpdatesView {
            ctx,
            phase: Phase::Detecting,
            detect: None,
            mgr: None,
            listing: None,
            auto: None,
            loading: None,
            checking: None,
            checked_at: None,
            last_error: None,
            refresh_warn: None,
            filter: Filter::All,
            filter_touched: false,
            search,
            toggled: HashMap::new(),
            job: None,
            launching: None,
            window: Some(window.window_handle()),
            watch_busy: false,
            back_notice: None,
            release_open: false,
            ticks: 0,
            _tick: tick,
            _subs: subs,
        };
        v.detect(cx);
        v
    }

    fn sudo_word(&self) -> &'static str {
        if self.ctx.server.user == "root" { "" } else { "sudo " }
    }

    fn can_sudo(&self) -> bool {
        self.detect.as_ref().is_some_and(|d| d.can_sudo())
    }

    fn job_running(&self) -> bool {
        self.job.as_ref().is_some_and(|j| j.end.is_none())
    }

    fn launching(&self) -> bool {
        self.launching.is_some_and(|t| t.elapsed() < Duration::from_secs(90))
    }

    fn loading(&self) -> bool {
        self.loading.is_some_and(|t| t.elapsed() < Duration::from_secs(320))
    }

    fn checking(&self) -> bool {
        self.checking.is_some_and(|t| t.elapsed() < Duration::from_secs(320))
    }

    fn watch(&self) -> Option<Watch> {
        WATCHES.lock().get(&self.ctx.server.id).cloned()
    }

    fn set_watch(&self, f: impl FnOnce(&mut Watch)) {
        if let Some(w) = WATCHES.lock().get_mut(&self.ctx.server.id) {
            f(w);
        }
    }

    // ---- detection and listing ----

    fn detect(&mut self, cx: &mut Context<Self>) {
        let s = self.ctx.session.clone();
        crate::remote::run(cx, move || s.exec_timeout(&sh::detect(), Duration::from_secs(30)), |v: &mut Self, out, cx| match out {
            Ok(o) => match Detect::parse(&o.stdout) {
                Some(d) => {
                    let mgr = d.manager();
                    v.mgr = mgr;
                    let name = d.name.clone();
                    let fam_name = d.name.split_whitespace().next().unwrap_or("This OS").to_owned();
                    v.detect = Some(d);
                    match mgr {
                        None => v.phase = Phase::Unsupported(if name.is_empty() { "This OS".into() } else { fam_name }),
                        Some(_) => {
                            v.list(false, cx);
                            v.find_runs(cx);
                            v.resume_watch(cx);
                        }
                    }
                }
                None => {
                    let text = output_text(&o);
                    let f = classify(&text);
                    v.phase = Phase::Failed {
                        heading: "Could not read this server's OS".into(),
                        kind: if f.kind == "other" { "detect_incomplete" } else { f.kind },
                        cause: if f.kind == "other" { "The server ended the read before it finished" } else { f.cause },
                        fix: if f.kind == "other" { "Open the Terminal and check that a command such as uname -s answers at once, then try again." } else { f.fix },
                        tail: last_lines(&text, 8),
                    };
                }
            },
            Err(e) => {
                v.phase = Phase::Failed { heading: "Could not read this server's OS".into(), kind: "connection", cause: "The server did not answer", fix: "Check the connection, then try again.", tail: format!("{e:#}") }
            }
        })
        .detach();
    }

    /// Reads the update list. `refresh` first refreshes the package lists as root.
    fn list(&mut self, refresh: bool, cx: &mut Context<Self>) {
        let Some(mgr) = self.mgr else { return };
        if self.loading() && !refresh {
            return;
        }
        self.loading = Some(Instant::now());
        if refresh {
            self.checking = Some(Instant::now());
        }
        cx.notify();
        let script = sh::list(mgr, refresh);
        let done = move |v: &mut Self, out: anyhow::Result<Output>, cx: &mut Context<Self>| v.on_list(out, refresh, cx);
        let rooted = refresh || (mgr != Mgr::Apt && self.can_sudo());
        if rooted {
            sudo_exec(cx, &self.ctx.session.clone(), script, done);
        } else {
            let s = self.ctx.session.clone();
            crate::remote::run(cx, move || s.exec_timeout(&script, Duration::from_secs(180)), done).detach();
        }
    }

    fn on_list(&mut self, out: anyhow::Result<Output>, refresh: bool, cx: &mut Context<Self>) {
        self.loading = None;
        if refresh {
            self.checking = None;
        }
        let o = match out {
            Ok(o) => o,
            Err(e) => {
                self.fail_list(format!("{e:#}"), "Could not read the update list", cx);
                return;
            }
        };
        let Some(mgr) = self.mgr else { return };
        match parse_listing(&o.stdout, mgr) {
            Some(l) if l.list_error.is_none() => {
                if refresh {
                    self.refresh_warn = None;
                    match &l.refresh {
                        Some(r) if r.failed => {
                            let text = r.tail.join("\n");
                            self.refresh_warn = Some((classify(&text), r.tail.iter().rev().take(4).rev().cloned().collect()));
                        }
                        Some(r) if r.skipped => {}
                        _ => {
                            self.checked_at = Some(now());
                            overlay::ok(cx, match l.rows.len() {
                                0 => "Package lists refreshed: the server is up to date".to_owned(),
                                1 => "Package lists refreshed: 1 update available".to_owned(),
                                n => format!("Package lists refreshed: {n} updates available"),
                            });
                        }
                    }
                }
                if !self.filter_touched {
                    self.filter = if l.rows.iter().any(|r| r.security) { Filter::Security } else { Filter::All };
                }
                let ids: std::collections::HashSet<&str> = l.rows.iter().map(|r| r.id.as_str()).collect();
                self.toggled.retain(|k, _| ids.contains(k.as_str()));
                if let Some(a) = l.auto.clone() {
                    self.auto = Some(a);
                }
                self.listing = Some(l);
                self.last_error = None;
                self.phase = Phase::Ready;
            }
            Some(l) => {
                let err = l.list_error.clone().unwrap_or_default();
                let f = classify(&format!("{err}\n{}", l.tail.join("\n")));
                if self.listing.is_some() {
                    self.last_error = Some(format!("{err}. {}", f.cause));
                    overlay::err(cx, format!("Could not read the update list: {err}"));
                } else {
                    self.phase = Phase::Failed { heading: "Could not read the update list".into(), kind: f.kind, cause: f.cause, fix: f.fix, tail: l.tail.join("\n") };
                }
            }
            None => {
                let text = output_text(&o);
                self.fail_list(text, "Could not read the update list", cx);
            }
        }
        cx.notify();
    }

    fn fail_list(&mut self, text: String, heading: &str, cx: &mut Context<Self>) {
        let f = classify(&text);
        if self.listing.is_some() {
            self.last_error = Some(format!("{}. {}", f.cause, last_lines(&text, 1)));
            overlay::err(cx, format!("{heading}: {}", last_lines(&text, 2)));
        } else {
            self.phase = Phase::Failed { heading: heading.into(), kind: f.kind, cause: f.cause, fix: f.fix, tail: last_lines(&text, 8) };
        }
    }

    fn read_auto(&mut self, attempts: u32, want: Option<bool>, cx: &mut Context<Self>) {
        let Some(mgr) = self.mgr else { return };
        let s = self.ctx.session.clone();
        crate::remote::run(cx, move || s.exec_timeout(&sh::auto_read(mgr), Duration::from_secs(20)), move |v: &mut Self, out, cx| {
            let a = out.ok().and_then(|o| parse_auto_only(&o.stdout, mgr));
            if let Some(a) = &a {
                v.auto = Some(a.clone());
            }
            let Some(want) = want else { return };
            let matched = a.as_ref().is_some_and(|a| a.on == want);
            if matched {
                overlay::ok(cx, if want { "Automatic security updates are on" } else { "Automatic security updates are off" });
            } else if attempts > 1 {
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    let _ = this.update(cx, |v, cx| v.read_auto(attempts - 1, Some(want), cx));
                })
                .detach();
            } else {
                let file = a.as_ref().map(|a| a.set_in.clone()).unwrap_or_default();
                let why = a.as_ref().and_then(|a| a.off_reason).unwrap_or("");
                overlay::toast(
                    cx,
                    Tone::Warn,
                    if !file.is_empty() && !file.starts_with("52rigs") && mgr == Mgr::Apt {
                        format!("The settings were written, but a later file overrides them: /etc/apt/apt.conf.d/{file}")
                    } else {
                        format!("The settings were written, but the server still reports something else{}", if why.is_empty() { String::new() } else { format!(" ({why})") })
                    },
                );
            }
        })
        .detach();
    }

    // ---- jobs ----

    fn new_job(&self, id: String, kind: JobKind, title: String, read_sudo: bool, started: i64, foreign: bool) -> Job {
        let mgr = self.mgr.unwrap_or(Mgr::Apt);
        let progress = match &kind {
            JobKind::Apply { repair, .. } => Progress::new(mgr, true, *repair),
            JobKind::Auto { .. } => Progress::new(mgr, false, false),
        };
        let log = ListState::new(0, ListAlignment::Top, px(400.));
        log.set_follow_mode(FollowMode::Tail);
        Job { id, kind, title, read_sudo, offset: 0, pending: vec![], partial: String::new(), progress, log, log_open: true, started, ended: None, end: None, in_flight: false, conn_err: None, foreign }
    }

    fn find_runs(&mut self, cx: &mut Context<Self>) {
        let s = self.ctx.session.clone();
        crate::remote::run(cx, move || s.exec_timeout(&sh::find_runs(), Duration::from_secs(30)), |v: &mut Self, out, cx| {
            let Ok(o) = out else { return };
            if v.job.is_some() {
                return;
            }
            for line in o.stdout.lines() {
                let Some(rest) = line.strip_prefix("JOBLIST ") else { continue };
                let m: HashMap<&str, &str> = rest.split_whitespace().filter_map(|p| p.split_once('=')).collect();
                let id = m.get("id").copied().unwrap_or("");
                if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                    continue;
                }
                let meta = m.get("meta").and_then(|b| base64::engine::general_purpose::STANDARD.decode(b).ok()).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
                let mk = kv(&meta);
                let started = m.get("started").and_then(|s| s.parse::<i64>().ok()).map(|s| s - v.ctx.info.clock_skew).unwrap_or_else(now);
                let kind = match m.get("kind").copied() {
                    Some("os-updates") => JobKind::Apply { pkgs: mk.get("pkgs").map(|p| p.split_whitespace().map(str::to_owned).collect()).unwrap_or_default(), repair: mk.get("repair").is_some_and(|r| r == "true") },
                    Some("os-updates-auto") => JobKind::Auto { on: mk.get("on").is_some_and(|r| r == "true") },
                    _ => continue,
                };
                let title = mk.get("title").cloned().unwrap_or_else(|| "Applying updates".into());
                let job = v.new_job(id.to_owned(), kind, title, false, started, true);
                v.job = Some(job);
                v.follow(cx);
                cx.notify();
                break;
            }
        })
        .detach();
    }

    fn launch(&mut self, kind: JobKind, title: String, cx: &mut Context<Self>) {
        let Some(mgr) = self.mgr else { return };
        if self.job_running() || self.launching() {
            overlay::toast(cx, Tone::Warn, "An update is already running on this server.");
            return;
        }
        let sudo = self.sudo_word();
        let (job_kind, body, meta) = match &kind {
            JobKind::Apply { pkgs, repair } => ("os-updates", sh::apply_body(mgr, pkgs, *repair, sudo), format!("title={title}\npkgs={}\nrepair={repair}", pkgs.join(" "))),
            JobKind::Auto { on } => {
                let a = self.auto.clone().unwrap_or_default();
                ("os-updates-auto", sh::auto_body(mgr, *on, a.installed, a.enable_zero, a.dnf5, a.ours, a.server_unit.as_deref(), a.systemd, sudo), format!("title={title}\non={on}"))
            }
        };
        let Some(script) = body.and_then(|b| sh::launch(job_kind, &b, &meta)) else {
            overlay::err(cx, "Rigs could not build this update for the server.");
            return;
        };
        self.launching = Some(Instant::now());
        self.back_notice = None;
        cx.notify();
        sudo_exec(cx, &self.ctx.session.clone(), script, move |v: &mut Self, out, cx| {
            v.launching = None;
            let o = match out {
                Ok(o) => o,
                Err(e) => {
                    overlay::err(cx, format!("The connection dropped before the server answered. Check again: if the update started, this page shows it. ({e:#})"));
                    return;
                }
            };
            let Some(line) = o.stdout.lines().find(|l| l.starts_with("JOB=")) else {
                let f = classify(&output_text(&o));
                overlay::err(cx, match f.kind {
                    "no_sudo" => "This login cannot use sudo on this server, so nothing was started.".to_owned(),
                    "sudo_password_wrong" | "sudo_password_needed" => "sudo did not accept the password, so nothing was started.".to_owned(),
                    _ => format!("The server could not start the update. {}", last_lines(&output_text(&o), 2)),
                });
                return;
            };
            let m: HashMap<&str, &str> = line.split_whitespace().filter_map(|p| p.split_once('=')).collect();
            let id = m.get("jobId").copied().unwrap_or("");
            let valid = id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit());
            match m.get("JOB").copied() {
                Some("started") if valid => {
                    let read_sudo = m.get("read").copied() != Some("plain");
                    v.job = Some(v.new_job(id.to_owned(), kind.clone(), title.clone(), read_sudo, now(), false));
                    v.follow(cx);
                }
                Some("running") if valid => {
                    let lock = kv(&o.stdout);
                    let held = lock.get("kind").cloned().unwrap_or_default();
                    if held == job_kind {
                        overlay::toast(cx, Tone::Warn, "An update was already running on this server; showing it.");
                        let started = lock.get("startedAt").and_then(|s| s.parse::<i64>().ok()).map(|s| s - v.ctx.info.clock_skew).unwrap_or_else(now);
                        v.job = Some(v.new_job(id.to_owned(), kind.clone(), "Update started elsewhere".into(), false, started, true));
                        v.follow(cx);
                    } else {
                        overlay::err(cx, format!("Another Rigs job is running on this server ({held}). Wait until it ends."));
                    }
                }
                _ => overlay::err(cx, format!("The server could not start the update: {}", last_lines(&output_text(&o), 2).chars().rev().take(800).collect::<String>().chars().rev().collect::<String>())),
            }
            cx.notify();
        });
    }

    fn follow(&mut self, cx: &mut Context<Self>) {
        let Some(j) = self.job.as_mut() else { return };
        if j.in_flight || j.end.is_some() {
            return;
        }
        j.in_flight = true;
        let script = sh::follow(&j.id, j.offset);
        let sudo = j.read_sudo;
        let s = self.ctx.session.clone();
        crate::remote::run(cx, move || if sudo { s.exec_sudo(&script) } else { s.exec_timeout(&script, Duration::from_secs(30)) }, |v: &mut Self, out, cx| v.on_follow(out, cx)).detach();
    }

    fn on_follow(&mut self, out: anyhow::Result<Output>, cx: &mut Context<Self>) {
        let Some(j) = self.job.as_mut() else { return };
        j.in_flight = false;
        let o = match out {
            Ok(o) => o,
            Err(_) => {
                j.conn_err = Some("Connection lost. The update keeps running on the server; Rigs follows it again when the connection is back.".into());
                return;
            }
        };
        if super::needs_sudo_password(&o) {
            j.conn_err = Some("Reading the progress needs the sudo password. The update itself keeps running.".into());
            return;
        }
        j.conn_err = None;
        let status = o.stdout.lines().find_map(|l| l.strip_prefix("FOLLOW=")).unwrap_or("").trim().to_owned();
        match status.as_str() {
            "gone" => {
                self.end_job(None, cx);
                return;
            }
            "denied" => {
                j.read_sudo = true;
                self.follow(cx);
                return;
            }
            "ok" => {}
            _ => return,
        }
        let done: Option<i32> = o.stdout.lines().find_map(|l| l.strip_prefix("DONE=")).and_then(|x| x.trim().parse().ok());
        let alive = o.stdout.lines().find_map(|l| l.strip_prefix("ALIVE=")).map(|x| x.trim().to_owned());
        let chunk = o.stdout.lines().find_map(|l| l.strip_prefix("chunk=")).unwrap_or("").trim();
        let bytes = base64::engine::general_purpose::STANDARD.decode(chunk).unwrap_or_default();
        let full = bytes.len() >= 65536;
        j.offset += bytes.len() as u64;
        j.pending.extend_from_slice(&bytes);
        let cut = match std::str::from_utf8(&j.pending) {
            Ok(_) => j.pending.len(),
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => j.pending.len(),
        };
        let text = String::from_utf8_lossy(&j.pending[..cut]).into_owned();
        j.pending.drain(..cut);
        j.partial.push_str(&text);
        let before = j.progress.lines.len();
        while let Some(i) = j.partial.find('\n') {
            let line: String = j.partial.drain(..=i).collect();
            j.progress.feed(line.trim_end_matches('\n'));
        }
        let after = j.progress.lines.len();
        if after < before {
            j.log.reset(after);
        } else if after > before {
            j.log.splice(before..before, after - before);
        }
        cx.notify();
        if full {
            self.follow(cx);
        } else if let Some(rc) = done {
            self.end_job(Some(rc), cx);
        } else if alive.as_deref() == Some("no") {
            self.end_job(Some(129), cx);
        }
    }

    fn end_job(&mut self, rc: Option<i32>, cx: &mut Context<Self>) {
        let Some(j) = self.job.as_mut() else { return };
        if !j.partial.is_empty() {
            let rest = std::mem::take(&mut j.partial);
            let before = j.progress.lines.len();
            j.progress.feed(&rest);
            let after = j.progress.lines.len();
            if after > before {
                j.log.splice(before..before, after - before);
            }
        }
        j.ended = Some(now());
        let kind = j.kind.clone();
        j.end = Some(match rc {
            None => JobEnd::Lost,
            Some(0) => JobEnd::Ok,
            Some(rc) => {
                let tail: Vec<String> = j.progress.lines.iter().rev().take(8).map(|l| l.0.clone()).collect::<Vec<_>>().into_iter().rev().collect();
                let f = if rc == 75 || j.progress.lock_busy {
                    failure("lock_busy")
                } else if rc == 129 || rc == 143 {
                    failure("interrupted")
                } else {
                    classify(&tail.join("\n"))
                };
                JobEnd::Failed { kind: f.kind, cause: f.cause, fix: f.fix, rc }
            }
        });
        for s in j.progress.steps.iter_mut() {
            if s.state == StepState::Running {
                s.state = if rc == Some(0) { StepState::Done } else { StepState::Failed };
            }
        }
        let title = j.title.clone();
        match (&kind, rc) {
            (JobKind::Apply { pkgs, .. }, Some(0)) => {
                let n = pkgs.len();
                overlay::ok(cx, if n == 1 { format!("{} updated", pkgs[0]) } else { format!("{n} updates installed") });
            }
            (JobKind::Auto { on }, Some(0)) => self.read_auto(3, Some(*on), cx),
            (_, None) => overlay::err(cx, format!("{title}: the run's folder on the server is gone. Check again to see what is installed.")),
            _ => overlay::err(cx, format!("{title} failed")),
        }
        if matches!(kind, JobKind::Apply { .. }) {
            self.list(false, cx);
        }
        cx.notify();
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        self.ticks += 1;
        let visible = is_visible(&self.ctx, Section::Updates, cx);
        if self.job_running() && (visible || self.ticks % 5 == 0) {
            self.follow(cx);
        }
        if self.watch().is_some_and(|w| w.phase == WPhase::Waiting) && self.ticks % 5 == 0 {
            self.watch_try(cx);
        }
        if visible && (self.ticks % 30 == 0 || self.job_running() || self.watch().is_some()) {
            cx.notify();
        }
    }

    // ---- confirmations ----

    fn selected(&self, r: &Row) -> bool {
        self.toggled.get(&r.id).copied().unwrap_or(r.security)
    }

    fn confirm_apply(&mut self, rows: Vec<Row>, single: bool, repair: bool, cx: &mut Context<Self>) {
        let Some(mgr) = self.mgr else { return };
        let Some(l) = &self.listing else { return };
        if rows.is_empty() {
            return;
        }
        let n = rows.len();
        let all = n == l.rows.len();
        let all_sec = rows.iter().all(|r| r.security);
        let title = if repair {
            "Repair and retry?".to_owned()
        } else if single {
            format!("Update {}?", rows[0].name)
        } else if all && !all_sec {
            format!("Apply all {n} updates?")
        } else if all_sec {
            format!("Apply {n} security update{}?", if n == 1 { "" } else { "s" })
        } else {
            format!("Apply {n} selected update{}?", if n == 1 { "" } else { "s" })
        };
        let pkgs: Vec<String> = rows.iter().map(|r| if mgr == Mgr::Apt { r.name.clone() } else { r.id.clone() }).collect();
        let names: Vec<String> = rows.iter().map(|r| r.name.clone()).collect();
        let size: u64 = rows.iter().map(|r| r.size).sum();
        let mut body = vec![];
        if repair {
            body.push("Finishes the interrupted install first (dpkg --configure -a).".to_owned());
        }
        body.push(format!(
            "{}{}, then installs {n} package{} and anything they need.",
            if mgr == Mgr::Apt { "Refreshes the package lists, downloads " } else { "Downloads " },
            if size > 0 { format!("about {}", size_str(size)) } else { "the new versions".into() },
            if n == 1 { "" } else { "s" }
        ));
        let restarts = restart_labels(&names);
        body.push(format!(
            "The server does not reboot. Services whose packages are updated restart themselves.{}",
            if restarts.is_empty() { String::new() } else { format!(" Restarts: {}.", restarts.join(", ")) }
        ));
        if rows.iter().any(|r| !r.security) && !single {
            body.push("This also installs non-security updates, which can change app behaviour. On production servers, prefer security updates only.".into());
        }
        if restarts.iter().any(|r| r.starts_with("docker")) {
            body.push("Docker restarts during this update: containers without live-restore stop for a moment.".into());
        }
        if rows.iter().any(|r| r.needs_reboot) {
            body.push("Some of these take effect only after a reboot; Rigs asks before rebooting.".into());
        }
        body.push("It runs on the server in the background, so a dropped connection does not stop it.".into());
        let preview = sh::preview(mgr, &pkgs, repair, self.sudo_word());
        let job_title = if single {
            format!("Updating {}", rows[0].name)
        } else if all_sec {
            format!("Applying {n} security update{}", if n == 1 { "" } else { "s" })
        } else {
            format!("Applying {n} update{}", if n == 1 { "" } else { "s" })
        };
        let weak = cx.entity().downgrade();
        overlay::confirm(cx, title, body.join(" "), Some(preview), if repair { "Repair and retry" } else if single { "Update" } else { "Apply updates" }, false, move |_, cx| {
            let (pkgs, job_title) = (pkgs.clone(), job_title.clone());
            let _ = weak.update(cx, |v, cx| v.launch(JobKind::Apply { pkgs, repair }, job_title, cx));
        });
    }

    fn confirm_auto(&mut self, on: bool, cx: &mut Context<Self>) {
        let Some(mgr) = self.mgr else { return };
        let Some(a) = self.auto.clone() else { return };
        if a.read_only {
            overlay::toast(cx, Tone::Warn, "Amazon Linux 2 has reached end of support; Rigs does not change yum-cron.");
            return;
        }
        if mgr == Mgr::Dnf && on && !a.systemd {
            overlay::toast(cx, Tone::Warn, "This server has no systemd; Rigs sets automatic updates through systemd timers.");
            return;
        }
        let sudo = self.sudo_word();
        let (title, mut body, detail) = match (mgr, on) {
            (Mgr::Apt, true) => (
                "Turn on automatic security updates?",
                format!(
                    "The server then installs security updates by itself every day with unattended-upgrades. Rigs {}writes /etc/apt/apt.conf.d/52rigs-auto-updates and turns on the daily apt timers. Reboots stay as the server has them ({}).",
                    if a.installed { "" } else { "installs unattended-upgrades, " },
                    if a.reboot { "reboots when needed" } else { "never reboots by itself" }
                ),
                format!("{}{sudo}tee /etc/apt/apt.conf.d/52rigs-auto-updates\n{sudo}systemctl enable --now apt-daily.timer apt-daily-upgrade.timer", if a.installed { String::new() } else { format!("{sudo}apt-get install -y unattended-upgrades\n") }),
            ),
            (Mgr::Apt, false) => (
                "Turn off automatic security updates?",
                "Rigs writes /etc/apt/apt.conf.d/52rigs-auto-updates with APT::Periodic::Unattended-Upgrade \"0\". Security updates then install only when you apply them here. To undo, turn it on again.".to_owned(),
                format!("{sudo}tee /etc/apt/apt.conf.d/52rigs-auto-updates"),
            ),
            (_, true) => (
                "Turn on automatic security updates?",
                format!("The server then installs security updates by itself every day at 03:00 server time. Rigs {}writes rigs-security-updates.service and .timer and enables the timer.", if a.installed { "" } else { "installs dnf-automatic, " }),
                format!("{sudo}systemctl enable --now rigs-security-updates.timer"),
            ),
            (_, false) => (
                "Turn off automatic security updates?",
                if a.ours { "Rigs disables its timer and removes its files.".to_owned() } else { format!("Rigs turns off {} on this server.", a.server_unit.clone().unwrap_or_default()) },
                match (&a.server_unit, a.ours) {
                    (_, true) => format!("{sudo}systemctl disable --now rigs-security-updates.timer"),
                    (Some(u), _) => format!("{sudo}systemctl disable --now {u}.timer"),
                    _ => String::new(),
                },
            ),
        };
        if let Some(m) = &a.managed_by {
            body.push_str(&format!(" This server is managed by {m}: its next run may undo this change."));
        }
        let weak = cx.entity().downgrade();
        let job_title = if on { "Turning on automatic security updates" } else { "Turning off automatic security updates" };
        overlay::confirm(cx, title, body, Some(detail), if on { "Turn on" } else { "Turn off" }, false, move |_, cx| {
            let _ = weak.update(cx, |v, cx| v.launch(JobKind::Auto { on }, job_title.into(), cx));
        });
    }

    fn cancel_scheduled_reboot(&mut self, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        overlay::confirm(cx, "Cancel the scheduled reboot?", "Runs sudo shutdown -c on the server. A reboot that updates still need shows again in the reboot banner.", None, "Cancel reboot", false, move |_, cx| {
            let _ = weak.update(cx, |v, cx| {
                sudo_exec(cx, &v.ctx.session.clone(), sh::cancel_reboot(), |v: &mut Self, out, cx| {
                    match out {
                        Ok(o) if o.ok() => overlay::ok(cx, "The scheduled reboot was cancelled"),
                        Ok(o) => overlay::err(cx, format!("Couldn't cancel: {}", last_lines(&output_text(&o), 2))),
                        Err(e) => overlay::err(cx, format!("{e:#}")),
                    }
                    v.read_auto(1, None, cx);
                });
            });
        });
    }

    // ---- reboot ----

    fn confirm_reboot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.window = Some(window.window_handle());
        let name = self.ctx.server.name.clone();
        let weak = cx.entity().downgrade();
        let body = "The SSH connection drops for about a minute. Apps on this server stop until they start again. Rigs watches for the server to come back and reconnects.";
        if self.ctx.server.kind.as_deref().is_some_and(|k| k.eq_ignore_ascii_case("production")) {
            let expect = name.trim().to_lowercase();
            overlay::prompt(window, cx, format!("Reboot {name}?"), format!("{body} This is a production server: type its name to confirm."), "Server name", "", false, "Reboot now", move |typed, _, cx| {
                if typed.trim().to_lowercase() != expect {
                    overlay::err(cx, "The name did not match. Nothing was sent.");
                    return;
                }
                let _ = weak.update(cx, |v, cx| v.reboot(cx));
            });
        } else {
            overlay::confirm(cx, format!("Reboot {name}?"), body, None, "Reboot now", true, move |_, cx| {
                let _ = weak.update(cx, |v, cx| v.reboot(cx));
            });
        }
    }

    fn reboot(&mut self, cx: &mut Context<Self>) {
        self.watch_busy = true;
        cx.notify();
        let s = self.ctx.session.clone();
        crate::remote::run(cx, move || s.exec_timeout(sh::BOOT_READ, Duration::from_secs(10)), |v: &mut Self, out, cx| {
            let m = out.as_ref().ok().map(|o| kv(&o.stdout)).unwrap_or_default();
            let boot = m.get("BOOTID").cloned().unwrap_or_default();
            let kernel = m.get("KERNEL").cloned().unwrap_or_default();
            if boot.is_empty() && kernel.is_empty() {
                v.watch_busy = false;
                overlay::err(cx, "The server could not be reached. Nothing was sent.");
                return;
            }
            sudo_exec(cx, &v.ctx.session.clone(), sh::reboot_send(), move |v: &mut Self, out, cx| {
                v.watch_busy = false;
                if let Ok(o) = &out {
                    if o.stdout.contains("VIA=none") || (!o.ok() && !o.stdout.contains("VIA=")) {
                        let errs: Vec<&str> = o.stdout.lines().filter_map(|l| l.strip_prefix("ERR=")).collect();
                        let f = classify(&output_text(o));
                        overlay::err(cx, match f.kind {
                            "no_sudo" => "This login cannot use sudo, so it cannot reboot the server.".to_owned(),
                            "sudo_password_wrong" | "sudo_password_needed" => "sudo did not accept the password. Nothing was sent.".to_owned(),
                            _ => format!("The server did not schedule the reboot (exit code {}). {}", o.code, if errs.is_empty() { last_lines(&o.stderr, 2) } else { errs.join(" ") }),
                        });
                        return;
                    }
                }
                // Sent (or the connection dropped as it was sent): watch either way.
                let t = now();
                WATCHES.lock().insert(
                    v.ctx.server.id,
                    Watch { boot_id: boot.clone(), kernel: kernel.clone(), sent_at: t, deadline: t + WINDOW_SECS, phase: WPhase::Waiting, seen_down: false, tries: 0, last_try: "reboot sent".into(), old_boot: false },
                );
                v.job = v.job.take().filter(|j| j.end.is_none());
                cx.notify();
            });
        })
        .detach();
    }

    fn watch_try(&mut self, cx: &mut Context<Self>) {
        let Some(w) = self.watch() else { return };
        if self.watch_busy || now() - w.sent_at < 8 {
            return;
        }
        if now() > w.deadline {
            let why = if w.old_boot {
                "The server answers, but it has not restarted".to_owned()
            } else {
                format!("The server has not answered for {}", ui::duration((now() - w.sent_at).max(0) as u64))
            };
            self.set_watch(|w| w.phase = WPhase::Failed(why));
            cx.notify();
            return;
        }
        self.watch_busy = true;
        let server = self.ctx.server.clone();
        let before = w.boot_id.clone();
        crate::remote::run(cx, move || probe(&server, &before), |v: &mut Self, p, cx| {
            v.watch_busy = false;
            let Some(w) = v.watch() else { return };
            if w.phase != WPhase::Waiting {
                return;
            }
            let (label, reconnect, down, old) = match &p {
                Probe::Back(k) => (format!("back, running kernel {k}"), true, false, false),
                Probe::OldBoot => ("answered from the boot before the reboot".to_owned(), false, false, true),
                Probe::LoginOnly => ("SSH answers; the login needs Rigs' credentials".to_owned(), w.seen_down, false, false),
                Probe::Down(e) => (format!("SSH port did not answer ({e})"), false, true, false),
            };
            v.set_watch(|w| {
                w.tries += 1;
                w.last_try = label;
                w.seen_down |= down;
                w.old_boot = old;
            });
            if reconnect {
                v.reconnect(cx);
            }
            cx.notify();
        })
        .detach();
    }

    /// Asks the workspace to reconnect; this view is rebuilt afterwards.
    fn reconnect(&mut self, cx: &mut Context<Self>) {
        self.set_watch(|w| w.phase = WPhase::Reconnecting);
        let ws = self.ctx.workspace.clone();
        let Some(handle) = self.window else {
            self.set_watch(|w| w.phase = WPhase::Failed("The server is back. Reconnect from the server header.".into()));
            return;
        };
        let weak = cx.entity().downgrade();
        cx.defer(move |cx| {
            let ok = handle.update(cx, |_, window, cx| ws.update(cx, |w, cx| w.connect(window, cx)).is_ok()).unwrap_or(false);
            if !ok {
                let _ = weak.update(cx, |v, cx| {
                    v.set_watch(|w| w.phase = WPhase::Failed("The server is back. Reconnect from the server header.".into()));
                    cx.notify();
                });
            }
        });
    }

    /// After a reconnect (or a manual one), finishes a pending reboot watch.
    fn resume_watch(&mut self, cx: &mut Context<Self>) {
        let Some(w) = self.watch() else { return };
        let s = self.ctx.session.clone();
        crate::remote::run(cx, move || s.exec_timeout(sh::BOOT_READ, Duration::from_secs(10)), move |v: &mut Self, out, cx| {
            let m = out.as_ref().ok().map(|o| kv(&o.stdout)).unwrap_or_default();
            let boot = m.get("BOOTID").cloned().unwrap_or_default();
            let kernel = m.get("KERNEL").cloned().unwrap_or_default();
            if boot.is_empty() {
                return;
            }
            if boot != w.boot_id {
                WATCHES.lock().remove(&v.ctx.server.id);
                let took = ui::duration((now() - w.sent_at).max(0) as u64);
                let kmsg = if kernel != w.kernel && !w.kernel.is_empty() { format!("now running kernel {kernel} (was {})", w.kernel) } else { format!("running kernel {kernel}") };
                v.back_notice = Some((Tone::Success, format!("Server is back online after {took}, {kmsg}.")));
            } else if w.phase == WPhase::Waiting && now() < w.deadline {
                return;
            } else {
                WATCHES.lock().remove(&v.ctx.server.id);
                v.back_notice = Some((Tone::Warn, "The server answers, but it has not restarted. Check the provider console, or run systemctl list-jobs in the Terminal.".into()));
            }
            cx.notify();
        })
        .detach();
    }

    // ---- rendering ----

    fn status_line(&self) -> String {
        let os = self.detect.as_ref().map(|d| d.name.clone()).unwrap_or_default();
        let mgr = self.mgr.map(|m| m.label()).unwrap_or("");
        let status = if let Some(w) = self.watch() {
            format!("Reboot sent {}", ui::ago(w.sent_at))
        } else if self.checking() {
            "Checking…".to_owned()
        } else if matches!(self.phase, Phase::Detecting) || (self.loading() && self.listing.is_none()) {
            "Reading the server…".to_owned()
        } else {
            let stamp = self.listing.as_ref().and_then(|l| l.stamp).map(|s| s - self.ctx.info.clock_skew);
            match stamp.into_iter().chain(self.checked_at).max() {
                Some(t) => format!("Last checked {}", ui::ago(t)),
                None => "Not checked yet".to_owned(),
            }
        };
        [os, mgr.to_owned(), status].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ")
    }

    fn render_job(&self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let j = self.job.as_ref().unwrap();
        let p = &j.progress;
        let elapsed = (j.ended.unwrap_or_else(now) - j.started).max(0) as u64;
        let failed = matches!(j.end, Some(JobEnd::Failed { .. }) | Some(JobEnd::Lost));
        let (pill, tone) = match &j.end {
            None => ("Running", Tone::Accent),
            Some(JobEnd::Ok) => ("Done", Tone::Success),
            Some(JobEnd::Failed { .. }) => ("Failed", Tone::Danger),
            Some(JobEnd::Lost) => ("Lost", Tone::Warn),
        };
        let pct = if matches!(j.end, Some(JobEnd::Ok)) { 100. } else { p.percent() };
        let headline = match &j.end {
            None => p.headline(),
            Some(JobEnd::Ok) => match &j.kind {
                JobKind::Apply { pkgs, .. } => format!("{} update{} installed", pkgs.len(), if pkgs.len() == 1 { "" } else { "s" }),
                JobKind::Auto { on: true } => "Automatic security updates turned on".into(),
                JobKind::Auto { on: false } => "Automatic security updates turned off".into(),
            },
            Some(JobEnd::Failed { cause, .. }) => (*cause).to_owned(),
            Some(JobEnd::Lost) => "Could not find the update run".into(),
        };
        let steps = h_flex().flex_wrap().gap(px(6.)).children(p.steps.iter().enumerate().map(|(i, s)| {
            let (icon, color): (AnyElement, Hsla) = match s.state {
                StepState::Waiting => (div().size(px(12.)).rounded_full().border_1().border_color(t.border).into_any_element(), t.dim),
                StepState::Running => (ui::spinner(SharedString::from(format!("ust-{i}")), 12., t.accent).into_any_element(), t.foreground),
                StepState::Done => (ui::icon("circle-check", 12., t.success).into_any_element(), t.muted),
                StepState::Warn => (ui::icon("triangle-alert", 12., t.warn).into_any_element(), t.muted),
                StepState::Failed => (ui::icon("circle-x", 12., t.danger).into_any_element(), t.danger),
            };
            let sub = match (s.state, s.secs) {
                (StepState::Done | StepState::Warn, Some(x)) if x > 0 => format!(" · {}", if x < 60 { format!("{x}s") } else { ui::duration(x) }),
                _ => String::new(),
            };
            h_flex()
                .gap(px(6.))
                .px(px(8.))
                .py(px(3.))
                .rounded(px(6.))
                .items_center()
                .when(s.state == StepState::Running, |d| d.bg(alpha(t.accent, 0.08)))
                .child(icon)
                .child(div().text_size(px(11.5)).text_color(color).child(format!("{}{sub}", step_label(&s.key))))
        }));
        let this = cx.entity().downgrade();
        let tt = t.clone();
        let log = list(j.log.clone(), move |ix, _, cx| {
            let Some(v) = this.upgrade() else { return div().into_any_element() };
            let v = v.read(cx);
            let Some((text, kind)) = v.job.as_ref().and_then(|j| j.progress.lines.get(ix)).cloned() else { return div().into_any_element() };
            div()
                .px(px(12.))
                .font_family(MONO)
                .text_size(px(11.5))
                .line_height(px(17.))
                .text_color(match kind {
                    LineKind::Cmd => tt.accent,
                    LineKind::Err => tt.danger,
                    LineKind::Dim => tt.dim,
                    LineKind::Note => tt.warn,
                    LineKind::Plain => tt.terminal_foreground,
                })
                .child(if text.is_empty() { " ".to_owned() } else { text })
                .into_any_element()
        })
        .flex_1()
        .py(px(8.));
        let mut actions: Vec<AnyElement> = vec![];
        actions.push(
            ui::button("job-log", if j.log_open { "Hide log" } else { "Show log" })
                .small()
                .icon("scroll-text")
                .on_click(cx.listener(|v, _, _, cx| {
                    if let Some(j) = v.job.as_mut() {
                        j.log_open = !j.log_open;
                    }
                    cx.notify();
                }))
                .render(t)
                .into_any_element(),
        );
        let all_text = p.lines.iter().map(|l| l.0.as_str()).collect::<Vec<_>>().join("\n");
        actions.push(ui::icon_button(t, "job-copy", "copy", "Copy the output", move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(all_text.clone()))).into_any_element());
        if j.end.is_some() {
            if let (Some(JobEnd::Failed { kind, .. }), JobKind::Apply { pkgs, repair }) = (&j.end, &j.kind) {
                let pk = pkgs.clone();
                let rows: Vec<Row> = self.listing.as_ref().map(|l| l.rows.iter().filter(|r| pk.contains(&r.name) || pk.contains(&r.id)).cloned().collect()).unwrap_or_default();
                if *kind == "dpkg_interrupted" && self.mgr == Some(Mgr::Apt) {
                    let rows2 = rows.clone();
                    actions.push(ui::button("job-repair", "Repair and retry").small().icon("rotate-ccw").on_click(cx.listener(move |v, _, _, cx| v.confirm_apply(rows2.clone(), false, true, cx))).render(t).into_any_element());
                }
                if !rows.is_empty() {
                    let repair = *repair;
                    actions.push(ui::button("job-retry", "Retry").small().icon("refresh-cw").on_click(cx.listener(move |v, _, _, cx| v.confirm_apply(rows.clone(), false, repair, cx))).render(t).into_any_element());
                }
            }
            if matches!(j.end, Some(JobEnd::Ok)) && p.reboot == Some(true) {
                actions.push(ui::button("job-reboot", "Reboot now…").small().icon("power").on_click(cx.listener(|v, _, window, cx| v.confirm_reboot(window, cx))).render(t).into_any_element());
            }
            actions.push(
                ui::primary("job-done", "Done")
                    .small()
                    .on_click(cx.listener(|v, _, _, cx| {
                        v.job = None;
                        cx.notify();
                    }))
                    .render(t)
                    .into_any_element(),
            );
        }
        let notice: Option<AnyElement> = match &j.end {
            Some(JobEnd::Failed { kind, fix, rc, .. }) => Some(ui::notice(t, Tone::Danger, "circle-x", format!("{fix}  (exit code {rc}, {kind})"), None).into_any_element()),
            Some(JobEnd::Lost) => Some(ui::notice(t, Tone::Warn, "triangle-alert", "The run's folder on the server is gone (runs are kept for a day after they end). Check again to see what is installed now.", None).into_any_element()),
            Some(JobEnd::Ok) if p.reboot == Some(true) => Some(
                ui::notice(t, Tone::Warn, "power", format!("Reboot needed to finish{}", if p.reboot_pkgs.is_empty() { ".".to_owned() } else { format!(": {}.", reboot_reasons(&p.reboot_pkgs)) }), None).into_any_element(),
            ),
            None if j.conn_err.is_some() => Some(ui::notice(t, Tone::Warn, "wifi-off", j.conn_err.clone().unwrap_or_default(), None).into_any_element()),
            _ => None,
        };
        let sub = format!(
            "{}{} · {}",
            if j.foreign { "Started from another window or device · " } else { "" },
            ui::duration(elapsed),
            if j.end.is_none() { "Runs on the server: you can leave this page or close Rigs." } else { "Finished on the server." }
        );
        v_flex()
            .gap(px(10.))
            .p(px(14.))
            .rounded(px(10.))
            .border_1()
            .border_color(if failed { alpha(t.danger, 0.4) } else { t.subtle_border })
            .bg(t.card)
            .child(
                h_flex()
                    .gap(px(12.))
                    .items_center()
                    .child(div().size(px(32.)).rounded(px(8.)).bg(alpha(ui::tone_color(t, tone), 0.12)).flex().items_center().justify_center().child(ui::icon("package", 15., ui::tone_color(t, tone))))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(h_flex().gap(px(8.)).items_center().child(div().text_size(px(14.)).font_weight(FontWeight::SEMIBOLD).child(j.title.clone())).child(ui::pill(t, pill, tone)))
                            .child(div().text_size(px(11.5)).text_color(t.dim).child(sub)),
                    )
                    .children(actions),
            )
            .child(steps)
            .child(
                v_flex()
                    .gap(px(6.))
                    .child(
                        h_flex()
                            .justify_between()
                            .gap(px(12.))
                            .child(div().min_w_0().truncate().text_size(px(12.5)).text_color(t.foreground).child(headline))
                            .child(div().flex_none().text_size(px(11.5)).font_family(MONO).text_color(t.dim).child(match (&p.current, &j.end) {
                                (Some(c), None) => format!("{c} · {:.0}%", pct),
                                _ => format!("{:.0}%", pct),
                            })),
                    )
                    .child(ui::meter(t, pct / 100., if failed { t.danger } else if j.end.is_some() { t.success } else { t.accent }, 0.)),
            )
            .children(notice)
            .when(j.log_open, |d| {
                d.child(
                    v_flex()
                        .h(px(260.))
                        .rounded(px(8.))
                        .border_1()
                        .border_color(t.border)
                        .bg(t.background)
                        .when(p.lines.is_empty(), |d| d.child(div().p(px(12.)).text_size(px(12.)).text_color(t.dim).child("Waiting for the first output…")))
                        .child(log),
                )
            })
            .into_any_element()
    }

    fn render_watch(&self, t: &Theme, w: &Watch, cx: &mut Context<Self>) -> AnyElement {
        let sent = jiff::Timestamp::from_second(w.sent_at).ok().map(|ts| ts.to_zoned(jiff::tz::TimeZone::system()).strftime("%H:%M").to_string()).unwrap_or_default();
        let body = match &w.phase {
            WPhase::Waiting | WPhase::Reconnecting => v_flex()
                .items_center()
                .gap(px(10.))
                .py(px(40.))
                .child(ui::spinner("reboot-spin", 26., t.accent))
                .child(div().text_size(px(15.)).font_weight(FontWeight::SEMIBOLD).child(if w.phase == WPhase::Reconnecting { "The server is back. Reconnecting…" } else { "Rebooting… waiting for the server to come back" }))
                .child(div().text_size(px(12.5)).text_color(t.muted).child("This usually takes 30–90 seconds. Rigs reconnects by itself."))
                .child(div().text_size(px(11.5)).font_family(MONO).text_color(t.dim).child(format!("{} · reboot sent at {sent} · {} · try {}: {}", self.ctx.server.name, ui::duration((now() - w.sent_at).max(0) as u64), w.tries, w.last_try)))
                .into_any_element(),
            WPhase::Failed(why) => ui::empty_state(
                t,
                "triangle-alert",
                why.clone(),
                format!(
                    "Reboot sent at {sent}, {} tries, every 5 s. Last try: {}. Check the provider console; if the server is up, run systemctl list-jobs in a terminal, and check the login on Home (Edit server).",
                    w.tries, w.last_try
                ),
                vec![
                    ui::primary("keep-waiting", "Keep waiting")
                        .on_click(cx.listener(|v, _, _, cx| {
                            v.set_watch(|w| {
                                w.phase = WPhase::Waiting;
                                w.deadline = now() + WINDOW_SECS;
                            });
                            cx.notify();
                        }))
                        .render(t)
                        .into_any_element(),
                    ui::button("reconnect-now", "Reconnect now").icon("plug-zap").on_click(cx.listener(|v, _, _, cx| v.reconnect(cx))).render(t).into_any_element(),
                    ui::button("forget-watch", "Dismiss")
                        .on_click(cx.listener(|v, _, _, cx| {
                            WATCHES.lock().remove(&v.ctx.server.id);
                            cx.notify();
                        }))
                        .render(t)
                        .into_any_element(),
                ],
            )
            .into_any_element(),
        };
        ui::panel(t).child(body).into_any_element()
    }

    fn render_auto(&self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let Some(a) = &self.auto else {
            return ui::group(t, "Automatic security updates", vec![ui::row(t, "Reading the server's settings…", None, Some(ui::skeleton(t, px(36.).into(), 20.).into_any_element())).into_any_element()], None).into_any_element();
        };
        let busy = self.job_running() || self.launching();
        let state = if a.on {
            format!("On · {}", if a.ours { "set up by Rigs".to_owned() } else if a.set_in.is_empty() { "set up on this server".to_owned() } else { format!("set up on this server ({})", a.set_in) })
        } else {
            format!("Off · {}", a.off_reason.unwrap_or("turned off"))
        };
        let mut about = vec![format!("Uses {} on this server.", a.tool)];
        if a.on {
            about.push(if a.reboot { format!("Reboots when needed{}.", if a.reboot_time.is_empty() { String::new() } else { format!(" (at {})", a.reboot_time) }) } else { "Never reboots by itself.".into() });
        }
        let id = "auto-toggle";
        let control = if a.read_only || !self.can_sudo() || busy {
            ui::toggle(t, id, a.on, |_, _, _| {}).opacity(0.5).into_any_element()
        } else {
            let on = a.on;
            ui::toggle(t, id, a.on, cx.listener(move |v, _, _, cx| v.confirm_auto(!on, cx))).into_any_element()
        };
        let mut rows = vec![ui::row(t, "Install security updates automatically", Some(format!("{state}. {}", about.join(" ")).into()), Some(control)).into_any_element()];
        let mut facts: Vec<(String, String)> = vec![];
        if let Some(l) = &a.last_run {
            let res = a.last_result.as_deref().filter(|r| *r != "success").map(|r| format!(" · failed ({r})")).unwrap_or_default();
            let inst = a.last_installed.map(|n| if n == 0 { " · nothing to install".to_owned() } else { format!(" · installed {n} package{}", if n == 1 { "" } else { "s" }) }).unwrap_or_default();
            facts.push(("Last run".into(), format!("{l}{inst}{res}")));
        }
        if let Some(n) = &a.next_run {
            facts.push(("Next run".into(), n.clone()));
        }
        if !a.tz.is_empty() {
            facts.push(("Server time zone".into(), a.tz.clone()));
        }
        if !facts.is_empty() {
            rows.push(
                v_flex()
                    .px(px(14.))
                    .py(px(10.))
                    .gap(px(5.))
                    .children(facts.into_iter().map(|(k, v)| h_flex().gap(px(12.)).text_size(px(12.)).child(div().w(px(130.)).text_color(t.muted).child(k)).child(div().flex_1().min_w_0().truncate().font_family(MONO).text_color(t.foreground).child(v))))
                    .into_any_element(),
            );
        }
        if a.on && !a.extras.is_empty() {
            rows.push(div().p(px(10.)).child(ui::notice(t, Tone::Warn, "triangle-alert", format!("This server's own settings also install: {}.", a.extras.join(", ")), None)).into_any_element());
        }
        if let Some(m) = &a.managed_by {
            rows.push(div().p(px(10.)).child(ui::notice(t, Tone::Warn, "info", format!("This server looks managed by {m}. Its next run may undo changes made here."), None)).into_any_element());
        }
        if let Some((mode, at)) = &a.scheduled {
            let local = at - self.ctx.info.clock_skew;
            let mins = (local - now()).max(0) / 60;
            rows.push(
                div()
                    .p(px(10.))
                    .child(ui::notice(
                        t,
                        Tone::Warn,
                        "clock",
                        format!("A {mode} is scheduled in {}.", if mins < 60 { format!("{mins} min") } else { format!("{} h", mins / 60) }),
                        Some(ui::button("cancel-sched", "Cancel reboot").small().on_click(cx.listener(|v, _, _, cx| v.cancel_scheduled_reboot(cx))).render(t).into_any_element()),
                    ))
                    .into_any_element(),
            );
        }
        ui::group(t, "Automatic security updates", rows, Some(if a.read_only { "Amazon Linux 2 has reached end of support, so Rigs only shows this setting." } else { "The server installs security updates by itself every day. Rigs changes only its own settings file." }))
            .into_any_element()
    }

    fn render_release(&self, t: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let d = self.detect.as_ref()?;
        let l = self.listing.as_ref()?;
        let offer = release_offer(d, self.mgr?, l)?;
        let ubuntu = d.family() == "ubuntu";
        let guide = offer.guide;
        let head = h_flex()
            .gap(px(10.))
            .items_center()
            .child(ui::icon("arrow-up", 14., t.accent))
            .child(div().flex_1().min_w_0().text_size(px(12.5)).child(format!("{} is available. Major upgrades are done by hand.", offer.to)))
            .child(ui::button("rel-guide", "Read the guide").small().icon("external-link").on_click(move |_, _, cx| cx.open_url(guide)).render(t))
            .child(
                ui::button("rel-toggle", if self.release_open { "Hide" } else { "How to upgrade" })
                    .small()
                    .on_click(cx.listener(|v, _, _, cx| {
                        v.release_open = !v.release_open;
                        cx.notify();
                    }))
                    .render(t),
            );
        let mut steps: Vec<String> = vec![];
        if let Some(s) = offer.support {
            steps.push(s.to_owned());
        }
        steps.push("1. Take a snapshot or backup of the server, and make sure you can reach its console if SSH does not come back.".into());
        steps.push("2. Install all updates here, then reboot.".into());
        if ubuntu {
            steps.push("3. In the Terminal, start tmux or screen, then run the command below and answer its questions. It takes 30–60 minutes and reboots at the end.".into());
        } else {
            steps.push("3. Follow the guide for this OS; the upgrade tool differs per distribution.".into());
        }
        steps.push("Rigs does not run this for you: a release upgrade changes every package, can stop third-party repositories, and is hard to undo.".into());
        Some(
            v_flex()
                .gap(px(8.))
                .px(px(12.))
                .py(px(9.))
                .rounded(px(8.))
                .bg(alpha(t.accent, 0.06))
                .border_1()
                .border_color(alpha(t.accent, 0.2))
                .child(head)
                .when(self.release_open, |d| {
                    d.children(steps.into_iter().map(|s| div().pl(px(24.)).text_size(px(12.)).line_height(px(17.)).text_color(t.muted).child(s)))
                        .when(ubuntu, |d| d.child(div().pl(px(24.)).child(ui::code_block(t, "rel-cmd", "sudo do-release-upgrade"))))
                        .child(
                            h_flex().pl(px(24.)).child(
                                ui::button("rel-term", "Open Terminal")
                                    .small()
                                    .icon("square-terminal")
                                    .on_click(cx.listener(|v, _, window, cx| {
                                        let _ = v.ctx.workspace.update(cx, |w, cx| w.select(Section::Terminal, window, cx));
                                    }))
                                    .render(t),
                            ),
                        )
                })
                .into_any_element(),
        )
    }

    fn check_box(t: &Theme, id: impl Into<ElementId>, state: Option<bool>, tip: &str) -> Stateful<Div> {
        let (icon, color) = match state {
            Some(true) => ("square-check", t.accent),
            None => ("square-minus", t.accent),
            Some(false) => ("square", t.dim),
        };
        let tip = SharedString::from(tip.to_owned());
        div().id(id).size(px(20.)).flex_none().flex().items_center().justify_center().cursor_pointer().child(ui::icon(icon, 14., color)).tooltip(move |_, cx| cx.new(|_| ui::Tip(tip.clone())).into())
    }

    fn render_rows(&self, t: &Theme, title: &str, rows: Vec<Row>, cx: &mut Context<Self>) -> AnyElement {
        let blocked = self.job_running() || self.launching() || !self.can_sudo();
        let selected_n = rows.iter().filter(|r| self.selected(r)).count();
        let group_state = if selected_n == 0 { Some(false) } else if selected_n == rows.len() { Some(true) } else { None };
        let ids: Vec<(String, bool)> = rows.iter().map(|r| (r.id.clone(), r.security)).collect();
        let header = h_flex()
            .px(px(12.))
            .py(px(7.))
            .gap(px(10.))
            .items_center()
            .child(Self::check_box(t, SharedString::from(format!("grp-{title}")), group_state, "Select every visible row").on_click(cx.listener(move |v, _, _, cx| {
                let on = group_state != Some(true);
                for (id, _) in &ids {
                    v.toggled.insert(id.clone(), on);
                }
                cx.notify();
            })))
            .child(div().flex_1().child(ui::th(t, "PACKAGE")))
            .child(div().w(px(300.)).child(ui::th(t, "VERSION")))
            .child(div().w(px(76.)).child(ui::th(t, "TYPE")))
            .child(div().w(px(76.)))
            .into_any_element();
        let mut out = vec![header];
        let hover = t.row_hover;
        for (i, r) in rows.iter().enumerate() {
            let sel = self.selected(r);
            let id = r.id.clone();
            let r2 = r.clone();
            let tone = match r.kind {
                "Security" => Tone::Danger,
                "Bug fix" => Tone::Warn,
                "Enhancement" => Tone::Accent,
                _ => Tone::Muted,
            };
            out.push(
                h_flex()
                    .id(SharedString::from(format!("row-{title}-{i}")))
                    .px(px(12.))
                    .py(px(7.))
                    .gap(px(10.))
                    .items_center()
                    .hover(move |s| s.bg(hover))
                    .child(Self::check_box(t, SharedString::from(format!("chk-{title}-{i}")), Some(sel), &format!("Install the update of {}", r.name)).on_click(cx.listener(move |v, _, _, cx| {
                        let cur = v.listing.as_ref().and_then(|l| l.rows.iter().find(|x| x.id == id)).map(|x| v.selected(x)).unwrap_or(false);
                        v.toggled.insert(id.clone(), !cur);
                        cx.notify();
                    })))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .items_center()
                                    .child(div().min_w_0().truncate().font_family(MONO).text_size(px(12.5)).font_weight(FontWeight::MEDIUM).child(r.name.clone()))
                                    .when(r.needs_reboot, |d| d.child(div().id(SharedString::from(format!("rb-{title}-{i}"))).child(ui::pill(t, "needs reboot", Tone::Warn)).tooltip(|_, cx| cx.new(|_| ui::Tip("This update takes effect after the server reboots.".into())).into())))
                                    .when_some(r.severity.clone(), |d, s| d.child(ui::pill(t, s, if matches!(s_rank(&r.severity), 3 | 4) { Tone::Danger } else { Tone::Muted }))),
                            )
                            .child(div().truncate().font_family(MONO).text_size(px(11.)).text_color(t.dim).child(format!("{}{}", r.source, if r.size > 0 { format!(" · {}", size_str(r.size)) } else { String::new() }))),
                    )
                    .child(
                        h_flex()
                            .w(px(300.))
                            .gap(px(6.))
                            .font_family(MONO)
                            .text_size(px(11.5))
                            .child(div().max_w(px(135.)).truncate().text_color(t.muted).child(if r.current.is_empty() { "—".to_owned() } else { r.current.clone() }))
                            .child(div().flex_none().text_color(t.dim).child("→"))
                            .child(div().max_w(px(150.)).truncate().text_color(t.foreground).child(r.next.clone())),
                    )
                    .child(div().w(px(76.)).flex().child(ui::pill(t, r.kind, tone)))
                    .child(
                        div().w(px(76.)).flex().justify_end().child(
                            ui::button(SharedString::from(format!("upd-{title}-{i}")), "Update")
                                .small()
                                .icon("download")
                                .disabled(blocked)
                                .tooltip(if blocked { if self.can_sudo() { "Updates are being installed on this server.".to_owned() } else { "This login cannot use sudo here.".to_owned() } } else { format!("Update only {}", r.name) })
                                .on_click(cx.listener(move |v, _, _, cx| v.confirm_apply(vec![r2.clone()], true, false, cx)))
                                .render(t),
                        ),
                    )
                    .into_any_element(),
            );
        }
        v_flex().gap(px(2.)).child(ui::heading(t, title.to_owned(), Some(format!("{} update{}", rows.len(), if rows.len() == 1 { "" } else { "s" }).into()))).child(ui::card(t, out)).into_any_element()
    }

    fn render_ready(&self, t: &Theme, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut out: Vec<AnyElement> = vec![];
        let Some(l) = &self.listing else { return out };
        let blocked = self.job_running() || self.launching();
        if let Some(d) = self.detect.as_ref().filter(|d| !d.can_sudo()) {
            out.push(
                ui::notice(t, Tone::Warn, "lock", format!("Your login cannot run sudo on this server, so updates cannot be installed. {}", if d.sudo == "missing" { "sudo is not installed.".to_owned() } else { d.sudo_msg.clone() }), None)
                    .into_any_element(),
            );
        }
        if l.reboot_required {
            let why = if l.reboot_reasons.is_empty() { String::new() } else { format!(" Waiting on: {}.", reboot_reasons(&l.reboot_reasons)) };
            out.push(
                ui::notice(
                    t,
                    Tone::Warn,
                    "power",
                    format!("This server needs a reboot to finish earlier updates.{why}"),
                    Some(
                        ui::button("reboot", "Reboot…")
                            .small()
                            .icon("power")
                            .disabled(blocked || self.watch_busy || !self.can_sudo())
                            .tooltip(if blocked { "Wait until the updates finish installing." } else { "Reboot the server, then reconnect" })
                            .on_click(cx.listener(|v, _, window, cx| v.confirm_reboot(window, cx)))
                            .render(t)
                            .into_any_element(),
                    ),
                )
                .into_any_element(),
            );
        }
        if let Some(r) = self.render_release(t, cx) {
            out.push(r);
        }
        if let Some(b) = l.busy.as_ref().filter(|_| !self.job_running()) {
            out.push(
                ui::notice(
                    t,
                    Tone::Warn,
                    "clock",
                    format!("Another update is running on this server ({}). Wait a minute and check again.", b.holder),
                    Some(ui::button("busy-again", "Check again").small().on_click(cx.listener(|v, _, _, cx| v.list(false, cx))).render(t).into_any_element()),
                )
                .into_any_element(),
            );
        }
        if let Some((f, tail)) = &self.refresh_warn {
            out.push(
                v_flex()
                    .gap(px(6.))
                    .child(ui::notice(t, Tone::Warn, "wifi-off", format!("Refreshing the package lists failed: {}. {} The list below uses the lists the server already had.", f.cause, f.fix), None))
                    .when(!tail.is_empty(), |d| d.child(ui::code_block(t, "refresh-tail", tail.join("\n"))))
                    .into_any_element(),
            );
        }
        if let Some(e) = &self.last_error {
            out.push(ui::notice(t, Tone::Danger, "circle-alert", format!("Last check failed: {e}"), None).into_any_element());
        }

        if l.rows.is_empty() {
            out.push(
                ui::panel(t)
                    .child(ui::empty_state(
                        t,
                        "shield-check",
                        "This server is up to date",
                        format!("{}. Check for updates refreshes the package lists first.", self.status_line().rsplit(" · ").next().unwrap_or("")),
                        vec![ui::button("empty-check", "Check for updates").icon("refresh-cw").loading(self.checking()).disabled(!self.can_sudo()).on_click(cx.listener(|v, _, _, cx| v.list(true, cx))).render(t).into_any_element()],
                    ))
                    .into_any_element(),
            );
            return out;
        }

        // Toolbar
        let q = ui::value(&self.search, cx).trim().to_lowercase();
        let n_sec = l.rows.iter().filter(|r| r.security).count();
        let n_other = l.rows.len() - n_sec;
        let labels = [(Filter::All, format!("All {}", l.rows.len())), (Filter::Security, format!("Security {n_sec}")), (Filter::Other, format!("Other {n_other}"))];
        let opts: Vec<(Filter, &str)> = labels.iter().map(|(f, s)| (*f, s.as_str())).collect();
        let weak = cx.entity().downgrade();
        let visible: Vec<Row> = l
            .rows
            .iter()
            .filter(|r| match self.filter {
                Filter::All => true,
                Filter::Security => r.security,
                Filter::Other => !r.security,
            })
            .filter(|r| q.is_empty() || r.name.to_lowercase().contains(&q))
            .cloned()
            .collect();
        out.push(
            h_flex()
                .gap(px(10.))
                .items_center()
                .child(div().w(px(240.)).child(ui::text_field(t, "upd-search", &self.search)))
                .child(ui::segmented(t, "upd-filter", &opts, &self.filter, move |f, _, cx| {
                    let _ = weak.update(cx, |v, cx| {
                        v.filter = f;
                        v.filter_touched = true;
                        cx.notify();
                    });
                }))
                .child(div().flex_1())
                .child(div().text_size(px(12.)).text_color(t.dim).child(format!("Showing {} of {}", visible.len(), l.rows.len())))
                .into_any_element(),
        );
        if visible.is_empty() {
            let (title, body, label) = if !q.is_empty() {
                (format!("No packages match “{q}”"), "The search looks at package names.", "Clear search")
            } else {
                (format!("No {} updates", if self.filter == Filter::Security { "security" } else { "other" }), "Everything in this group is installed.", "Show all")
            };
            let search = self.search.clone();
            let clear_search = !q.is_empty();
            out.push(
                ui::panel(t)
                    .child(ui::empty_state(
                        t,
                        "search",
                        title,
                        body,
                        vec![ui::button("nomatch", label)
                            .on_click(cx.listener(move |v, _, window, cx| {
                                if clear_search {
                                    search.update(cx, |s, cx| s.set_value("", window, cx));
                                } else {
                                    v.filter = Filter::All;
                                    v.filter_touched = true;
                                }
                                cx.notify();
                            }))
                            .render(t)
                            .into_any_element()],
                    ))
                    .into_any_element(),
            );
        } else {
            let sec: Vec<Row> = visible.iter().filter(|r| r.security).cloned().collect();
            let other: Vec<Row> = visible.iter().filter(|r| !r.security).cloned().collect();
            if !sec.is_empty() {
                out.push(self.render_rows(t, "Security", sec, cx));
            }
            if !other.is_empty() {
                out.push(self.render_rows(t, if n_sec > 0 { "Other updates" } else { "Updates" }, other, cx));
            }
        }
        out
    }

    fn render_bottom(&self, t: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let l = self.listing.as_ref()?;
        if l.rows.is_empty() || !matches!(self.phase, Phase::Ready) {
            return None;
        }
        let rows: Vec<Row> = l.rows.iter().filter(|r| self.selected(r)).cloned().collect();
        let n = rows.len();
        let size: u64 = rows.iter().map(|r| r.size).sum();
        let blocked = self.job_running() || self.launching() || !self.can_sudo();
        let left = if let Some(j) = self.job.as_ref().filter(|j| j.end.is_none()) {
            format!("{} · {}", j.title, j.progress.headline())
        } else if n == 0 {
            "Tick the updates to install.".to_owned()
        } else {
            format!(
                "{n} selected{}. The server does not reboot; services whose packages are updated restart themselves.",
                if size > 0 { format!(" · download about {}", size_str(size)) } else { String::new() }
            )
        };
        Some(
            h_flex()
                .flex_none()
                .px(px(24.))
                .py(px(10.))
                .gap(px(12.))
                .items_center()
                .border_t_1()
                .border_color(t.subtle_border)
                .bg(t.card)
                .child(div().flex_1().min_w_0().truncate().text_size(px(12.5)).text_color(t.muted).child(left))
                .child(
                    ui::primary("apply-selected", format!("Apply {n} selected update{}", if n == 1 { "" } else { "s" }))
                        .icon("download")
                        .loading(self.launching())
                        .disabled(n == 0 || blocked)
                        .tooltip(if n == 0 { "Tick the updates to install." } else if blocked { "Updates are being installed on this server." } else { "Install the ticked updates" })
                        .on_click(cx.listener(move |v, _, _, cx| v.confirm_apply(rows.clone(), false, false, cx)))
                        .render(t)
                        .into_any_element(),
                )
                .into_any_element(),
        )
    }
}

/// "dbus, libc6, linux-image-6.8.0-1073-aws (+10 older kernels)".
fn reboot_reasons(v: &[String]) -> String {
    let (mut kernels, other): (Vec<&String>, Vec<&String>) = v.iter().partition(|p| p.starts_with("linux-image-"));
    kernels.sort();
    let mut out: Vec<String> = other.into_iter().cloned().collect();
    if let Some(k) = kernels.last() {
        out.push(if kernels.len() > 1 { format!("{k} (+{} older kernel{})", kernels.len() - 1, if kernels.len() == 2 { "" } else { "s" }) } else { (*k).clone() });
    }
    out.join(", ")
}

fn size_str(b: u64) -> String {
    model::fmt_size(b)
}

fn s_rank(s: &Option<String>) -> u8 {
    match s.as_deref() {
        Some("critical") => 4,
        Some("important") => 3,
        Some("moderate") => 2,
        Some("low") => 1,
        _ => 0,
    }
}

impl Render for UpdatesView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let ready = matches!(self.phase, Phase::Ready);
        let busy = self.job_running() || self.launching();
        let watch = self.watch();
        let n_rows = self.listing.as_ref().map(|l| l.rows.len()).unwrap_or(0);
        let mut actions: Vec<AnyElement> = vec![];
        if let Some(a) = &self.auto {
            let (c, label) = if a.on { (t.success, "On") } else { (t.dim, "Off") };
            actions.push(
                h_flex()
                    .id("auto-chip")
                    .gap(px(6.))
                    .px(px(8.))
                    .h(px(26.))
                    .items_center()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(t.subtle_border)
                    .child(ui::icon("shield-check", 13., c))
                    .child(div().text_size(px(12.)).text_color(t.muted).child("Auto updates"))
                    .child(div().text_size(px(12.)).font_weight(FontWeight::MEDIUM).text_color(c).child(label))
                    .tooltip({
                        let tip: SharedString = if a.on { format!("{} · security updates daily", a.tool).into() } else { format!("{} · {}", a.tool, a.off_reason.unwrap_or("off")).into() };
                        move |_, cx| cx.new(|_| ui::Tip(tip.clone())).into()
                    })
                    .into_any_element(),
            );
        }
        if self.mgr.is_some() {
            actions.push(
                ui::button("check", if self.checking() { "Checking…" } else { "Check for updates" })
                    .icon("refresh-cw")
                    .loading(self.checking())
                    .disabled(busy || watch.is_some() || !self.can_sudo() || self.loading())
                    .tooltip("Refresh the package lists (sudo), then list the updates")
                    .on_click(cx.listener(|v, _, _, cx| {
                        v.back_notice = None;
                        v.list(true, cx)
                    }))
                    .render(&t)
                    .into_any_element(),
            );
        }
        if ready && n_rows > 0 {
            actions.push(
                ui::primary("upgrade-all", "Upgrade all")
                    .icon("download")
                    .disabled(busy || watch.is_some() || !self.can_sudo())
                    .on_click(cx.listener(|v, _, _, cx| {
                        let rows = v.listing.as_ref().map(|l| l.rows.clone()).unwrap_or_default();
                        v.confirm_apply(rows, false, false, cx)
                    }))
                    .render(&t)
                    .into_any_element(),
            );
        }
        let header = ui::page_header(&t, "OS Updates", Some(self.status_line().into()), actions);
        let shimmer = (self.loading() && self.listing.is_some()) || self.checking();
        let mut body = v_flex().gap(px(14.)).child(header).when(shimmer, |d| d.child(div().h(px(2.)).w_full().rounded_full().bg(alpha(t.accent, 0.5))));

        if let Some(w) = &watch {
            body = body.child(self.render_watch(&t, w, cx));
            return v_flex().size_full().child(super::page("updates").flex_1().min_h_0().child(body)).into_any_element();
        }
        if let Some((tone, msg)) = &self.back_notice {
            let tone = *tone;
            body = body.child(ui::notice(
                &t,
                tone,
                if tone == Tone::Success { "circle-check" } else { "triangle-alert" },
                msg.clone(),
                Some(ui::icon_button(&t, "back-x", "x", "Dismiss", |_, _, _| {}).on_click(cx.listener(|v, _, _, cx| {
                    v.back_notice = None;
                    cx.notify();
                })).into_any_element()),
            ));
        }
        if self.job.is_some() {
            body = body.child(self.render_job(&t, cx));
        }
        match &self.phase {
            Phase::Detecting => {
                body = body.child(v_flex().gap(px(10.)).child(ui::skeleton(&t, relative(1.).into(), 38.)).children((0..6).map(|_| ui::skeleton(&t, relative(1.).into(), 40.))));
            }
            Phase::Unsupported(name) => {
                body = body.child(ui::panel(&t).child(ui::empty_state(
                    &t,
                    "package",
                    format!("Updates for {name} are not supported yet"),
                    "Supported today: Ubuntu and Debian (apt); RHEL, Rocky Linux, AlmaLinux, Amazon Linux and Fedora (dnf / yum).",
                    vec![],
                )));
            }
            Phase::Failed { heading, kind, cause, fix, tail } => {
                body = body.child(
                    ui::panel(&t)
                        .child(ui::empty_state(
                            &t,
                            "triangle-alert",
                            heading.clone(),
                            format!("{cause}. {fix}"),
                            vec![ui::button("retry", "Try again")
                                .icon("refresh-cw")
                                .on_click(cx.listener(|v, _, _, cx| {
                                    v.phase = Phase::Detecting;
                                    v.listing = None;
                                    v.detect(cx);
                                    cx.notify();
                                }))
                                .render(&t)
                                .into_any_element()],
                        ))
                        .when(!tail.is_empty(), |d| d.child(div().px(px(14.)).pb(px(14.)).child(ui::code_block(&t, "fail-tail", format!("[{kind}]\n{tail}"))))),
                );
            }
            Phase::Ready => {
                if self.listing.is_none() {
                    body = body.child(v_flex().gap(px(10.)).children((0..6).map(|_| ui::skeleton(&t, relative(1.).into(), 40.))));
                } else {
                    body = body.children(self.render_ready(&t, cx));
                }
            }
        }
        if self.mgr.is_some() && matches!(self.phase, Phase::Ready) {
            body = body.child(self.render_auto(&t, cx));
        }
        let bottom = self.render_bottom(&t, cx);
        v_flex().size_full().child(super::page("updates").flex_1().min_h_0().child(body)).children(bottom).into_any_element()
    }
}
