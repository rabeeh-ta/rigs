//! Docker: an access gate (plain docker, docker through sudo, or no access),
//! engine detection (not installed → install job, stopped → start, running),
//! and the running dashboard: summary stats, containers with live stats and
//! bulk actions, images, volumes, networks, compose stacks, prune dialogs and
//! a container drawer (overview, logs, stats, inspect).

use super::{Ctx, is_visible, sudo_exec};
use crate::overlay;
use crate::ssh::{Output, Session};
use crate::theme::{MONO, Theme, alpha};
use crate::ui::{self, Tone};
use crate::workspace::Section;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::input::{InputEvent, InputState};
use gpui_base::{h_flex, v_flex};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[path = "docker_dialogs.rs"]
mod dialogs;
#[path = "docker_drawer.rs"]
mod drawer;
#[path = "docker_lists.rs"]
mod lists;
#[path = "docker_model.rs"]
mod model;

use dialogs::{AskSpec, CheckOpt, ask};
use drawer::{ContainerDrawer, DTab};
use model::*;
use model::Image;

const HISTORY: usize = 60;

type MenuItems = Vec<(&'static str, String, bool, Rc<dyn Fn(&mut Window, &mut App)>)>;

#[derive(Clone, PartialEq)]
enum NotInstalled {
    Install,
    NeedsRoot,
    Blocked,
}

#[derive(Clone, Copy, PartialEq)]
enum Stopped {
    Stopped,
    Starting,
    NoServiceManager,
    NoAnswer,
}

#[derive(Clone, PartialEq)]
enum Phase {
    Detecting,
    Error(String),
    Unsupported(&'static str, String),
    Locked,
    NeedsSudo,
    NotInstalled(NotInstalled),
    Stopped(Stopped),
    Running,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Tab {
    Containers,
    Images,
    Volumes,
    Networks,
    Stacks,
}

#[derive(Clone, Copy, PartialEq)]
enum Filter {
    All,
    Running,
    Stopped,
    Other,
}

struct InstallJob {
    offset: u64,
    pending: Vec<u8>,
    partial: String,
    lines: Vec<(LineTag, String)>,
    phase: u8,
    in_phase: u32,
    error: Option<String>,
    done: Option<i32>,
    started: Instant,
    polling: bool,
    misses: u32,
    canceling: bool,
}

impl InstallJob {
    fn new() -> Self {
        InstallJob { offset: 0, pending: vec![], partial: String::new(), lines: vec![], phase: 1, in_phase: 0, error: None, done: None, started: Instant::now(), polling: false, misses: 0, canceling: false }
    }

    fn ingest(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
        let cut = match std::str::from_utf8(&self.pending) {
            Ok(_) => self.pending.len(),
            Err(e) if e.error_len().is_some() => self.pending.len(),
            Err(e) => e.valid_up_to(),
        };
        let text = String::from_utf8_lossy(&self.pending[..cut]).into_owned();
        self.pending.drain(..cut);
        self.partial.push_str(&super::logs::strip_ansi(&text));
        let mut parts: Vec<String> = self.partial.split('\n').map(|s| s.trim_end_matches('\r').to_owned()).collect();
        self.partial = parts.pop().unwrap_or_default();
        static PH: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^==> \[(\d)/(\d)\]\s*(.*)$").unwrap());
        for l in parts {
            if let Some(c) = PH.captures(&l) {
                self.phase = c[1].parse().unwrap_or(self.phase);
                self.in_phase = 0;
            } else {
                self.in_phase += 1;
            }
            if let Some(e) = l.strip_prefix("==> error: ") {
                self.error = Some(e.to_owned());
            }
            self.lines.push((tag_line(&l), l));
        }
        if self.lines.len() > 3000 {
            self.lines.drain(..500);
        }
    }

    fn finished(&self) -> bool {
        self.done.is_some()
    }
}

pub struct DockerView {
    ctx: Ctx,
    phase: Phase,
    det: Detect,
    sudo: bool,
    detecting: bool,
    redetects: u32,
    inactive_hits: u32,
    job: Option<InstallJob>,
    engine_busy: Option<&'static str>,
    engine_error: Option<String>,
    // data
    loaded: bool,
    containers: Vec<Container>,
    stats: HashMap<String, Stats>,
    slim: HashMap<String, Slim>,
    hist: HashMap<String, (VecDeque<f32>, VecDeque<f32>)>,
    images: Vec<Image>,
    volumes: Vec<Volume>,
    networks: Vec<Network>,
    lists_loaded: HashSet<Tab>,
    list_error: HashMap<Tab, String>,
    df: Option<Df>,
    vol_sizes: HashMap<String, f64>,
    sizes_busy: bool,
    poll_error: Option<String>,
    fails: u32,
    fetching: bool,
    force: bool,
    force_lists: bool,
    last_ps: Option<Instant>,
    last_ok: Option<Instant>,
    last_inspect: Option<Instant>,
    last_df: Option<Instant>,
    last_list: HashMap<Tab, Instant>,
    signature: String,
    // ui
    tab: Tab,
    filter: Filter,
    query: Entity<InputState>,
    q: String,
    list_query: Entity<InputState>,
    lq: String,
    image_filter: &'static str,
    selected: HashSet<String>,
    busy: HashSet<String>,
    bulk_busy: bool,
    drawer: Option<WeakEntity<ContainerDrawer>>,
    _poll: Task<()>,
    _redetect: Option<Task<()>>,
    _install: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

/// Runs a docker script plainly or through sudo (asking for the password if needed).
fn dexec<V: 'static>(cx: &mut Context<V>, session: &Arc<Session>, sudo: bool, script: String, done: impl FnOnce(&mut V, anyhow::Result<Output>, &mut Context<V>) + 'static) {
    if sudo {
        sudo_exec(cx, session, script, done)
    } else {
        crate::remote::exec(cx, session, script, done).detach()
    }
}

/// The useful tail of a failed command's output.
fn tail_text(o: &Output) -> String {
    let e = o.stderr.trim();
    let t = if e.is_empty() { o.stdout.trim() } else { e };
    let t: String = t.lines().filter(|l| !l.starts_with("===") && !l.starts_with("rc=")).collect::<Vec<_>>().join(" ");
    let n = t.chars().count();
    if n > 400 { t.chars().skip(n - 400).collect() } else { t }
}

fn checkbox(t: &Theme, on: Option<bool>) -> Svg {
    match on {
        Some(true) => ui::icon("square-check", 14., t.accent),
        Some(false) => ui::icon("square", 14., t.dim),
        None => ui::icon("square-minus", 14., t.accent),
    }
}

fn push(h: &mut VecDeque<f32>, v: f32) {
    if h.len() >= HISTORY {
        h.pop_front();
    }
    h.push_back(v);
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn copy(cx: &mut App, text: String, what: &str) {
    cx.write_to_clipboard(ClipboardItem::new_string(text));
    overlay::toast(cx, Tone::Muted, format!("{what} copied"));
}

impl DockerView {
    pub fn new(ctx: Ctx, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let poll = crate::remote::every(cx, 1, |v: &mut Self, cx| v.tick(cx));
        let query = ui::input(window, cx, "Search containers…", "");
        let list_query = ui::input(window, cx, "Search…", "");
        let s1 = cx.subscribe(&query, |v: &mut Self, input, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                v.q = ui::value(&input, cx).trim().to_lowercase();
                cx.notify();
            }
        });
        let s2 = cx.subscribe(&list_query, |v: &mut Self, input, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                v.lq = ui::value(&input, cx).trim().to_lowercase();
                cx.notify();
            }
        });
        let sudo = false;
        let mut v = DockerView {
            ctx,
            phase: Phase::Detecting,
            det: Detect::default(),
            sudo,
            detecting: false,
            redetects: 0,
            inactive_hits: 0,
            job: None,
            engine_busy: None,
            engine_error: None,
            loaded: false,
            containers: vec![],
            stats: HashMap::new(),
            slim: HashMap::new(),
            hist: HashMap::new(),
            images: vec![],
            volumes: vec![],
            networks: vec![],
            lists_loaded: HashSet::new(),
            list_error: HashMap::new(),
            df: None,
            vol_sizes: HashMap::new(),
            sizes_busy: false,
            poll_error: None,
            fails: 0,
            fetching: false,
            force: true,
            force_lists: true,
            last_ps: None,
            last_ok: None,
            last_inspect: None,
            last_df: None,
            last_list: HashMap::new(),
            signature: String::new(),
            tab: Tab::Containers,
            filter: Filter::All,
            query,
            q: String::new(),
            list_query,
            lq: String::new(),
            image_filter: "all",
            selected: HashSet::new(),
            busy: HashSet::new(),
            bulk_busy: false,
            drawer: None,
            _poll: poll,
            _redetect: None,
            _install: None,
            _subs: vec![s1, s2],
        };
        v.detect(false, cx);
        v
    }

    // ------------------------------------------------------------ access

    fn is_root(&self) -> bool {
        self.ctx.server.user == "root"
    }

    /// The login can elevate (maybe after a password prompt).
    fn can_sudo(&self) -> bool {
        self.is_root() || matches!(self.ctx.info.sudo.as_str(), "yes" | "password") || self.ctx.session.has_sudo_password() || (self.ctx.info.sudo.is_empty() && self.det.sudo_bin)
    }

    /// sudo works without asking now.
    fn sudo_ready(&self) -> bool {
        self.is_root() || self.ctx.info.sudo == "yes" || self.ctx.session.has_sudo_password()
    }

    fn access_label(&self) -> &'static str {
        if self.is_root() {
            "root user"
        } else if self.sudo {
            if self.ctx.info.sudo == "yes" { "sudo, no password" } else { "sudo, with password" }
        } else if self.det.in_docker_group() {
            "your login (docker group)"
        } else {
            "your login"
        }
    }

    /// Runs a docker script with the current access; a plain call refused by
    /// docker.sock switches to sudo and runs again once.
    fn dk(&mut self, cx: &mut Context<Self>, script: String, done: impl FnOnce(&mut Self, anyhow::Result<Output>, &mut Context<Self>) + 'static) {
        if self.sudo {
            sudo_exec(cx, &self.ctx.session.clone(), script, done);
            return;
        }
        let again = script.clone();
        crate::remote::exec(cx, &self.ctx.session.clone(), script, move |v: &mut Self, out, cx| {
            if let Ok(o) = &out {
                if sock_denied(&format!("{}{}", o.stdout, o.stderr)) && v.can_sudo() {
                    v.sudo = true;
                    sudo_exec(cx, &v.ctx.session.clone(), again, done);
                    return;
                }
            }
            done(v, out, cx)
        })
        .detach();
    }

    // ------------------------------------------------------------ detection

    fn detect(&mut self, interactive: bool, cx: &mut Context<Self>) {
        if self.detecting {
            return;
        }
        self.detecting = true;
        if matches!(self.phase, Phase::Error(_) | Phase::NeedsSudo | Phase::Locked) {
            self.phase = Phase::Detecting;
        }
        cx.notify();
        let script = detect_script();
        let done = |v: &mut Self, out: anyhow::Result<Output>, cx: &mut Context<Self>| {
            v.detecting = false;
            v.on_detect(out, cx);
        };
        if self.sudo {
            if interactive {
                sudo_exec(cx, &self.ctx.session.clone(), script, done);
            } else {
                crate::remote::exec_sudo(cx, &self.ctx.session, script, done).detach();
            }
        } else {
            let s = self.ctx.session.clone();
            crate::remote::run(cx, move || s.exec_timeout(&script, Duration::from_secs(45)), done).detach();
        }
    }

    fn on_detect(&mut self, out: anyhow::Result<Output>, cx: &mut Context<Self>) {
        let o = match out {
            Err(e) => {
                self.phase = Phase::Error(format!("{e:#}"));
                return;
            }
            Ok(o) => o,
        };
        if self.sudo && super::needs_sudo_password(&o) {
            self.sudo = false;
            self.phase = Phase::NeedsSudo;
            return;
        }
        let d = parse_detect(&o.stdout);
        if !d.complete {
            self.phase = Phase::Error(if o.stderr.trim().is_empty() { "The detection output was incomplete.".into() } else { tail_text(&o) });
            return;
        }
        self.det = d.clone();
        let was_running = self.phase == Phase::Running;
        self.phase = if !d.kernel.is_empty() && d.kernel != "Linux" {
            Phase::Unsupported("This server is not Linux.", "Docker management works on Linux servers.".into())
        } else if d.podman {
            Phase::Unsupported("This server runs Podman.", "Podman is installed in place of Docker. Rigs manages Docker Engine only.".into())
        } else if d.rootless && !(d.unit || d.answered() || d.snap) {
            Phase::Unsupported("This server runs Docker in rootless mode.", "Rootless Docker runs per user and is not supported here yet.".into())
        } else if !d.binary {
            if d.install_running && self.job.is_none() {
                self.attach_install(cx);
            }
            if d.pkg.is_empty() {
                Phase::NotInstalled(NotInstalled::Blocked)
            } else if self.can_sudo() {
                Phase::NotInstalled(NotInstalled::Install)
            } else {
                Phase::NotInstalled(NotInstalled::NeedsRoot)
            }
        } else if d.permission_denied() {
            if self.sudo {
                Phase::Error(format!("Docker refused access even with sudo: {}", d.engine_err))
            } else if self.sudo_ready() {
                self.sudo = true;
                self.detect(false, cx);
                return;
            } else if self.can_sudo() {
                Phase::NeedsSudo
            } else {
                Phase::Locked
            }
        } else if d.timed_out() {
            Phase::Error("docker version did not answer in 10 s. The engine may be overloaded or hung.".into())
        } else if !d.answered() {
            let starting = matches!(d.state.as_str(), "activating" | "reloading" | "active");
            if starting && self.redetects < 30 {
                self.redetects += 1;
                self._redetect = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(Duration::from_secs(2)).await;
                    let _ = this.update(cx, |v, cx| v.detect(false, cx));
                }));
                Phase::Stopped(Stopped::Starting)
            } else if starting {
                Phase::Stopped(Stopped::NoAnswer)
            } else if d.state == "unknown" && d.init == "none" && !d.snap {
                Phase::Stopped(Stopped::NoServiceManager)
            } else {
                Phase::Stopped(Stopped::Stopped)
            }
        } else {
            self.redetects = 0;
            Phase::Running
        };
        if self.phase == Phase::Running && !was_running {
            self.force = true;
            self.force_lists = true;
            self.inactive_hits = 0;
            self.tick(cx);
        }
        if self.phase != Phase::Running {
            self.loaded = false;
        }
        cx.notify();
    }

    fn continue_with_sudo(&mut self, cx: &mut Context<Self>) {
        self.sudo = true;
        self.detect(true, cx);
    }

    // ------------------------------------------------------------ polling

    fn drawer_open(&self) -> bool {
        self.drawer.as_ref().is_some_and(|d| d.upgrade().is_some())
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        if self.phase != Phase::Running || self.fetching || !is_visible(&self.ctx, Section::Docker, cx) {
            return;
        }
        let now = Instant::now();
        let base = if self.sudo { 10 } else { 5 };
        let interval = if self.fails == 0 { base } else { (base << self.fails.min(3)).min(40) };
        let due = |t: Option<Instant>, secs: u64| t.is_none_or(|t| now.duration_since(t).as_secs() >= secs);
        if !self.force && !due(self.last_ps, interval) {
            return;
        }
        let list_due = |tab: Tab| self.tab == tab && (self.force_lists || due(self.last_list.get(&tab).copied(), 30));
        let want = Want {
            // The first read skips `docker stats` (it takes ~2 s) so the list
            // shows at once; stats follow on the very next tick.
            stats: self.loaded && (self.tab == Tab::Containers || self.drawer_open()),
            inspect: due(self.last_inspect, 30) || self.force,
            df: due(self.last_df, 60) || self.force,
            images: list_due(Tab::Images),
            volumes: list_due(Tab::Volumes),
            networks: list_due(Tab::Networks),
        };
        self.fetch(want, cx);
    }

    fn refresh_now(&mut self, cx: &mut Context<Self>) {
        self.force = true;
        self.force_lists = true;
        self.tick(cx);
    }

    fn fetch(&mut self, want: Want, cx: &mut Context<Self>) {
        self.fetching = true;
        self.force = false;
        if want.images || want.volumes || want.networks {
            self.force_lists = false;
        }
        self.last_ps = Some(Instant::now());
        let script = poll_script(want);
        let s = self.ctx.session.clone();
        let sudo = self.sudo;
        let done = move |v: &mut Self, out: anyhow::Result<Output>, cx: &mut Context<Self>| {
            v.fetching = false;
            v.on_poll(want, out, cx);
        };
        if sudo {
            crate::remote::exec_sudo(cx, &s, script, done).detach();
        } else {
            crate::remote::run(cx, move || s.exec_timeout(&script, Duration::from_secs(40)), done).detach();
        }
    }

    fn on_poll(&mut self, want: Want, out: anyhow::Result<Output>, cx: &mut Context<Self>) {
        let o = match out {
            Err(e) => {
                self.fails += 1;
                self.poll_error = Some(format!("{e:#}"));
                return;
            }
            Ok(o) => o,
        };
        if self.sudo && super::needs_sudo_password(&o) {
            self.sudo = false;
            self.phase = Phase::NeedsSudo;
            return;
        }
        let sec = crate::remote::sections(&o.stdout);
        if !sec.contains_key("END") {
            self.fails += 1;
            self.poll_error = Some(if o.stderr.trim().is_empty() { "The server sent an incomplete answer.".into() } else { tail_text(&o) });
            return;
        }
        if sec.get("ENGINE").is_some_and(|e| e.trim() != "active") {
            self.inactive_hits += 1;
            if self.inactive_hits >= 2 {
                self.inactive_hits = 0;
                self.detect(false, cx);
            }
            return;
        }
        self.inactive_hits = 0;
        let get = |k: &str| data_rc(sec.get(k).map(|x| x.as_str()).unwrap_or(""));
        let now = Instant::now();
        let (ps, rc) = get("PS");
        if rc != Some(0) {
            let text = ps.join(" ");
            if !self.sudo && sock_denied(&text) {
                if self.sudo_ready() {
                    self.sudo = true;
                    self.force = true;
                } else if self.can_sudo() {
                    self.phase = Phase::NeedsSudo;
                } else {
                    self.phase = Phase::Locked;
                }
                return;
            }
            if daemon_down(&text) {
                self.detect(false, cx);
                return;
            }
            self.fails += 1;
            self.poll_error = Some(if text.is_empty() { "Could not read the containers.".into() } else { text });
            return;
        }
        self.containers = parse_ps(&ps);
        if !self.loaded {
            // First list in: fetch the stats right away instead of waiting a tick.
            self.force = true;
            let weak = cx.entity().downgrade();
            cx.defer(move |cx| {
                let _ = weak.update(cx, |v, cx| v.tick(cx));
            });
        }
        self.loaded = true;
        self.fails = 0;
        self.poll_error = None;
        self.last_ok = Some(now);
        let ids: HashSet<String> = self.containers.iter().map(|c| c.id.clone()).collect();
        self.selected.retain(|id| ids.contains(id));
        self.hist.retain(|id, _| ids.contains(id));
        let mut sig: Vec<String> = self.containers.iter().map(|c| format!("{}:{}", c.id, c.state)).collect();
        sig.sort();
        let sig = sig.join(",");
        if sig != self.signature && !self.signature.is_empty() {
            // Re-read the details soon after the list changes.
            self.last_inspect = self.last_inspect.map(|t| t.checked_sub(Duration::from_secs(25)).unwrap_or(t));
        }
        self.signature = sig;
        if want.stats {
            let (lines, _) = get("STATS");
            let stats = parse_stats(&lines);
            if !stats.is_empty() || self.containers.iter().all(|c| c.state != "running") {
                for c in &self.containers {
                    if let Some(st) = stats.get(&c.short()) {
                        let h = self.hist.entry(c.id.clone()).or_default();
                        push(&mut h.0, st.cpu);
                        push(&mut h.1, st.mem as f32);
                    }
                }
                self.stats = stats;
            }
        }
        if want.inspect {
            let (lines, _) = get("INSPECT");
            self.slim = parse_inspect(&lines);
            self.last_inspect = Some(now);
        }
        if want.df {
            let (lines, rc) = get("DF");
            if rc == Some(0) {
                if let Some(df) = parse_df(&lines) {
                    self.df = Some(df);
                }
                self.last_df = Some(now);
            }
        }
        let list = |tab: Tab, key: &str, v: &mut Self| -> Option<Vec<String>> {
            let (lines, rc) = get(key);
            v.last_list.insert(tab, now);
            if rc == Some(0) {
                v.lists_loaded.insert(tab);
                v.list_error.remove(&tab);
                Some(lines)
            } else {
                v.list_error.insert(tab, if lines.is_empty() { "The server returned no list.".into() } else { lines.join(" ") });
                None
            }
        };
        if want.images {
            if let Some(l) = list(Tab::Images, "IMAGES", self) {
                self.images = parse_images(&l);
            }
        }
        if want.volumes {
            if let Some(l) = list(Tab::Volumes, "VOLUMES", self) {
                self.volumes = parse_volumes(&l);
            }
        }
        if want.networks {
            if let Some(l) = list(Tab::Networks, "NETWORKS", self) {
                let (ins, _) = get("NETINSPECT");
                self.networks = parse_networks(&l, &ins);
            }
        }
        self.push_drawer(cx);
    }

    fn push_drawer(&mut self, cx: &mut Context<Self>) {
        let Some(d) = self.drawer.as_ref().and_then(|d| d.upgrade()) else {
            self.drawer = None;
            return;
        };
        let id = d.read(cx).id.clone();
        let c = self.containers.iter().find(|c| c.id == id).cloned();
        let st = c.as_ref().and_then(|c| self.stats.get(&c.short()).cloned());
        let slim = c.as_ref().and_then(|c| self.slim.get(&c.name).cloned());
        let hist = self.hist.get(&id).map(|h| (h.0.iter().copied().collect(), h.1.iter().copied().collect())).unwrap_or_default();
        let sudo = self.sudo;
        d.update(cx, |d, cx| d.refresh(c, st, slim, hist, sudo, cx));
    }

    fn open_drawer(&mut self, id: String, tab: DTab, window: &mut Window, cx: &mut Context<Self>) {
        let parent = cx.entity().downgrade();
        let ctx = self.ctx.clone();
        let sudo = self.sudo;
        let d = cx.new(|cx| ContainerDrawer::new(ctx, parent, id, tab, sudo, window, cx));
        self.drawer = Some(d.downgrade());
        self.push_drawer(cx);
        overlay::open_modal(cx, d.into());
        self.force = true;
    }

    // ------------------------------------------------------------ container actions

    fn names(&self, ids: &[String]) -> HashMap<String, String> {
        ids.iter().map(|id| (id.clone(), self.containers.iter().find(|c| &c.id == id).map(|c| c.name.clone()).unwrap_or_else(|| id.chars().take(12).collect()))).collect()
    }

    fn act(&mut self, verb: Verb, ids: Vec<String>, volumes: Vec<String>, cx: &mut Context<Self>) {
        let targets: Vec<Target> = ids.iter().map(|id| Target { id: id.clone(), live: self.containers.iter().find(|c| &c.id == id).is_some_and(|c| c.live()) }).collect();
        if targets.is_empty() {
            return;
        }
        let names = self.names(&ids);
        for id in &ids {
            self.busy.insert(id.clone());
        }
        let bulk = ids.len() > 1;
        if bulk {
            self.bulk_busy = true;
        }
        cx.notify();
        let script = container_action_script(verb, &targets, &volumes);
        self.dk(cx, script, move |v, out, cx| {
            for id in &ids {
                v.busy.remove(id);
            }
            v.bulk_busy = false;
            v.force = true;
            v.force_lists = true;
            let o = match out {
                Ok(o) => o,
                Err(e) => {
                    overlay::err(cx, format!("{e:#}"));
                    return;
                }
            };
            let r = parse_action(&o.stdout);
            if r.results.is_empty() {
                let who = if bulk { plural(ids.len(), "container", "containers") } else { names.values().next().cloned().unwrap_or_default() };
                overlay::err(cx, format!("Could not {} {who}: {}", verb.word(), tail_text(&o)));
                return;
            }
            let mut ok = 0;
            let mut failed: Vec<(String, String)> = vec![];
            for (id, rc, text) in &r.results {
                let name = names.get(id).cloned().unwrap_or_else(|| id.chars().take(12).collect());
                if *rc == 0 || verb.already(text) {
                    ok += 1;
                } else {
                    failed.push((name, text.clone()));
                }
            }
            for (id, st) in &r.states {
                let name = names.get(id).cloned().unwrap_or_default();
                let p: Vec<&str> = st.split('|').collect();
                let last = r.logs.get(id).and_then(|l| l.iter().rev().find(|x| !x.trim().is_empty())).map(|x| format!(" Last log line: {}", x.trim())).unwrap_or_default();
                match p.first().copied().unwrap_or("") {
                    "exited" | "dead" | "created" | "removing" => {
                        overlay::err(cx, format!("{name} started, then stopped at once. Exit code {}.{last}", p.get(1).unwrap_or(&"?")));
                        ok -= 1;
                    }
                    "restarting" => {
                        overlay::toast(cx, Tone::Warn, format!("{name} started, and Docker restarts it again and again ({} restarts).{last}", p.get(2).unwrap_or(&"?")));
                        ok -= 1;
                    }
                    _ => {}
                }
            }
            let total = r.results.len();
            if !bulk {
                if let Some((name, text)) = failed.first() {
                    overlay::err(cx, format!("Could not {} {name}: {text}", verb.word()));
                } else if ok == 1 {
                    overlay::ok(cx, format!("{} {}", names.values().next().cloned().unwrap_or_default(), verb.past()));
                }
            } else if failed.is_empty() && ok == total {
                overlay::ok(cx, format!("{} {}", plural(total, "container", "containers"), verb.past()));
            } else if !failed.is_empty() {
                overlay::err(cx, format!("{ok} of {total} containers {}. {} failed: {}", verb.past(), failed.len(), failed.iter().map(|(n, t)| format!("{n} ({t})")).collect::<Vec<_>>().join("; ")));
            }
            for (vol, res) in &r.volumes {
                let (k, rest) = res.split_once(' ').unwrap_or((res.as_str(), ""));
                match k {
                    "ok" | "gone" => overlay::toast(cx, Tone::Muted, format!("Volume {vol} deleted")),
                    "inuse" => overlay::toast(cx, Tone::Warn, format!("Volume {vol} kept: {} uses it.", rest.trim())),
                    _ => overlay::err(cx, format!("Could not delete volume {vol}: {}", rest.trim())),
                }
            }
            if !r.complete {
                overlay::toast(cx, Tone::Warn, "The action still runs on the server. The list shows the result when it ends.");
            }
        });
    }

    fn confirm_act(&mut self, verb: Verb, ids: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        let server = self.ctx.server.name.clone();
        let names = self.names(&ids);
        let n = ids.len();
        let weak = cx.entity().downgrade();
        let one = names.values().next().cloned().unwrap_or_default();
        let cs: Vec<Container> = self.containers.iter().filter(|c| ids.contains(&c.id)).cloned().collect();
        match verb {
            Verb::Start => self.act(verb, ids, vec![], cx),
            Verb::Stop | Verb::Restart => {
                let (title, body, label) = if verb == Verb::Stop {
                    (if n == 1 { format!("Stop {one}?") } else { format!("Stop {n} containers?") }, format!("Docker sends SIGTERM and waits for the stop timeout, then SIGKILL. Anything these containers serve on {server} goes offline until you start them again."), "Stop")
                } else {
                    (if n == 1 { format!("Restart {one}?") } else { format!("Restart {n} containers?") }, "Docker stops and starts the container. It is offline for a few seconds.".to_owned(), "Restart")
                };
                let detail = (n > 1).then(|| names.values().cloned().collect::<Vec<_>>().join(", "));
                overlay::confirm(cx, title, body, detail, label, verb == Verb::Stop, move |_, cx| {
                    let ids = ids.clone();
                    let _ = weak.update(cx, |v, cx| v.act(verb, ids, vec![], cx));
                });
            }
            Verb::Remove => {
                let running = cs.iter().filter(|c| c.live()).count();
                let mut vols: Vec<String> = cs.iter().flat_map(|c| c.named_volumes()).collect();
                vols.sort();
                vols.dedup();
                let mut lines = vec![];
                if n == 1 {
                    lines.push(format!("Rigs removes this container from {server}. You lose the data inside the container that is not in a volume."));
                    if running > 0 {
                        lines.push("This container runs. Rigs stops it first.".into());
                    }
                    if let Some(p) = cs.first().map(|c| c.project.clone()).filter(|p| !p.is_empty()) {
                        lines.push(format!("This container is part of the stack {p}. Docker Compose makes it again at the next deploy."));
                    }
                } else {
                    lines.push(format!("Rigs removes these containers from {server}."));
                    if running > 0 {
                        lines.push(format!("{running} of these containers run. Rigs stops them first."));
                    }
                }
                let spec = AskSpec {
                    title: if n == 1 { format!("Delete {one}?") } else { format!("Delete {n} containers?") },
                    lines,
                    detail: (n > 1).then(|| names.values().cloned().collect::<Vec<_>>().join(", ")),
                    check: (!vols.is_empty()).then(|| CheckOpt { label: "Also delete its named volumes".into(), items: vols.clone(), warn: "Docker deletes the data in these volumes. Volumes another container uses are kept.".into() }),
                    typed: (n > 1).then(|| format!("delete {n}")),
                    confirm: if running > 0 && n == 1 { "Stop and delete".into() } else { "Delete".into() },
                    danger: true,
                };
                ask(window, cx, spec, move |with_vols, _, cx| {
                    let (ids, vols) = (ids.clone(), if with_vols { vols.clone() } else { vec![] });
                    let _ = weak.update(cx, |v, cx| v.act(Verb::Remove, ids, vols, cx));
                });
            }
        }
    }

    // ------------------------------------------------------------ stacks

    fn stack_act(&mut self, project: String, what: &'static str, with_volumes: bool, cx: &mut Context<Self>) {
        if !valid_project(&project) {
            overlay::err(cx, format!("Rigs cannot run compose on the project name {project}."));
            return;
        }
        let Some(st) = stacks(&self.containers).into_iter().find(|s| s.project == project) else { return };
        let script = match what {
            "up" => stack_up_script(&st),
            "stop" => stack_script(&project, "stop", false, false),
            "restart" => stack_script(&project, "restart", false, false),
            _ => stack_script(&project, if with_volumes { "down -v" } else { "down" }, true, with_volumes),
        };
        let key = format!("stack:{project}");
        self.busy.insert(key.clone());
        cx.notify();
        self.dk(cx, script, move |v, out, cx| {
            v.busy.remove(&key);
            v.force = true;
            v.force_lists = true;
            match out {
                Ok(o) => {
                    let r = parse_action(&o.stdout);
                    match r.results.first() {
                        Some((_, 0, _)) => {
                            let past = match what {
                                "up" => "started",
                                "stop" => "stopped",
                                "restart" => "restarted",
                                _ => "deleted",
                            };
                            overlay::ok(cx, format!("Stack {project} {past}"));
                            let left: Vec<&str> = o.stdout.lines().filter_map(|l| l.strip_prefix("STACKVOLLEFT ")).collect();
                            if !left.is_empty() {
                                overlay::toast(cx, Tone::Warn, format!("Volumes kept: {}", left.join(", ")));
                            }
                        }
                        Some((_, _, text)) => overlay::err(cx, format!("Could not {what} the stack {project}: {text}")),
                        None => overlay::err(cx, format!("Could not {what} the stack {project}: {}", tail_text(&o))),
                    }
                }
                Err(e) => overlay::err(cx, format!("{e:#}")),
            }
        });
    }

    fn confirm_stack(&mut self, project: String, what: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(st) = stacks(&self.containers).into_iter().find(|s| s.project == project) else { return };
        let server = self.ctx.server.name.clone();
        let weak = cx.entity().downgrade();
        match what {
            "up" => self.stack_act(project, "up", false, cx),
            "stop" | "restart" => {
                let (title, body, label) = if what == "stop" {
                    (format!("Stop the stack {project}?"), if st.running > 0 { format!("Rigs stops the {} containers of this stack on {server}. The stack stays in the list.", st.total) } else { "No container of this stack runs.".into() }, "Stop stack")
                } else {
                    (format!("Restart the stack {project}?"), format!("docker compose restart stops and starts the {} containers of this stack.", st.total), "Restart stack")
                };
                overlay::confirm(cx, title, body, Some(format!("docker compose -p {project} {what}")), label, what == "stop", move |_, cx| {
                    let p = project.clone();
                    let _ = weak.update(cx, |v, cx| v.stack_act(p, what, false, cx));
                });
            }
            _ => {
                let vols: Vec<String> = self.volumes.iter().filter(|v| v.project == project).map(|v| v.name.clone()).collect();
                let spec = AskSpec {
                    title: format!("Delete the stack {project}?"),
                    lines: vec![
                        format!("docker compose down removes the {} containers and the networks of this stack on {server}.", st.total),
                        if st.working_dir.is_empty() { String::new() } else { format!("Files in {} are kept.", st.working_dir) },
                    ],
                    detail: None,
                    check: Some(CheckOpt { label: "Also remove volumes".into(), items: vols, warn: "Docker removes the data in the volumes this stack made.".into() }),
                    typed: Some(project.clone()),
                    confirm: "Delete stack".into(),
                    danger: true,
                };
                ask(window, cx, spec, move |with_vols, _, cx| {
                    let p = project.clone();
                    let _ = weak.update(cx, |v, cx| v.stack_act(p, "down", with_vols, cx));
                });
            }
        }
    }

    // ------------------------------------------------------------ engine admin

    fn start_engine(&mut self, cx: &mut Context<Self>) {
        if self.engine_busy.is_some() {
            return;
        }
        self.engine_busy = Some("start");
        self.engine_error = None;
        cx.notify();
        sudo_exec(cx, &self.ctx.session.clone(), engine_script("start"), |v: &mut Self, out, cx| {
            v.engine_busy = None;
            match out {
                Ok(o) if o.ok() => overlay::ok(cx, "Docker Engine started"),
                Ok(o) => v.engine_error = Some(engine_error(&o)),
                Err(e) => v.engine_error = Some(format!("{e:#}")),
            }
            v.redetects = 0;
            v.detect(false, cx);
        });
    }

    fn restart_engine(&mut self, cx: &mut Context<Self>) {
        if self.engine_busy.is_some() {
            return;
        }
        self.engine_busy = Some("impact");
        cx.notify();
        self.dk(cx, RESTART_IMPACT.into(), |v, out, cx| {
            v.engine_busy = None;
            let names = out.map(|o| unprotected(&o.stdout)).unwrap_or_default();
            let server = v.ctx.server.name.clone();
            let mut body = "Every container stops while the engine restarts. Containers with a restart policy come back up.".to_owned();
            if !names.is_empty() {
                body.push_str(&format!(" {} running without a restart policy stay stopped after the restart.", plural(names.len(), "container", "containers")));
            }
            let weak = cx.entity().downgrade();
            overlay::confirm(cx, format!("Restart the Docker Engine on {server}?"), body, (!names.is_empty()).then(|| format!("Stay stopped: {}", names.join(", "))), "Restart", true, move |_, cx| {
                let _ = weak.update(cx, |v, cx| {
                    v.engine_busy = Some("restart");
                    cx.notify();
                    sudo_exec(cx, &v.ctx.session.clone(), engine_script("restart"), |v: &mut Self, out, cx| {
                        v.engine_busy = None;
                        match out {
                            Ok(o) if o.ok() => overlay::ok(cx, "Docker Engine restarted"),
                            Ok(o) => overlay::err(cx, format!("The Docker Engine did not restart. {}", engine_error(&o))),
                            Err(e) => overlay::err(cx, format!("{e:#}")),
                        }
                        v.detect(false, cx);
                    });
                });
            });
        });
    }

    fn apply_log_limits(&mut self, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        overlay::confirm(
            cx,
            "Apply log limits?",
            "Rigs sets json-file logs to 10 MB and 3 files for each new container in /etc/docker/daemon.json, then restarts the Docker Engine. Containers with a restart policy come back up. Existing containers keep their old log settings until they are recreated.",
            Some("{\"log-driver\":\"json-file\",\"log-opts\":{\"max-size\":\"10m\",\"max-file\":\"3\"}}".into()),
            "Apply and restart",
            true,
            move |_, cx| {
                let _ = weak.update(cx, |v, cx| {
                    v.engine_busy = Some("limits");
                    cx.notify();
                    sudo_exec(cx, &v.ctx.session.clone(), log_limits_script(), |v: &mut Self, out, cx| {
                        v.engine_busy = None;
                        match out {
                            Ok(o) => {
                                let notes = o.stdout.to_lowercase();
                                if notes.contains("old settings are back") || !o.ok() {
                                    overlay::err(cx, format!("The log limits are not applied. {}", engine_error(&o)));
                                } else if notes.contains("service file sets log options") {
                                    overlay::toast(cx, Tone::Warn, "The service file sets log options. Rigs did not change the log limits.");
                                } else {
                                    overlay::ok(cx, "Log limits applied");
                                }
                            }
                            Err(e) => overlay::err(cx, format!("{e:#}")),
                        }
                        v.detect(false, cx);
                    });
                });
            },
        );
    }

    fn install_compose(&mut self, cx: &mut Context<Self>) {
        self.engine_busy = Some("compose");
        cx.notify();
        let script = format!("{PATHFIX}\nexport DEBIAN_FRONTEND=noninteractive\nif command -v apt-get >/dev/null 2>&1; then apt-get install -y docker-compose-plugin 2>&1 || apt-get install -y docker-compose-v2 2>&1; elif command -v dnf >/dev/null 2>&1; then dnf -y install docker-compose-plugin 2>&1; elif command -v yum >/dev/null 2>&1; then yum -y install docker-compose-plugin 2>&1; fi\ndocker compose version 2>&1 || {{ echo '==> error: Docker Compose is still missing'; exit 41; }}");
        sudo_exec(cx, &self.ctx.session.clone(), script, |v: &mut Self, out, cx| {
            v.engine_busy = None;
            match out {
                Ok(o) if o.ok() => overlay::ok(cx, "Compose plugin installed"),
                Ok(o) => overlay::err(cx, format!("The Compose plugin install stopped. {}", engine_error(&o))),
                Err(e) => overlay::err(cx, format!("{e:#}")),
            }
            v.detect(false, cx);
        });
    }

    // ------------------------------------------------------------ install

    fn confirm_install(&mut self, cx: &mut Context<Self>) {
        let d = &self.det;
        let weak = cx.entity().downgrade();
        let body = format!(
            "OS: {} {}. Rigs runs Docker's official installer (get.docker.com), which adds the Docker repository and installs Docker Engine, the CLI, containerd, Buildx and Compose. Takes about 2 to 5 minutes. It enables docker.service at boot and, if /etc/docker/daemon.json does not exist, sets log limits of 10 MB and 3 files per container. Runs with sudo.",
            d.os, d.arch
        );
        overlay::confirm(
            cx,
            format!("Install Docker on {}?", self.ctx.server.name),
            body,
            Some("curl -fsSL https://get.docker.com -o get-docker.sh\nsudo sh get-docker.sh\nsudo systemctl enable --now docker".into()),
            "Install",
            false,
            move |_, cx| {
                let _ = weak.update(cx, |v, cx| v.launch_install(cx));
            },
        );
    }

    fn launch_install(&mut self, cx: &mut Context<Self>) {
        self.job = Some(InstallJob::new());
        cx.notify();
        sudo_exec(cx, &self.ctx.session.clone(), install_launch_script(), |v: &mut Self, out, cx| match out {
            Ok(o) if o.stdout.contains("JOB=started") || o.stdout.contains("JOB=running") => {
                if o.stdout.contains("JOB=running") {
                    overlay::toast(cx, Tone::Warn, "An install is already running. Rigs shows its progress.");
                }
                v.attach_install(cx);
            }
            Ok(o) => {
                if let Some(j) = v.job.as_mut() {
                    j.done = Some(1);
                    j.error = Some(format!("Could not start the install: {}", tail_text(&o)));
                }
            }
            Err(e) => {
                if let Some(j) = v.job.as_mut() {
                    j.done = Some(1);
                    j.error = Some(format!("{e:#}"));
                }
            }
        });
    }

    fn attach_install(&mut self, cx: &mut Context<Self>) {
        if self.job.as_ref().is_none_or(|j| j.finished()) {
            self.job = Some(InstallJob::new());
        }
        self._install = Some(cx.spawn(async move |this, cx| {
            loop {
                let go = this
                    .update(cx, |v, cx| {
                        v.follow_install(cx);
                        v.job.as_ref().is_some_and(|j| !j.finished())
                    })
                    .unwrap_or(false);
                if !go {
                    break;
                }
                cx.background_executor().timer(Duration::from_secs(1)).await;
            }
        }));
    }

    fn follow_install(&mut self, cx: &mut Context<Self>) {
        let Some(j) = self.job.as_mut() else { return };
        if j.polling || j.finished() {
            return;
        }
        j.polling = true;
        let script = install_follow_script(j.offset);
        crate::remote::exec(cx, &self.ctx.session, script, |v: &mut Self, out, cx| {
            let Some(j) = v.job.as_mut() else { return };
            j.polling = false;
            let f = match out {
                Ok(o) => parse_follow(&o.stdout),
                Err(_) => {
                    j.misses += 1;
                    if j.misses > 30 {
                        j.done = Some(129);
                        j.error = Some("Rigs lost the connection while following the install.".into());
                    }
                    return;
                }
            };
            if f.status != "ok" {
                j.misses += 1;
                if j.misses > 5 {
                    j.done = Some(129);
                    j.error = Some("The install job is gone from the server.".into());
                }
                return;
            }
            j.misses = 0;
            let full = f.chunk.len() >= 65536;
            j.offset += f.chunk.len() as u64;
            j.ingest(&f.chunk);
            if full {
                return;
            }
            let rc = match (f.done, f.alive) {
                (Some(rc), _) => rc,
                (None, Some(false)) => 129,
                _ => return,
            };
            j.done = Some(rc);
            if rc == 0 {
                overlay::ok(cx, "Docker Engine installed");
                v.job = None;
                v.redetects = 0;
                v.detect(false, cx);
            } else if j.error.is_none() {
                j.error = Some(exit_kind(rc).into());
            }
        })
        .detach();
    }

    fn cancel_install(&mut self, cx: &mut Context<Self>) {
        let Some(j) = self.job.as_mut() else { return };
        j.canceling = true;
        cx.notify();
        sudo_exec(cx, &self.ctx.session.clone(), INSTALL_CANCEL, |v: &mut Self, out, cx| {
            if let Some(j) = v.job.as_mut() {
                j.canceling = false;
            }
            match out.map(|o| o.stdout) {
                Ok(s) if s.contains("CANCEL=refused") => overlay::toast(cx, Tone::Warn, "The install is past the point where it can stop safely. Let it finish."),
                Ok(s) if s.contains("CANCEL=sent") => overlay::toast(cx, Tone::Muted, "Install cancelled"),
                Ok(_) => {}
                Err(e) => overlay::err(cx, format!("{e:#}")),
            }
        });
    }

    // ------------------------------------------------------------ render: gates

    fn render_gate(&mut self, t: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let retry = |label: &'static str| ui::button("retry", label).icon("refresh-cw").on_click(cx.listener(|v, _, _, cx| v.detect(true, cx))).render(t).into_any_element();
        let page = |el: Div| super::page("docker-gate").child(el).into_any_element();
        Some(match self.phase.clone() {
            Phase::Running => return None,
            Phase::Detecting => div().size_full().flex().items_center().justify_center().child(v_flex().items_center().gap(px(10.)).child(ui::spinner("det", 20., t.dim)).child(div().text_size(px(12.5)).text_color(t.muted).child("Checking Docker on this server…"))).into_any_element(),
            Phase::Error(e) => page(ui::empty_state(t, "triangle-alert", "Could not read the Docker state.", e, vec![retry("Try again")])),
            Phase::Unsupported(title, body) => page(ui::empty_state(t, "container", title, body, vec![retry("Check again")])),
            Phase::Locked => {
                let user = self.ctx.server.user.clone();
                page(
                    v_flex()
                        .items_center()
                        .child(ui::empty_state(t, "lock", "Docker needs root, sudo or the docker group.", format!("{user} cannot reach the Docker socket, and this account has no sudo rights here. Ask an administrator to add it to the docker group, then reconnect."), vec![retry("Check again")]))
                        .child(div().w(px(420.)).child(ui::code_block(t, "grp", format!("sudo usermod -aG docker {user}")))),
                )
            }
            Phase::NeedsSudo => page(ui::empty_state(
                t,
                "lock",
                "Docker needs sudo.",
                format!("{} is not in the docker group, so Rigs runs Docker commands with sudo. Rigs asks for the password once and keeps it in your Keychain.", self.ctx.server.user),
                vec![ui::primary("sudo-go", "Continue with sudo").icon("key-round").loading(self.detecting).on_click(cx.listener(|v, _, _, cx| v.continue_with_sudo(cx))).render(t).into_any_element()],
            )),
            Phase::NotInstalled(variant) => self.render_install(t, variant, cx),
            Phase::Stopped(variant) => self.render_stopped(t, variant, cx),
        })
    }

    fn render_install(&mut self, t: &Theme, variant: NotInstalled, cx: &mut Context<Self>) -> AnyElement {
        if self.job.is_some() {
            return self.render_install_job(t, cx);
        }
        let body = match variant {
            NotInstalled::Install => ui::empty_state(
                t,
                "container",
                "Docker Engine is not installed",
                "This server answers over SSH, but Docker Engine is not installed yet. Install it to manage containers, images, volumes and networks here.",
                vec![
                    ui::primary("install", "Install Docker").icon("download").on_click(cx.listener(|v, _, _, cx| v.confirm_install(cx))).render(t).into_any_element(),
                    ui::button("recheck", "Check again").icon("refresh-cw").on_click(cx.listener(|v, _, _, cx| v.detect(false, cx))).render(t).into_any_element(),
                ],
            ),
            NotInstalled::NeedsRoot => ui::empty_state(t, "lock", "To install Docker, you need root or sudo.", "Ask an administrator to install Docker, or connect with an account that has sudo.", vec![]),
            NotInstalled::Blocked => ui::empty_state(
                t,
                "container",
                "Docker Engine is not installed",
                "This server has no supported package manager (apt, dnf, yum, zypper, apk or pacman). Install Docker by hand, then select Check again.",
                vec![ui::button("recheck", "Check again").icon("refresh-cw").on_click(cx.listener(|v, _, _, cx| v.detect(false, cx))).render(t).into_any_element()],
            ),
        };
        super::page("docker-install")
            .child(
                v_flex()
                    .items_center()
                    .child(body)
                    .when(variant == NotInstalled::Install, |d| {
                        d.child(
                            v_flex()
                                .w(px(520.))
                                .gap(px(6.))
                                .child(ui::heading(t, "What runs", None))
                                .child(ui::code_block(t, "inst-cmd", "curl -fsSL https://get.docker.com -o get-docker.sh && sudo sh get-docker.sh"))
                                .child(ui::caption(t, format!("{} · {} · package manager {}", self.det.os, self.det.arch, self.det.pkg))),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_install_job(&mut self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let j = self.job.as_ref().unwrap();
        let failed = j.done.is_some_and(|rc| rc != 0);
        let pct = install_pct(j.phase, j.in_phase, j.done == Some(0));
        let phase = j.phase;
        let steps = v_flex().gap(px(6.)).children(PHASES.iter().enumerate().map(|(i, name)| {
            let n = i as u8 + 1;
            let (icon, color) = if n < phase || j.done == Some(0) {
                ("circle-check", t.success)
            } else if n == phase && failed {
                ("circle-x", t.danger)
            } else if n == phase {
                ("loader-circle", t.accent)
            } else {
                ("circle", t.dim)
            };
            h_flex()
                .gap(px(8.))
                .items_center()
                .child(if icon == "loader-circle" { ui::spinner(SharedString::from(format!("ph{n}")), 13., color).into_any_element() } else { ui::icon(icon, 13., color).into_any_element() })
                .child(div().text_size(px(12.5)).text_color(if n <= phase { t.foreground } else { t.muted }).child(format!("{n}. {name}")))
        }));
        let n = j.lines.len();
        let lines: Vec<AnyElement> = j
            .lines
            .iter()
            .skip(n.saturating_sub(400))
            .map(|(tag, l)| {
                let c = match tag {
                    LineTag::Cmd => t.accent,
                    LineTag::Err => t.danger,
                    LineTag::Note => t.foreground,
                    LineTag::Out => t.muted,
                };
                div().text_color(c).child(l.clone()).into_any_element()
            })
            .collect();
        let title = if failed { "The install stopped" } else { "Installing Docker Engine…" };
        let long = j.started.elapsed() > Duration::from_secs(1800) && !j.finished();
        let can_cancel = !j.finished() && phase < 4;
        let canceling = j.canceling;
        let err = j.error.clone();
        super::page("docker-install-job")
            .child(
                v_flex()
                    .max_w(px(820.))
                    .gap(px(14.))
                    .child(ui::page_header(
                        t,
                        title,
                        Some(format!("{} · runs on the server, so it keeps going if you disconnect", self.ctx.server.name).into()),
                        if failed {
                            vec![
                                ui::button("inst-close", "Back").on_click(cx.listener(|v, _, _, cx| {
                                    v.job = None;
                                    v.detect(false, cx);
                                }))
                                .render(t)
                                .into_any_element(),
                                ui::primary("inst-retry", "Retry").icon("refresh-cw").on_click(cx.listener(|v, _, _, cx| v.confirm_install(cx))).render(t).into_any_element(),
                            ]
                        } else {
                            vec![ui::button("inst-cancel", "Cancel").loading(canceling).disabled(!can_cancel).tooltip(if can_cancel { "Stop the install" } else { "The install cannot stop safely from step 4 on." }).on_click(cx.listener(|v, _, _, cx| v.cancel_install(cx))).render(t).into_any_element()]
                        },
                    ))
                    .when_some(err.filter(|_| failed), |d, e| d.child(ui::notice(t, Tone::Danger, "circle-alert", format!("The install stopped at step {phase}: {e}."), None)))
                    .when(long, |d| d.child(ui::notice(t, Tone::Warn, "clock", "Still running after 30 minutes.", None)))
                    .child(
                        h_flex()
                            .gap(px(20.))
                            .items_start()
                            .child(v_flex().w(px(240.)).gap(px(12.)).child(steps).child(v_flex().gap(px(4.)).child(ui::meter(t, pct as f32 / 100., if failed { t.danger } else { t.accent }, 0.)).child(div().text_size(px(11.5)).text_color(t.dim).child(format!("{pct}%")))))
                            .child(
                                div()
                                    .id("inst-log")
                                    .flex_1()
                                    .h(px(380.))
                                    .overflow_y_scroll()
                                    .p(px(10.))
                                    .rounded(px(8.))
                                    .border_1()
                                    .border_color(t.border)
                                    .bg(t.background)
                                    .font_family(MONO)
                                    .text_size(px(11.5))
                                    .line_height(px(17.))
                                    .children(lines),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_stopped(&mut self, t: &Theme, variant: Stopped, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.engine_busy == Some("start");
        let (title, body) = match variant {
            Stopped::Starting => ("Docker Engine is starting", "Rigs checks again every 2 seconds."),
            Stopped::NoAnswer => ("Docker Engine did not start", "The Docker Engine did not answer in 60 seconds. The last lines of its log are below."),
            Stopped::NoServiceManager => ("Docker Engine stopped", "This server has no service manager. Start dockerd by hand."),
            Stopped::Stopped => ("Docker Engine stopped", "Docker is installed, but the engine does not run on this server."),
        };
        let cmd = if self.det.snap {
            "sudo snap start docker"
        } else if self.det.init == "openrc" {
            "sudo rc-service docker start"
        } else {
            "sudo systemctl start docker"
        };
        let mut actions = vec![];
        if variant != Stopped::Starting && variant != Stopped::NoServiceManager && self.can_sudo() {
            actions.push(ui::primary("start-engine", if busy { "Starting Docker…" } else { "Start Docker" }).icon("play").loading(busy).on_click(cx.listener(|v, _, _, cx| v.start_engine(cx))).render(t).into_any_element());
        }
        actions.push(ui::button("recheck", "Check again").icon("refresh-cw").loading(self.detecting).on_click(cx.listener(|v, _, _, cx| {
            v.redetects = 0;
            v.detect(false, cx)
        })).render(t).into_any_element());
        let journal = self.det.journal.join("\n");
        super::page("docker-stopped")
            .child(
                v_flex()
                    .items_center()
                    .child(ui::empty_state(t, if variant == Stopped::Starting { "loader-circle" } else { "circle-stop" }, title, body, actions))
                    .child(
                        v_flex()
                            .w(px(560.))
                            .gap(px(10.))
                            .when_some(self.engine_error.clone(), |d, e| d.child(ui::notice(t, Tone::Danger, "circle-alert", e, None)))
                            .when(!self.can_sudo(), |d| d.child(ui::caption(t, "Run this command as root or with sudo:")).child(ui::code_block(t, "start-cmd", cmd)))
                            .when(!journal.is_empty(), |d| d.child(ui::heading(t, "docker.service log", None)).child(ui::code_block(t, "journal", journal))),
                    ),
            )
            .into_any_element()
    }

    // ------------------------------------------------------------ render: running

    fn render_summary(&self, t: &Theme) -> AnyElement {
        let running = self.containers.iter().filter(|c| c.state == "running").count();
        let stopped = self.containers.len() - running;
        let df = self.df.clone().unwrap_or_default();
        let has_df = self.df.is_some();
        let tile = |label: &str, value: String, sub: String, color: Hsla, icon: &str| ui::tile(t, icon, color, label, value, sub);
        let dash = |x: String| if has_df { x } else { "—".into() };
        h_flex()
            .flex_wrap()
            .gap(px(10.))
            .child(tile("Containers", format!("{running} running"), format!("{stopped} stopped · {} total", self.containers.len()), t.success, "container"))
            .child(tile("Images", dash(df.images.count.to_string()), if has_df { format!("{} · {} unused", ui::bytes(df.images.size), ui::bytes(df.images.reclaimable)) } else { "Reading…".into() }, t.accent, "layers"))
            .child(tile("Volumes", dash(df.volumes.count.to_string()), if has_df { format!("{} · {} in use", ui::bytes(df.volumes.size), df.volumes.active) } else { "Reading…".into() }, t.working, "database"))
            .child(tile(
                "Docker disk use",
                dash(ui::bytes(df.total())),
                if has_df { format!("{} reclaimable", ui::bytes(df.images.reclaimable + df.containers.reclaimable + df.volumes.reclaimable + df.build_cache.reclaimable)) } else { "Reading…".into() },
                t.idle,
                "hard-drive",
            ))
            .when_some(self.det.disk, |d, (size, used, pct)| {
                let color = ui::load_color(t, pct as f32 / 100.);
                d.child(tile("Data disk", format!("{pct}% used"), format!("{} free of {}", ui::bytes(size - used), ui::bytes(size)), color, "hard-drive"))
            })
            .into_any_element()
    }

    fn render_banners(&self, t: &Theme, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut out = vec![];
        if let Some(e) = &self.poll_error {
            let age = self.last_ok.map(|t| t.elapsed().as_secs());
            let text = match age {
                Some(a) if self.loaded => format!("Could not refresh: {e}. The list shows the data from {a} s ago."),
                _ => format!("Could not read the containers: {e}"),
            };
            out.push(ui::notice(t, Tone::Warn, "wifi-off", text, Some(ui::button("poll-retry", "Try again").small().on_click(cx.listener(|v, _, _, cx| v.refresh_now(cx))).render(t).into_any_element())).into_any_element());
        }
        let admin = self.can_sudo();
        if self.det.compose_v2.is_none() && !self.det.snap {
            out.push(
                ui::notice(t, Tone::Warn, "layers", "Docker Compose is not installed. Stacks need the Compose plugin.", admin.then(|| ui::button("compose-inst", "Install Compose plugin").small().loading(self.engine_busy == Some("compose")).on_click(cx.listener(|v, _, _, cx| v.install_compose(cx))).render(t).into_any_element()))
                    .into_any_element(),
            );
        }
        if self.det.needs_log_limits() {
            out.push(
                ui::notice(t, Tone::Warn, "scroll-text", "Container logs have no size limit, so they can fill the disk.", admin.then(|| ui::button("limits", "Apply log limits").small().loading(self.engine_busy == Some("limits")).on_click(cx.listener(|v, _, _, cx| v.apply_log_limits(cx))).render(t).into_any_element()))
                    .into_any_element(),
            );
        }
        if self.det.snap {
            out.push(ui::notice(t, Tone::Muted, "info", "Docker from snap has limits: it reads files only in your home folder, so stacks and bind mounts outside it do not work.", None).into_any_element());
        }
        if self.det.too_old() {
            out.push(ui::notice(t, Tone::Warn, "triangle-alert", format!("This server runs Docker {}. Some features need 20.10 or later.", self.det.version()), None).into_any_element());
        }
        out
    }

    fn prune_menu(&self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let weak = cx.entity().downgrade();
        let item = |icon: &'static str, label: &str, kind: PruneKind| -> (&'static str, String, bool, Rc<dyn Fn(&mut Window, &mut App)>) {
            let w = weak.clone();
            (icon, label.to_owned(), false, Rc::new(move |window: &mut Window, cx: &mut App| {
                let _ = w.update(cx, |v, cx| v.open_prune(kind, window, cx));
            }))
        };
        let items = vec![item("eraser", "Prune system…", PruneKind::System), item("layers", "Remove unused images…", PruneKind::Images), item("database", "Prune volumes…", PruneKind::Volumes), item("network", "Remove unused networks…", PruneKind::Networks)];
        let tt = t.clone();
        ui::menu(t, "prune-menu", move |open| {
                h_flex()
                    .h(px(26.))
                    .px(px(10.))
                    .gap(px(6.))
                    .items_center()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(if open { tt.ring } else { tt.border })
                    .bg(tt.control)
                    .cursor_pointer()
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(tt.foreground)
                    .child(ui::icon("eraser", 13., tt.foreground))
                    .child("Prune")
                    .child(ui::icon("chevron-down", 12., tt.dim))
                    .into_any_element()
            }, items).into_any_element()
    }

    fn open_prune(&mut self, kind: PruneKind, window: &mut Window, cx: &mut Context<Self>) {
        let parent = cx.entity().downgrade();
        let (ctx, sudo) = (self.ctx.clone(), self.sudo);
        let d = cx.new(|cx| dialogs::PruneDialog::new(ctx, parent, kind, sudo, window, cx));
        overlay::open_modal(cx, d.into());
    }

    fn render_running(&mut self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let mut sub = format!("Running · {}", self.det.version());
        if let Some(u) = self.det.uptime {
            sub.push_str(&format!(" · uptime {}", fmt_uptime(u)));
        }
        sub.push_str(&format!(" · {} · via {}", self.det.init_label(), self.access_label()));
        let restarting = matches!(self.engine_busy, Some("restart") | Some("impact"));
        let mut actions = vec![
            ui::pill(t, "Engine healthy", Tone::Success).into_any_element(),
            ui::button("refresh", "Refresh").icon("refresh-cw").loading(self.fetching && self.force_lists).on_click(cx.listener(|v, _, _, cx| {
                v.refresh_now(cx);
            }))
            .render(t)
            .into_any_element(),
        ];
        if self.can_sudo() {
            actions.push(ui::button("restart-engine", "Restart Docker").icon("rotate-ccw").loading(restarting).on_click(cx.listener(|v, _, _, cx| v.restart_engine(cx))).render(t).into_any_element());
        }
        actions.push(self.prune_menu(t, cx));
        let header = ui::page_header(t, "Docker", Some(sub.into()), actions);
        let st = stacks(&self.containers);
        let count = |n: usize| if n == 0 { String::new() } else { format!(" {n}") };
        let labels = [
            format!("Containers{}", count(self.containers.len())),
            format!("Images{}", if self.lists_loaded.contains(&Tab::Images) { count(self.images.len()) } else { String::new() }),
            format!("Volumes{}", if self.lists_loaded.contains(&Tab::Volumes) { count(self.volumes.len()) } else { String::new() }),
            format!("Networks{}", if self.lists_loaded.contains(&Tab::Networks) { count(self.networks.len()) } else { String::new() }),
            format!("Stacks{}", count(st.len())),
        ];
        let weak = cx.entity().downgrade();
        let tabs = ui::segmented(
            t,
            "dk-tabs",
            &[(Tab::Containers, labels[0].as_str()), (Tab::Images, labels[1].as_str()), (Tab::Volumes, labels[2].as_str()), (Tab::Networks, labels[3].as_str()), (Tab::Stacks, labels[4].as_str())],
            &self.tab,
            move |tab, window, cx| {
                let _ = weak.update(cx, |v, cx| {
                    if v.tab != tab {
                        v.tab = tab;
                        v.lq.clear();
                        v.list_query.update(cx, |s, cx| s.set_value("", window, cx));
                        if !v.lists_loaded.contains(&tab) || matches!(tab, Tab::Images | Tab::Volumes) {
                            v.force = true;
                        }
                        if matches!(tab, Tab::Images | Tab::Volumes | Tab::Networks) && v.last_list.get(&tab).is_none_or(|t| t.elapsed().as_secs() > 10) {
                            v.force = true;
                            v.force_lists = true;
                        }
                        if tab == Tab::Stacks && !v.lists_loaded.contains(&Tab::Volumes) {
                            v.fetch(Want { volumes: true, ..Default::default() }, cx);
                        }
                        cx.notify();
                    }
                });
            },
        );
        let body = match self.tab {
            Tab::Containers => self.render_containers(t, cx),
            Tab::Images => self.render_images(t, cx),
            Tab::Volumes => self.render_volumes(t, cx),
            Tab::Networks => self.render_networks(t, cx),
            Tab::Stacks => self.render_stacks(t, st, cx),
        };
        super::page("docker")
            .child(v_flex().gap(px(16.)).child(header).children(self.render_banners(t, cx)).child(self.render_summary(t)).child(h_flex().child(tabs)).child(body))
            .into_any_element()
    }

    // ------------------------------------------------------------ containers tab

    fn filtered(&self) -> Vec<Container> {
        self.containers
            .iter()
            .filter(|c| match self.filter {
                Filter::All => true,
                Filter::Running => c.state == "running",
                Filter::Stopped => matches!(c.state.as_str(), "exited" | "created" | "dead"),
                Filter::Other => matches!(c.state.as_str(), "paused" | "restarting" | "removing"),
            })
            .filter(|c| self.q.is_empty() || c.name.to_lowercase().contains(&self.q) || c.image.to_lowercase().contains(&self.q) || c.project.to_lowercase().contains(&self.q) || c.id.starts_with(&self.q))
            .cloned()
            .collect()
    }

    fn state_pill(t: &Theme, c: &Container, slim: Option<&Slim>) -> Div {
        let restarts = slim.map(|s| s.restart_count).unwrap_or(0);
        match c.state.as_str() {
            "running" => match c.health.as_deref() {
                Some("unhealthy") => ui::pill(t, "unhealthy", Tone::Danger),
                Some("starting") => ui::pill(t, "starting", Tone::Accent),
                Some("healthy") => ui::pill(t, "healthy", Tone::Success),
                _ => ui::pill(t, "running", Tone::Success),
            },
            "restarting" => ui::pill(t, if restarts >= 3 { format!("restart loop ×{restarts}") } else { "restarting".into() }, Tone::Warn),
            "paused" => ui::pill(t, "paused", Tone::Warn),
            "exited" => {
                if slim.is_some_and(|s| s.oom) {
                    ui::pill(t, "OOM", Tone::Danger)
                } else {
                    let code = c.exit_code.unwrap_or(slim.map(|s| s.exit_code as i32).unwrap_or(0));
                    ui::pill(t, format!("exited ({code})"), if code == 0 { Tone::Muted } else { Tone::Danger })
                }
            }
            "dead" => ui::pill(t, "dead", Tone::Danger),
            other => ui::pill(t, other.to_owned(), Tone::Muted),
        }
    }

    fn container_menu(&self, t: &Theme, c: &Container, cx: &mut Context<Self>) -> AnyElement {
        let weak = cx.entity().downgrade();
        let mut items: MenuItems = vec![];
        let open = |tab: DTab, w: WeakEntity<Self>, id: String| -> Rc<dyn Fn(&mut Window, &mut App)> {
            Rc::new(move |window: &mut Window, cx: &mut App| {
                let id = id.clone();
                let _ = w.update(cx, |v, cx| v.open_drawer(id, tab, window, cx));
            })
        };
        items.push(("info", "Details".into(), false, open(DTab::Overview, weak.clone(), c.id.clone())));
        items.push(("activity", "Stats".into(), false, open(DTab::Stats, weak.clone(), c.id.clone())));
        items.push(("file-json", "Inspect JSON".into(), false, open(DTab::Inspect, weak.clone(), c.id.clone())));
        let (name, id) = (c.name.clone(), c.id.clone());
        items.push(("copy", "Copy name".into(), false, Rc::new(move |_, cx: &mut App| copy(cx, name.clone(), "Name"))));
        items.push(("hash", "Copy ID".into(), false, Rc::new(move |_, cx: &mut App| copy(cx, id.clone(), "ID"))));
        let pre = if self.sudo { "sudo " } else { "" };
        let cmd = format!("{pre}docker logs -f {}", c.name);
        items.push(("terminal", "Copy logs command".into(), false, Rc::new(move |_, cx: &mut App| copy(cx, cmd.clone(), "Command"))));
        let cmd = format!("{pre}docker exec -it {} sh", c.name);
        items.push(("square-terminal", "Copy exec command".into(), false, Rc::new(move |_, cx: &mut App| copy(cx, cmd.clone(), "Command"))));
        if !c.swarm && c.state != "removing" {
            let (w, id) = (weak.clone(), c.id.clone());
            items.push(("trash-2", "Delete…".into(), true, Rc::new(move |window: &mut Window, cx: &mut App| {
                let id = id.clone();
                let _ = w.update(cx, |v, cx| v.confirm_act(Verb::Remove, vec![id], window, cx));
            })));
        }
        let tt = t.clone();
        ui::menu(t, format!("cmenu-{}", c.short()), move |open| ui::icon_trigger(&tt, "ellipsis", open).into_any_element(), items).into_any_element()
    }

    fn container_actions(&self, t: &Theme, c: &Container, cx: &mut Context<Self>) -> AnyElement {
        let key = c.short();
        let mut row = h_flex().gap(px(2.)).items_center().justify_end();
        if self.busy.contains(&c.id) {
            return row.child(div().size(px(26.)).flex().items_center().justify_center().child(ui::spinner(SharedString::from(format!("cb-{key}")), 12., t.dim))).child(self.container_menu(t, c, cx)).into_any_element();
        }
        let locked = c.swarm || c.state == "removing" || c.state == "dead" || self.bulk_busy;
        let why = if c.swarm {
            "A swarm service manages this container."
        } else if c.state == "removing" {
            "Docker removes this container."
        } else if c.state == "dead" {
            "This container is dead. You can only delete it."
        } else {
            "A bulk action runs. Wait until it ends."
        };
        let id = c.id.clone();
        if locked {
            row = row.child(ui::icon_button(t, SharedString::from(format!("lk-{key}")), "lock", why, |_, _, _| {}).opacity(0.5));
        } else if matches!(c.state.as_str(), "running" | "restarting") {
            let id2 = id.clone();
            row = row.child(ui::icon_button(t, SharedString::from(format!("stop-{key}")), "square", "Stop", |_, _, _| {}).on_click(cx.listener(move |v, _, window, cx| v.confirm_act(Verb::Stop, vec![id2.clone()], window, cx))));
        } else {
            let id2 = id.clone();
            row = row.child(ui::icon_button(t, SharedString::from(format!("start-{key}")), "play", "Start", |_, _, _| {}).on_click(cx.listener(move |v, _, window, cx| v.confirm_act(Verb::Start, vec![id2.clone()], window, cx))));
        }
        if !locked && c.live() {
            let id2 = id.clone();
            row = row.child(ui::icon_button(t, SharedString::from(format!("rs-{key}")), "rotate-ccw", "Restart", |_, _, _| {}).on_click(cx.listener(move |v, _, window, cx| v.confirm_act(Verb::Restart, vec![id2.clone()], window, cx))));
        }
        let id2 = id.clone();
        row = row.child(ui::icon_button(t, SharedString::from(format!("lg-{key}")), "scroll-text", "Logs", |_, _, _| {}).on_click(cx.listener(move |v, _, window, cx| v.open_drawer(id2.clone(), DTab::Logs, window, cx))));
        row.child(self.container_menu(t, c, cx)).into_any_element()
    }

    fn port_chips(&self, t: &Theme, c: &Container) -> AnyElement {
        let host = self.ctx.server.host.clone();
        let n = c.ports.len();
        h_flex()
            .gap(px(4.))
            .flex_wrap()
            .children(c.ports.iter().take(2).enumerate().map(|(i, p)| {
                let label = format!("{}→{}", p.host_port, p.container_port);
                let url = format!("http://{host}:{}", p.host_port.split('-').next().unwrap_or(""));
                let tip: SharedString = if p.loopback { format!("{}:{} · this port accepts connections from the server only", p.host_ip, p.host_port).into() } else { format!("Open {url}").into() };
                let hover = t.control_hover;
                div()
                    .id(SharedString::from(format!("pt-{}-{i}", c.short())))
                    .px(px(5.))
                    .py(px(1.))
                    .rounded(px(4.))
                    .bg(t.control)
                    .border_1()
                    .border_color(t.subtle_border)
                    .font_family(MONO)
                    .text_size(px(10.5))
                    .text_color(if p.loopback { t.dim } else { t.foreground })
                    .child(label)
                    .tooltip(move |_, cx| cx.new(|_| ui::Tip(tip.clone())).into())
                    .when(!p.loopback, |d| {
                        d.cursor_pointer().hover(move |s| s.bg(hover)).on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()).on_click(move |_, _, cx| cx.open_url(&url))
                    })
            }))
            .when(n > 2, |d| d.child(div().text_size(px(10.5)).text_color(t.dim).child(format!("+{}", n - 2))))
            .when(n == 0, |d| d.child(div().text_size(px(11.5)).text_color(t.dim).child("—")))
            .into_any_element()
    }

    fn container_row(&self, t: &Theme, c: &Container, cx: &mut Context<Self>) -> AnyElement {
        let slim = self.slim.get(&c.name);
        let st = self.stats.get(&c.short());
        let selected = self.selected.contains(&c.id);
        let hover = t.row_hover;
        let (id, id2) = (c.id.clone(), c.id.clone());
        let running = c.state == "running";
        let cpu = match (running, st) {
            (true, Some(s)) => format!("{:.1}%", s.cpu),
            (true, None) => "…".into(),
            _ => "—".into(),
        };
        let mem = match (running, st) {
            (true, Some(s)) => ui::bytes(s.mem),
            (true, None) => "…".into(),
            _ => "—".into(),
        };
        let status = match (&c.uptime, c.state.as_str()) {
            (Some(u), _) => format!("up {u}"),
            (None, _) => c.status.clone(),
        };
        let sub = if c.project.is_empty() { c.image.clone() } else { format!("{} · stack {}", c.image, c.project) };
        h_flex()
            .id(SharedString::from(format!("c-{}", c.short())))
            .px(px(12.))
            .py(px(7.))
            .gap(px(10.))
            .items_center()
            .cursor_pointer()
            .when(selected, |d| d.bg(alpha(t.accent, 0.06)))
            .hover(move |s| s.bg(hover))
            .on_click(cx.listener(move |v, _, window, cx| v.open_drawer(id.clone(), DTab::Overview, window, cx)))
            .child(
                div()
                    .id(SharedString::from(format!("sel-{}", c.short())))
                    .w(px(18.))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |v, _, _, cx| {
                        if !v.selected.remove(&id2) {
                            v.selected.insert(id2.clone());
                        }
                        cx.notify();
                    }))
                    .child(checkbox(t, Some(selected))),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(160.))
                    .child(h_flex().gap(px(6.)).items_center().child(div().truncate().text_size(px(13.)).font_weight(FontWeight::MEDIUM).child(c.name.clone())).when(c.swarm, |d| d.child(ui::pill(t, "swarm", Tone::Muted))))
                    .child(div().truncate().text_size(px(11.)).font_family(MONO).text_color(t.dim).child(sub)),
            )
            .child(div().w(px(104.)).flex().child(Self::state_pill(t, c, slim)))
            .child(div().w(px(110.)).truncate().text_size(px(12.)).text_color(t.muted).child(status))
            .child(div().w(px(130.)).child(self.port_chips(t, c)))
            .child(div().w(px(58.)).text_size(px(12.)).font_family(MONO).text_color(if st.is_some_and(|s| s.cpu > 80.) { t.warn } else { t.foreground }).child(cpu))
            .child(div().w(px(76.)).text_size(px(12.)).font_family(MONO).child(mem))
            .child(div().w(px(128.)).on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()).child(self.container_actions(t, c, cx)))
            .into_any_element()
    }

    fn render_containers(&mut self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        if !self.loaded {
            return v_flex().gap(px(8.)).children((0..4).map(|_| ui::skeleton(t, relative(1.).into(), 42.))).into_any_element();
        }
        if self.containers.is_empty() {
            return ui::empty_state(t, "container", "No containers on this server.", "Run a container or deploy a compose stack, and it shows up here.", vec![]).into_any_element();
        }
        let rows_data = self.filtered();
        let running = self.containers.iter().filter(|c| c.state == "running").count();
        let stopped = self.containers.iter().filter(|c| matches!(c.state.as_str(), "exited" | "created" | "dead")).count();
        let other = self.containers.len() - running - stopped;
        let weak = cx.entity().downgrade();
        let filter = ui::segmented(t, "cfilter", &[(Filter::All, "All"), (Filter::Running, "Running"), (Filter::Stopped, "Stopped"), (Filter::Other, "Other")], &self.filter, move |f, _, cx| {
            let _ = weak.update(cx, |v, cx| {
                v.filter = f;
                cx.notify();
            });
        });
        let toolbar = h_flex()
            .gap(px(10.))
            .items_center()
            .child(div().w(px(240.)).child(ui::text_field(t, "c-search", &self.query)))
            .child(filter)
            .child(div().flex_1())
            .child(div().text_size(px(12.)).text_color(t.muted).child(format!("{running} running · {stopped} stopped · {other} other")));
        // Selection bar
        let visible_ids: Vec<String> = rows_data.iter().map(|c| c.id.clone()).collect();
        let sel_n = self.selected.len();
        let hidden = self.selected.iter().filter(|id| !visible_ids.contains(id)).count();
        let bulk = (sel_n > 0).then(|| {
            let ids: Vec<String> = self.selected.iter().cloned().collect();
            let btn = |id: &'static str, label: String, icon: &'static str, verb: Verb, cx: &mut Context<Self>| {
                let ids = ids.clone();
                ui::button(id, label).icon(icon).small().disabled(self.bulk_busy).kind(if verb == Verb::Remove { ui::Kind::Danger } else { ui::Kind::Secondary }).on_click(cx.listener(move |v, _, window, cx| v.confirm_act(verb, ids.clone(), window, cx))).render(t).into_any_element()
            };
            h_flex()
                .px(px(12.))
                .py(px(8.))
                .gap(px(8.))
                .items_center()
                .rounded(px(8.))
                .border_1()
                .border_color(alpha(t.accent, 0.3))
                .bg(alpha(t.accent, 0.06))
                .child(div().text_size(px(12.5)).font_weight(FontWeight::MEDIUM).child(if hidden > 0 { format!("{sel_n} selected ({hidden} hidden by filters)") } else { format!("{sel_n} selected") }))
                .when(self.bulk_busy, |d| d.child(div().text_size(px(12.)).text_color(t.muted).child("A bulk action runs. Wait until it ends.")))
                .child(div().flex_1())
                .child(btn("b-start", format!("Start ({sel_n})"), "play", Verb::Start, cx))
                .child(btn("b-stop", format!("Stop ({sel_n})"), "square", Verb::Stop, cx))
                .child(btn("b-restart", format!("Restart ({sel_n})"), "rotate-ccw", Verb::Restart, cx))
                .child(btn("b-delete", format!("Delete ({sel_n})"), "trash-2", Verb::Remove, cx))
                .child(ui::button("b-clear", "Clear selection").small().kind(ui::Kind::Ghost).on_click(cx.listener(|v, _, _, cx| {
                    v.selected.clear();
                    cx.notify();
                })).render(t))
        });
        let all_sel = !visible_ids.is_empty() && visible_ids.iter().all(|id| self.selected.contains(id));
        let some_sel = visible_ids.iter().any(|id| self.selected.contains(id));
        let vis2 = visible_ids.clone();
        let header = h_flex()
            .px(px(12.))
            .py(px(8.))
            .gap(px(10.))
            .items_center()
            .child(
                div()
                    .id("sel-all")
                    .w(px(18.))
                    .cursor_pointer()
                    .on_click(cx.listener(move |v, _, _, cx| {
                        if vis2.iter().all(|id| v.selected.contains(id)) {
                            for id in &vis2 {
                                v.selected.remove(id);
                            }
                        } else {
                            v.selected.extend(vis2.iter().cloned());
                        }
                        cx.notify();
                    }))
                    .child(checkbox(t, if all_sel { Some(true) } else if some_sel { None } else { Some(false) })),
            )
            .child(div().flex_1().min_w(px(160.)).child(ui::th(t, "CONTAINER · IMAGE")))
            .child(div().w(px(104.)).child(ui::th(t, "STATE")))
            .child(div().w(px(110.)).child(ui::th(t, "STATUS")))
            .child(div().w(px(130.)).child(ui::th(t, "PORTS")))
            .child(div().w(px(58.)).child(ui::th(t, "CPU")))
            .child(div().w(px(76.)).child(ui::th(t, "MEMORY")))
            .child(div().w(px(128.)))
            .into_any_element();
        let body: AnyElement = if rows_data.is_empty() {
            let (title, action) = if !self.q.is_empty() { (format!("No containers match “{}”", self.q), "Clear search") } else { ("No containers match the filter.".to_owned(), "Clear filters") };
            ui::empty_state(t, "search", title, "", vec![ui::button("clear-f", action).on_click(cx.listener(|v, _, window, cx| {
                v.filter = Filter::All;
                v.q.clear();
                v.query.update(cx, |s, cx| s.set_value("", window, cx));
                cx.notify();
            })).render(t).into_any_element()])
            .into_any_element()
        } else {
            let mut rows = vec![header];
            for c in &rows_data {
                rows.push(self.container_row(t, c, cx));
            }
            ui::card(t, rows).into_any_element()
        };
        v_flex().gap(px(10.)).child(toolbar).when_some(bulk, |d, b| d.child(b)).child(body).child(ui::caption(t, format!("CPU and memory from docker stats, every {} s while this tab is open. 100% CPU is one full core.", if self.sudo { 10 } else { 5 }))).into_any_element()
    }

    // ------------------------------------------------------------ stacks tab

    fn render_stacks(&mut self, t: &Theme, st: Vec<Stack>, cx: &mut Context<Self>) -> AnyElement {
        if !self.loaded {
            return v_flex().gap(px(8.)).children((0..3).map(|_| ui::skeleton(t, relative(1.).into(), 60.))).into_any_element();
        }
        if st.is_empty() {
            return ui::empty_state(t, "layers", "No compose stacks on this server.", "Containers made by docker compose are grouped here by their com.docker.compose.project label.", vec![]).into_any_element();
        }
        let no_compose = self.det.compose_v2.is_none();
        let rows: Vec<AnyElement> = st
            .iter()
            .map(|s| {
                let busy = self.busy.contains(&format!("stack:{}", s.project));
                let p = s.project.clone();
                let off = if s.swarm {
                    Some("Docker swarm manages this stack. Rigs shows it read-only.")
                } else if no_compose {
                    Some("The Compose plugin is not installed.")
                } else if !valid_project(&s.project) {
                    Some("Rigs cannot run compose on this project name.")
                } else {
                    None
                };
                let tone = if s.running == s.total { Tone::Success } else if s.running == 0 { Tone::Muted } else { Tone::Warn };
                let files = if s.config_files.is_empty() { "compose file unknown".to_owned() } else { s.config_files.join(", ") };
                let mut actions = h_flex().gap(px(2.)).items_center();
                if busy {
                    actions = actions.child(ui::spinner(SharedString::from(format!("sb-{p}")), 13., t.dim));
                } else if let Some(why) = off {
                    actions = actions.child(ui::icon_button(t, SharedString::from(format!("sl-{p}")), "lock", why, |_, _, _| {}).opacity(0.5));
                } else {
                    if s.running < s.total {
                        let (p2, can) = (p.clone(), !s.config_files.is_empty() && !s.working_dir.is_empty());
                        actions = actions.child(
                            ui::icon_button(t, SharedString::from(format!("su-{p}")), "play", if can { "Compose up (docker compose up -d)" } else { "Compose up needs the compose file path" }, |_, _, _| {})
                                .when(!can, |d| d.opacity(0.5))
                                .when(can, |d| d.on_click(cx.listener(move |v, _, window, cx| v.confirm_stack(p2.clone(), "up", window, cx)))),
                        );
                    }
                    if s.running > 0 {
                        let p2 = p.clone();
                        actions = actions.child(ui::icon_button(t, SharedString::from(format!("ss-{p}")), "square", "Stop stack", |_, _, _| {}).on_click(cx.listener(move |v, _, window, cx| v.confirm_stack(p2.clone(), "stop", window, cx))));
                    }
                    let p2 = p.clone();
                    actions = actions.child(ui::icon_button(t, SharedString::from(format!("sr-{p}")), "rotate-ccw", "Restart stack", |_, _, _| {}).on_click(cx.listener(move |v, _, window, cx| v.confirm_stack(p2.clone(), "restart", window, cx))));
                }
                let weak = cx.entity().downgrade();
                let mut items: MenuItems = vec![];
                let files2 = s.config_files.join("\n");
                if !files2.is_empty() {
                    items.push(("copy", "Copy compose file path".into(), false, Rc::new(move |_, cx: &mut App| copy(cx, files2.clone(), "Path"))));
                }
                let wd = s.working_dir.clone();
                if !wd.is_empty() {
                    items.push(("folder", "Copy working folder".into(), false, Rc::new(move |_, cx: &mut App| copy(cx, wd.clone(), "Path"))));
                }
                let cmd = format!("{}docker compose -p {} logs -f", if self.sudo { "sudo " } else { "" }, s.project);
                items.push(("terminal", "Copy logs command".into(), false, Rc::new(move |_, cx: &mut App| copy(cx, cmd.clone(), "Command"))));
                if off.is_none() && !busy {
                    let p2 = p.clone();
                    items.push(("trash-2", "Delete stack…".into(), true, Rc::new(move |window: &mut Window, cx: &mut App| {
                        let p = p2.clone();
                        let _ = weak.update(cx, |v, cx| v.confirm_stack(p, "down", window, cx));
                    })));
                }
                let tt = t.clone();
                let members: Vec<Container> = self.containers.iter().filter(|c| c.project == s.project).cloned().collect();
                let chips = h_flex().gap(px(6.)).flex_wrap().children(members.iter().map(|c| {
                    let color = match c.state.as_str() {
                        "running" if c.health.as_deref() == Some("unhealthy") => t.danger,
                        "running" => t.success,
                        "restarting" | "paused" => t.warn,
                        _ => t.dim,
                    };
                    let id = c.id.clone();
                    let hover = t.control_hover;
                    h_flex()
                        .id(SharedString::from(format!("sc-{}", c.short())))
                        .gap(px(5.))
                        .px(px(7.))
                        .py(px(2.))
                        .rounded(px(5.))
                        .bg(t.control)
                        .items_center()
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover))
                        .on_click(cx.listener(move |v, _, window, cx| v.open_drawer(id.clone(), DTab::Overview, window, cx)))
                        .child(ui::dot(color, 6.))
                        .child(div().text_size(px(11.5)).child(if c.service.is_empty() { c.name.clone() } else { c.service.clone() }))
                }));
                v_flex()
                    .px(px(14.))
                    .py(px(10.))
                    .gap(px(8.))
                    .child(
                        h_flex()
                            .gap(px(10.))
                            .items_center()
                            .child(ui::icon("layers", 15., t.accent))
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(h_flex().gap(px(8.)).items_center().child(div().text_size(px(13.5)).font_weight(FontWeight::SEMIBOLD).child(s.project.clone())).child(ui::pill(t, format!("{}/{} up", s.running, s.total), tone)).when(s.swarm, |d| d.child(ui::pill(t, "swarm", Tone::Muted))))
                                    .child(div().truncate().text_size(px(11.)).font_family(MONO).text_color(t.dim).child(format!("{} · {}", plural(s.services.len().max(s.total), "service", "services"), files))),
                            )
                            .child(actions)
                            .child(ui::menu(t, format!("smenu-{p}"), move |open| ui::icon_trigger(&tt, "ellipsis", open).into_any_element(), items)),
                    )
                    .child(div().pl(px(25.)).child(chips))
                    .into_any_element()
            })
            .collect();
        v_flex().gap(px(8.)).child(ui::card(t, rows)).child(ui::caption(t, "Stacks come from the com.docker.compose.project label. Compose up runs from the stack's working folder with its own compose files.")).into_any_element()
    }
}

fn engine_error(o: &Output) -> String {
    let all = format!("{}\n{}", o.stdout, o.stderr);
    all.lines().rev().find_map(|l| l.strip_prefix("==> error: ").map(str::to_owned)).unwrap_or_else(|| tail_text(o))
}

impl Render for DockerView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        if let Some(el) = self.render_gate(&t, cx) {
            return div().size_full().child(el).into_any_element();
        }
        self.render_running(&t, cx)
    }
}
