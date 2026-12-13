//! Craftit: the apps a CraftIt server runs. Each release is a systemd unit
//! (`sy-<instance>-<app>-r<n>-<id>.service`) running as the app's own user,
//! with its files in `/var/lib/craftit/projects/<app>/`.
//!
//! Read-only. CPU and memory come from systemd every few seconds (no sudo);
//! storage and SQLite sizes from the data folders every minute (sudo). Apps
//! are deployed, restarted and deleted from CraftIt itself, never from here.

use super::logs::{Level, detect_level, strip_ansi};
use super::{Ctx, is_visible, sudo_exec};
use crate::overlay;
use crate::remote;
use crate::ssh::{StreamHandle, sh_quote};
use crate::theme::{MONO, Theme};
use crate::ui::{self, Tone};
use crate::workspace::Section;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::input::{InputEvent, InputState};
use gpui_base::{h_flex, v_flex};
use std::collections::{HashMap, VecDeque};
use std::time::Duration;

const LIVE_SECS: u64 = 5;
const SIZE_SECS: i64 = 60;
const HIST: usize = 60;

/// Every loaded CraftIt unit plus the clock, core count and RAM. No sudo.
const LIVE: &str = r#"echo "@@NOW|$(cut -d' ' -f1 /proc/uptime)|$(date +%s%N)|$(nproc)|$(awk '/MemTotal/{print $2*1024}' /proc/meminfo)"
systemctl show 'sy-*' craftit.service --type=service -p Id,Description,ActiveState,SubState,CPUUsageNSec,MemoryCurrent,MemoryMax,ActiveEnterTimestampMonotonic,MainPID,User,NRestarts 2>/dev/null"#;

/// Sizes of every app's folders and SQLite files. Needs root: the folders
/// belong to each app's user. Only the PORT line of each env file is read.
const SIZES: &str = r#"R=/var/lib/craftit
cd "$R/projects" 2>/dev/null || { echo "@@NOROOT"; exit 0; }
df -B1 --output=size,avail "$R" | tail -1 | awk '{print "@@DF|"$1"|"$2}'
DU=$(du -b -d 3 "$R" 2>/dev/null)
sz() { printf '%s\n' "$DU" | awk -F'\t' -v p="$1" '$2==p{print $1; exit}'; }
echo "@@TOTAL|$(sz "$R")"
for f in craftit.db craftit.db-wal; do [ -f "$R/$f" ] && echo "@@PLAT|$f|$(stat -c %s "$R/$f")"; done
for x in build-cache builds; do [ -d "$R/$x" ] && echo "@@DIR|$x|$(sz "$R/$x")"; done
for p in */; do p=${p%/}
  d=$(sz "$R/projects/$p/data"); r=$(sz "$R/projects/$p/releases")
  n=$(ls -1 "$p/releases" 2>/dev/null | wc -l)
  port=$(grep -h '^PORT=' "$p"/run/*.env 2>/dev/null | head -1 | tr -dc 0-9)
  echo "@@P|$p|${d:-0}|${r:-0}|$n|$port"
  [ -d "$p/data" ] && find "$p/data" -maxdepth 4 -type f \( -name '*.db' -o -name '*.sqlite' -o -name '*.sqlite3' -o -name '*-wal' \) -not -path '*/.craftit/*' -printf "@@F|$p|%s|%T@|%P\n"
done
echo "@@END""#;

// ---- model ----

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Unit {
    pub id: String,
    pub app: String,
    pub release: u32,
    pub active: String,
    pub sub: String,
    pub user: String,
    pub pid: u32,
    pub restarts: u32,
    pub cpu_ns: Option<u64>,
    pub mem: Option<u64>,
    pub mem_max: Option<u64>,
    pub since_us: u64,
}

impl Unit {
    fn running(&self) -> bool {
        self.active == "active"
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Live {
    pub uptime: f64,
    pub wall_ns: u64,
    pub cores: u32,
    pub ram: u64,
    pub units: Vec<Unit>,
    pub platform: Option<Unit>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DbFile {
    pub path: String,
    pub size: u64,
    pub wal: u64,
    pub mtime: i64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Project {
    pub data: u64,
    pub releases: u64,
    pub n_releases: u32,
    pub port: Option<u16>,
    pub dbs: Vec<DbFile>,
}

impl Project {
    fn db_total(&self) -> u64 {
        self.dbs.iter().map(|d| d.size + d.wal).sum()
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sizes {
    pub projects: HashMap<String, Project>,
    pub disk: (u64, u64),
    pub total: u64,
    pub platform_db: u64,
    pub build_cache: u64,
    pub missing: bool,
}

/// One row: an app with its unit (if loaded) and its folder (once sized).
#[derive(Clone, Debug, Default)]
struct Row {
    name: String,
    unit: Option<Unit>,
    proj: Option<Project>,
    cpu: Option<f32>,
}

impl Row {
    fn running(&self) -> bool {
        self.unit.as_ref().is_some_and(Unit::running)
    }
    fn storage(&self) -> u64 {
        self.proj.as_ref().map(|p| p.data + p.releases).unwrap_or(0)
    }
}

fn opt_u64(v: &str) -> Option<u64> {
    v.trim().parse().ok().filter(|&n| n != u64::MAX)
}

pub fn parse_live(out: &str) -> Live {
    let mut live = Live::default();
    let mut cur: HashMap<&str, &str> = HashMap::new();
    let flush = |cur: &mut HashMap<&str, &str>, live: &mut Live| {
        if cur.is_empty() {
            return;
        }
        let g = |k: &str| cur.get(k).copied().unwrap_or("");
        let id = g("Id");
        let desc = g("Description");
        let mut u = Unit {
            id: id.to_owned(),
            active: g("ActiveState").to_owned(),
            sub: g("SubState").to_owned(),
            user: g("User").to_owned(),
            pid: g("MainPID").parse().unwrap_or(0),
            restarts: g("NRestarts").parse().unwrap_or(0),
            cpu_ns: opt_u64(g("CPUUsageNSec")),
            mem: opt_u64(g("MemoryCurrent")),
            mem_max: opt_u64(g("MemoryMax")),
            since_us: g("ActiveEnterTimestampMonotonic").parse().unwrap_or(0),
            ..Default::default()
        };
        if id == "craftit.service" {
            u.app = "craftit".into();
            live.platform = Some(u);
        } else if let Some(rest) = desc.strip_prefix("CraftIt ") {
            // "CraftIt <app> release #<n>"; builds and other units are skipped.
            if let Some((app, n)) = rest.rsplit_once(" release #") {
                if !app.contains(' ') {
                    u.app = app.to_owned();
                    u.release = n.trim().parse().unwrap_or(0);
                    live.units.push(u);
                }
            }
        }
        cur.clear();
    };
    for line in out.lines() {
        if let Some(rest) = line.strip_prefix("@@NOW|") {
            let f: Vec<&str> = rest.split('|').collect();
            live.uptime = f.first().and_then(|v| v.parse().ok()).unwrap_or(0.);
            live.wall_ns = f.get(1).and_then(|v| v.parse().ok()).unwrap_or(0);
            live.cores = f.get(2).and_then(|v| v.parse().ok()).unwrap_or(1).max(1);
            live.ram = f.get(3).and_then(|v| v.trim().parse::<f64>().ok()).unwrap_or(0.) as u64;
            continue;
        }
        if line.trim().is_empty() {
            flush(&mut cur, &mut live);
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            cur.insert(k, v);
        }
    }
    flush(&mut cur, &mut live);
    live
}

pub fn parse_sizes(out: &str) -> Sizes {
    let mut s = Sizes::default();
    let mut files: Vec<(String, String, u64, i64)> = vec![];
    for line in out.lines() {
        let f: Vec<&str> = line.splitn(6, '|').collect();
        let num = |i: usize| f.get(i).and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(0);
        match f[0] {
            "@@NOROOT" => s.missing = true,
            "@@DF" => s.disk = (num(1), num(2)),
            "@@TOTAL" => s.total = num(1),
            "@@PLAT" => s.platform_db += num(2),
            "@@DIR" if f.get(1) == Some(&"build-cache") => s.build_cache = num(2),
            "@@P" if f.len() >= 5 => {
                let port = f.get(5).and_then(|v| v.trim().parse().ok());
                s.projects.insert(f[1].to_owned(), Project { data: num(2), releases: num(3), n_releases: num(4) as u32, port, dbs: vec![] });
            }
            "@@F" if f.len() >= 5 => {
                let mtime = f[3].split('.').next().and_then(|v| v.parse().ok()).unwrap_or(0);
                files.push((f[1].to_owned(), f[4].to_owned(), num(2), mtime));
            }
            _ => {}
        }
    }
    // Pair each database with its write-ahead log.
    for (proj, path, size, mtime) in &files {
        if path.ends_with("-wal") {
            continue;
        }
        let wal = files.iter().find(|(p, w, _, _)| p == proj && *w == format!("{path}-wal")).map(|f| f.2).unwrap_or(0);
        if let Some(p) = s.projects.get_mut(proj) {
            p.dbs.push(DbFile { path: path.clone(), size: *size, wal, mtime: *mtime });
        }
    }
    for p in s.projects.values_mut() {
        p.dbs.sort_by(|a, b| (b.size + b.wal).cmp(&(a.size + a.wal)));
    }
    s
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SortBy {
    Cpu,
    Memory,
    Storage,
    Database,
    Name,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Filter {
    All,
    Running,
    Stopped,
}

pub struct CraftitView {
    ctx: Ctx,
    live: Option<Live>,
    prev: HashMap<String, (u64, u64)>,
    cpu: HashMap<String, f32>,
    hist: HashMap<String, (VecDeque<f32>, VecDeque<f32>)>,
    sizes: Option<Sizes>,
    sizes_at: i64,
    sizes_loading: bool,
    sizes_error: Option<String>,
    live_error: Option<String>,
    fails: u32,
    in_flight: bool,
    sort: SortBy,
    filter: Filter,
    query: Entity<InputState>,
    drawer: Option<WeakEntity<Drawer>>,
    _sub: Subscription,
    _poll: Task<()>,
}

impl CraftitView {
    pub fn new(ctx: Ctx, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let query = ui::input(window, cx, "Search apps…", "");
        let sub = cx.subscribe(&query, |_: &mut Self, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        });
        let poll = remote::every(cx, LIVE_SECS, |v: &mut Self, cx| v.tick(cx));
        CraftitView {
            ctx,
            live: None,
            prev: HashMap::new(),
            cpu: HashMap::new(),
            hist: HashMap::new(),
            sizes: None,
            sizes_at: 0,
            sizes_loading: false,
            sizes_error: None,
            live_error: None,
            fails: 0,
            in_flight: false,
            sort: SortBy::Cpu,
            filter: Filter::All,
            query,
            drawer: None,
            _sub: sub,
            _poll: poll,
        }
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        // Back off after failures; skip while hidden (the drawer counts as shown).
        let drawer_open = self.drawer.as_ref().is_some_and(|d| d.upgrade().is_some());
        if !is_visible(&self.ctx, Section::Craftit, cx) && !drawer_open && self.live.is_some() {
            return;
        }
        if self.in_flight {
            return;
        }
        self.load_live(cx);
        if crate::store::now() - self.sizes_at >= SIZE_SECS && !self.sizes_loading {
            self.load_sizes(cx);
        }
    }

    fn load_live(&mut self, cx: &mut Context<Self>) {
        if self.fails > 0 && self.fails % 4 != 0 {
            self.fails += 1;
            return;
        }
        self.in_flight = true;
        let s = self.ctx.session.clone();
        remote::run(cx, move || s.exec_timeout(LIVE, Duration::from_secs(20)), |v: &mut Self, out, cx| {
            v.in_flight = false;
            match out {
                Ok(o) => {
                    v.fails = 0;
                    v.live_error = None;
                    v.apply_live(parse_live(&o.stdout));
                }
                Err(e) => {
                    v.fails += 1;
                    v.live_error = Some(format!("{e:#}"));
                }
            }
            cx.notify();
        })
        .detach();
    }

    fn apply_live(&mut self, live: Live) {
        let cores = live.cores as f32;
        let mut seen = vec![];
        for u in live.units.iter().filter(|u| u.running()) {
            if let Some(ns) = u.cpu_ns {
                if let Some((pns, pwall)) = self.prev.get(&u.id) {
                    let dt = live.wall_ns.saturating_sub(*pwall) as f64;
                    if dt > 0. && ns >= *pns {
                        let frac = ((ns - pns) as f64 / dt) as f32;
                        self.cpu.insert(u.app.clone(), frac);
                        let h = self.hist.entry(u.app.clone()).or_default();
                        h.0.push_back(frac / cores);
                        h.1.push_back(u.mem.unwrap_or(0) as f32);
                        while h.0.len() > HIST {
                            h.0.pop_front();
                            h.1.pop_front();
                        }
                    }
                }
                self.prev.insert(u.id.clone(), (ns, live.wall_ns));
                seen.push(u.id.clone());
            }
        }
        if let Some(p) = &live.platform {
            if let Some(ns) = p.cpu_ns {
                if let Some((pns, pwall)) = self.prev.get(&p.id) {
                    let dt = live.wall_ns.saturating_sub(*pwall) as f64;
                    if dt > 0. && ns >= *pns {
                        self.cpu.insert("\0craftit".into(), ((ns - pns) as f64 / dt) as f32);
                    }
                }
                self.prev.insert(p.id.clone(), (ns, live.wall_ns));
                seen.push(p.id.clone());
            }
        }
        self.prev.retain(|k, _| seen.contains(k));
        self.live = Some(live);
    }

    fn load_sizes(&mut self, cx: &mut Context<Self>) {
        self.sizes_loading = true;
        cx.notify();
        sudo_exec(cx, &self.ctx.session.clone(), SIZES, |v: &mut Self, out, cx| {
            v.sizes_loading = false;
            v.sizes_at = crate::store::now();
            match out {
                Ok(o) if o.stdout.contains("@@END") || o.stdout.contains("@@NOROOT") => {
                    v.sizes_error = None;
                    v.sizes = Some(parse_sizes(&o.stdout));
                }
                Ok(o) => v.sizes_error = Some(if o.stderr.trim().is_empty() { "The size scan stopped early.".into() } else { o.stderr.trim().to_owned() }),
                Err(e) => v.sizes_error = Some(format!("{e:#}")),
            }
            cx.notify();
        });
    }

    fn rows(&self) -> Vec<Row> {
        let mut by: HashMap<String, Row> = HashMap::new();
        if let Some(l) = &self.live {
            for u in &l.units {
                let r = by.entry(u.app.clone()).or_insert_with(|| Row { name: u.app.clone(), ..Default::default() });
                // During a deploy two releases overlap: prefer the running, newest one.
                let better = match &r.unit {
                    None => true,
                    Some(o) => (u.running(), u.release) > (o.running(), o.release),
                };
                if better {
                    r.unit = Some(u.clone());
                }
            }
        }
        if let Some(s) = &self.sizes {
            for (name, p) in &s.projects {
                by.entry(name.clone()).or_insert_with(|| Row { name: name.clone(), ..Default::default() }).proj = Some(p.clone());
            }
        }
        let mut rows: Vec<Row> = by
            .into_values()
            .map(|mut r| {
                r.cpu = r.unit.as_ref().filter(|u| u.running()).and_then(|_| self.cpu.get(&r.name).copied());
                r
            })
            .collect();
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        rows
    }

    fn open(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let parent = cx.entity().downgrade();
        let ctx = self.ctx.clone();
        let d = cx.new(|cx| Drawer::new(ctx, parent, name, window, cx));
        self.drawer = Some(d.downgrade());
        self.push_drawer_to(&d, cx);
        overlay::open_modal(cx, d.into());
    }

    fn push_drawer_to(&self, d: &Entity<Drawer>, cx: &mut Context<Self>) {
        let snap = self.snapshot(&d.read(cx).name);
        d.update(cx, |d, cx| {
            d.snap = snap;
            cx.notify();
        });
    }

    fn snapshot(&self, name: &str) -> Snap {
        let row = self.rows().into_iter().find(|r| r.name == name);
        Snap {
            row,
            hist: self.hist.get(name).map(|h| (h.0.iter().copied().collect(), h.1.iter().copied().collect())).unwrap_or_default(),
            cores: self.live.as_ref().map(|l| l.cores).unwrap_or(1),
            uptime: self.live.as_ref().map(|l| l.uptime).unwrap_or(0.),
        }
    }

    // ---- render ----

    fn tile(t: &Theme, label: &str, value: String, hint: String, icon: &'static str, color: Hsla) -> Div {
        ui::tile(t, icon, color, label, value, hint)
    }

    fn render_table(&self, t: &Theme, rows: &[Row], cores: u32, cx: &mut Context<Self>) -> AnyElement {
        let max_storage = rows.iter().map(Row::storage).max().unwrap_or(1).max(1) as f32;
        let sorted_by = self.sort;
        let head = |label: &'static str, w: f32, by: SortBy| {
            let active = sorted_by == by;
            h_flex()
                .id(label)
                .w(px(w))
                .flex_none()
                .justify_end()
                .gap(px(3.))
                .cursor_pointer()
                .child(ui::th(t, label).when(active, |d| d.text_color(t.foreground)))
                .when(active, |d| d.child(ui::icon("arrow-down", 10., t.foreground)))
                .on_click(cx.listener(move |v, _, _, cx| {
                    v.sort = by;
                    cx.notify();
                }))
        };
        let header = h_flex()
            .px(px(14.))
            .h(px(32.))
            .gap(px(12.))
            .items_center()
            .border_b_1()
            .border_color(t.subtle_border)
            .child(
                h_flex()
                    .id("h-app")
                    .flex_1()
                    .min_w(px(200.))
                    .gap(px(3.))
                    .cursor_pointer()
                    .child(ui::th(t, "APP").when(sorted_by == SortBy::Name, |d| d.text_color(t.foreground)))
                    .when(sorted_by == SortBy::Name, |d| d.child(ui::icon("arrow-down", 10., t.foreground)))
                    .on_click(cx.listener(|v, _, _, cx| {
                        v.sort = SortBy::Name;
                        cx.notify();
                    })),
            )
            .child(div().w(px(76.)).flex_none().child(ui::th(t, "STATE")))
            .child(head("CPU", 110., SortBy::Cpu))
            .child(head("MEMORY", 80., SortBy::Memory))
            .child(head("DATABASE", 84., SortBy::Database))
            .child(head("STORAGE", 150., SortBy::Storage))
            .child(div().w(px(14.)).flex_none());
        let body = rows.iter().enumerate().map(|(i, r)| {
            let u = r.unit.as_ref();
            let name = r.name.clone();
            let state = match u {
                Some(u) if u.running() => ui::pill(t, "running", Tone::Success),
                Some(u) if u.active == "failed" => ui::pill(t, "failed", Tone::Danger),
                Some(u) if u.active == "activating" || u.active == "reloading" => ui::pill(t, "starting", Tone::Accent),
                Some(u) => ui::pill(t, u.active.clone(), Tone::Muted),
                None => ui::pill(t, "stopped", Tone::Muted),
            };
            let mut meta = vec![];
            if let Some(u) = u {
                meta.push(format!("release #{}", u.release));
            }
            if let Some(p) = r.proj.as_ref().and_then(|p| p.port) {
                meta.push(format!(":{p}"));
            }
            if let Some(u) = u.filter(|u| u.running() && u.since_us > 0) {
                let up = self.live.as_ref().map(|l| l.uptime).unwrap_or(0.) - u.since_us as f64 / 1e6;
                if up > 0. {
                    meta.push(format!("up {}", ui::duration(up as u64)));
                }
            }
            if let Some(u) = u.filter(|u| u.restarts > 0) {
                meta.push(format!("{} restart{}", u.restarts, if u.restarts == 1 { "" } else { "s" }));
            }
            let cpu_cell: AnyElement = match r.cpu {
                Some(c) => {
                    let frac = c / cores as f32;
                    h_flex()
                        .gap(px(8.))
                        .items_center()
                        .justify_end()
                        .child(ui::meter(t, frac.clamp(0., 1.), ui::load_color(t, frac), 46.))
                        .child(div().w(px(46.)).text_align(TextAlign::Right).font_family(MONO).text_size(px(12.)).child(format!("{:.1}%", c * 100.)))
                        .into_any_element()
                }
                None if r.running() => div().font_family(MONO).text_size(px(12.)).text_color(t.dim).child("…").into_any_element(),
                None => div().font_family(MONO).text_size(px(12.)).text_color(t.dim).child("—").into_any_element(),
            };
            let mono = |s: String, dim: bool| div().font_family(MONO).text_size(px(12.)).text_color(if dim { t.dim } else { t.foreground }).child(s);
            let mem = u.filter(|u| u.running()).and_then(|u| u.mem).map(|m| mono(ui::bytes(m as f64), false)).unwrap_or_else(|| mono("—".into(), true));
            let db = match r.proj.as_ref() {
                Some(p) if !p.dbs.is_empty() => mono(ui::bytes(p.db_total() as f64), false),
                Some(_) => mono("none".into(), true),
                None => mono("…".into(), true),
            };
            let storage: AnyElement = match r.proj.as_ref() {
                Some(_) => {
                    let s = r.storage();
                    h_flex()
                        .gap(px(8.))
                        .items_center()
                        .justify_end()
                        .child(ui::meter(t, s as f32 / max_storage, t.accent, 60.))
                        .child(div().w(px(60.)).text_align(TextAlign::Right).font_family(MONO).text_size(px(12.)).child(ui::bytes(s as f64)))
                        .into_any_element()
                }
                None => mono("…".into(), true).into_any_element(),
            };
            h_flex()
                .id(("app", i))
                .w_full()
                .px(px(14.))
                .h(px(46.))
                .gap(px(12.))
                .items_center()
                .cursor_pointer()
                .when(i > 0, |d| d.border_t_1().border_color(t.subtle_border))
                .hover(|s| s.bg(t.hover))
                .on_click(cx.listener(move |v, _, window, cx| v.open(name.clone(), window, cx)))
                .child(
                    h_flex()
                        .flex_1()
                        .min_w(px(200.))
                        .gap(px(10.))
                        .items_center()
                        .child(ui::avatar(t, &r.name, 22.))
                        .child(
                            v_flex()
                                .min_w_0()
                                .child(div().text_size(px(13.)).font_weight(FontWeight::MEDIUM).truncate().child(r.name.clone()))
                                .child(div().text_size(px(11.)).font_family(MONO).text_color(t.dim).truncate().child(if meta.is_empty() { "no unit loaded".to_owned() } else { meta.join(" · ") })),
                        ),
                )
                .child(div().w(px(76.)).flex_none().flex().child(state))
                .child(div().w(px(110.)).flex_none().flex().justify_end().child(cpu_cell))
                .child(div().w(px(80.)).flex_none().flex().justify_end().child(mem))
                .child(div().w(px(84.)).flex_none().flex().justify_end().child(db))
                .child(div().w(px(150.)).flex_none().flex().justify_end().child(storage))
                .child(div().w(px(14.)).flex_none().child(ui::icon("chevron-right", 13., t.dim)))
                .into_any_element()
        });
        v_flex()
            .rounded(px(8.))
            .border_1()
            .border_color(t.subtle_border)
            .bg(t.card)
            .overflow_hidden()
            .child(header)
            .children(body)
            .into_any_element()
    }
}

impl Render for CraftitView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        if let Some(d) = self.drawer.as_ref().and_then(|d| d.upgrade()) {
            self.push_drawer_to(&d, cx);
        }
        let header = ui::page_header(
            &t,
            "Craftit",
            Some(match &self.live {
                Some(l) => format!("{} apps on this server · live every {LIVE_SECS}s · read-only, manage apps in CraftIt", l.units.iter().map(|u| &u.app).collect::<std::collections::HashSet<_>>().len()).into(),
                None => "The apps CraftIt runs here".into(),
            }),
            vec![ui::button("cr-refresh", "Refresh").icon("refresh-cw").loading(self.sizes_loading || self.in_flight).on_click(cx.listener(|v, _, _, cx| {
                v.fails = 0;
                v.load_live(cx);
                v.load_sizes(cx);
            }))
            .render(&t)
            .into_any_element()],
        );
        let Some(live) = self.live.clone() else {
            let body: AnyElement = match &self.live_error {
                Some(e) => ui::empty_state(&t, "triangle-alert", "Couldn't read CraftIt's apps", e.clone(), vec![ui::button("cr-retry", "Try again").on_click(cx.listener(|v, _, _, cx| {
                    v.fails = 0;
                    v.load_live(cx);
                }))
                .render(&t)
                .into_any_element()])
                .into_any_element(),
                None => v_flex()
                    .gap(px(10.))
                    .child(h_flex().gap(px(10.)).children((0..5).map(|_| ui::skeleton(&t, relative(1.).into(), 62.).flex_1())))
                    .children((0..8).map(|_| ui::skeleton(&t, relative(1.).into(), 42.)))
                    .into_any_element(),
            };
            return super::page("craftit").child(v_flex().gap(px(18.)).child(header).child(body)).into_any_element();
        };
        let all = self.rows();
        let running = all.iter().filter(|r| r.running()).count();
        let cores = live.cores;
        let cpu_sum: f32 = all.iter().filter_map(|r| r.cpu).sum();
        let mem_sum: u64 = all.iter().filter(|r| r.running()).filter_map(|r| r.unit.as_ref().and_then(|u| u.mem)).sum();
        let plat_cpu = self.cpu.get("\0craftit").copied();
        let plat_mem = live.platform.as_ref().and_then(|p| p.mem);
        let sizes = self.sizes.clone();
        let data_sum: u64 = all.iter().filter_map(|r| r.proj.as_ref()).map(|p| p.data).sum();
        let rel_sum: u64 = all.iter().filter_map(|r| r.proj.as_ref()).map(|p| p.releases).sum();
        let db_sum: u64 = all.iter().filter_map(|r| r.proj.as_ref()).map(Project::db_total).sum();
        let db_n: usize = all.iter().filter_map(|r| r.proj.as_ref()).map(|p| p.dbs.len()).sum();
        let tiles = h_flex()
            .gap(px(10.))
            .flex_wrap()
            .child(Self::tile(&t, "Apps", format!("{running} running"), format!("of {} · {} stopped", all.len(), all.len() - running), "boxes", t.success))
            .child(Self::tile(
                &t,
                "CPU",
                format!("{:.1}%", cpu_sum / cores as f32 * 100.),
                format!("of {cores} cores"),
                "cpu",
                ui::load_color(&t, cpu_sum / cores as f32),
            ))
            .child(Self::tile(
                &t,
                "Memory",
                ui::bytes(mem_sum as f64),
                format!("{:.0}% of RAM", if live.ram > 0 { mem_sum as f64 / live.ram as f64 * 100. } else { 0. }),
                "memory-stick",
                t.working,
            ))
            .child(Self::tile(
                &t,
                "Databases",
                if sizes.is_some() { ui::bytes(db_sum as f64) } else { "…".into() },
                if sizes.is_some() { format!("{db_n} SQLite files") } else { "Measuring…".into() },
                "database",
                t.accent,
            ))
            .child(Self::tile(
                &t,
                "Storage",
                if sizes.is_some() { ui::bytes((data_sum + rel_sum) as f64) } else { "…".into() },
                match &sizes {
                    Some(s) if s.disk.1 > 0 => format!("{} free on disk", ui::bytes(s.disk.1 as f64)),
                    Some(_) => format!("{} app data", ui::bytes(data_sum as f64)),
                    None => "Measuring…".into(),
                },
                "hard-drive",
                t.warn,
            ));
        let q = ui::value(&self.query, cx).to_lowercase();
        let mut rows: Vec<Row> = all
            .into_iter()
            .filter(|r| match self.filter {
                Filter::All => true,
                Filter::Running => r.running(),
                Filter::Stopped => !r.running(),
            })
            .filter(|r| q.is_empty() || r.name.to_lowercase().contains(&q))
            .collect();
        match self.sort {
            SortBy::Cpu => rows.sort_by(|a, b| b.cpu.unwrap_or(-1.).total_cmp(&a.cpu.unwrap_or(-1.)).then(a.name.cmp(&b.name))),
            SortBy::Memory => rows.sort_by_key(|r| std::cmp::Reverse(r.unit.as_ref().filter(|u| u.running()).and_then(|u| u.mem).unwrap_or(0))),
            SortBy::Storage => rows.sort_by_key(|r| std::cmp::Reverse(r.storage())),
            SortBy::Database => rows.sort_by_key(|r| std::cmp::Reverse(r.proj.as_ref().map(Project::db_total).unwrap_or(0))),
            SortBy::Name => {}
        }
        let weak = cx.entity().downgrade();
        let toolbar = h_flex()
            .gap(px(10.))
            .items_center()
            .child(div().w(px(240.)).child(ui::text_field(&t, "cr-q", &self.query)))
            .child(ui::segmented(&t, "cr-filter", &[(Filter::All, "All"), (Filter::Running, "Running"), (Filter::Stopped, "Stopped")], &self.filter, {
                let weak = weak.clone();
                move |f, _, cx| {
                    let _ = weak.update(cx, |v, cx| {
                        v.filter = f;
                        cx.notify();
                    });
                }
            }))
            .child(div().flex_1())
            .child(div().text_size(px(11.5)).text_color(t.dim).child(format!("{} shown · click a column to sort", rows.len())));
        let table: AnyElement = if rows.is_empty() {
            ui::empty_state(&t, "search", "No apps match", "Try another search or filter.", vec![]).into_any_element()
        } else {
            self.render_table(&t, &rows, cores, cx)
        };
        let footer = match (&self.sizes_error, &sizes) {
            (Some(e), _) => ui::notice(&t, Tone::Warn, "triangle-alert", format!("Sizes need sudo and couldn't be read: {e}"), None).into_any_element(),
            (None, Some(s)) if s.missing => ui::notice(&t, Tone::Warn, "info", "No /var/lib/craftit/projects folder on this server.", None).into_any_element(),
            (None, Some(s)) => div()
                .text_size(px(11.5))
                .text_color(t.dim)
                .child(format!(
                    "CraftIt itself: {} CPU · {} memory · craftit.db {}. Its folder holds {} in all ({} app data, {} releases, {} build cache). CPU is the share of one core. Storage is an app's data folder plus its kept releases; databases count SQLite files with their WAL. Sizes refresh every minute.",
                    plat_cpu.map(|c| format!("{:.1}%", c * 100.)).unwrap_or("—".into()),
                    plat_mem.map(|m| ui::bytes(m as f64)).unwrap_or("—".into()),
                    ui::bytes(s.platform_db as f64),
                    ui::bytes(s.total as f64),
                    ui::bytes(data_sum as f64),
                    ui::bytes(rel_sum as f64),
                    ui::bytes(s.build_cache as f64)
                ))
                .into_any_element(),
            (None, None) => div().text_size(px(11.5)).text_color(t.dim).child("Measuring folders and databases…").into_any_element(),
        };
        super::page("craftit")
            .child(v_flex().gap(px(16.)).child(header).child(tiles).child(toolbar).child(table).child(footer))
            .into_any_element()
    }
}

// ---- drawer ----

#[derive(Clone, Default)]
struct Snap {
    row: Option<Row>,
    hist: (Vec<f32>, Vec<f32>),
    cores: u32,
    uptime: f64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tab {
    Overview,
    Logs,
}

struct LogLine {
    time: String,
    text: String,
    level: Option<Level>,
}

pub struct Drawer {
    ctx: Ctx,
    _parent: WeakEntity<CraftitView>,
    name: String,
    snap: Snap,
    tab: Tab,
    lines: Vec<LogLine>,
    partial: String,
    visible: Vec<usize>,
    list: ListState,
    search: Entity<InputState>,
    stream: Option<StreamHandle>,
    following: bool,
    got_output: bool,
    stream_unit: String,
    _rx: Option<Task<()>>,
    _sub: Subscription,
}

impl Drawer {
    fn new(ctx: Ctx, parent: WeakEntity<CraftitView>, name: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = ui::input(window, cx, "Search logs…", "");
        let sub = cx.subscribe(&search, |d: &mut Self, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                d.refilter(cx);
                cx.notify();
            }
        });
        let list = ListState::new(0, ListAlignment::Top, px(300.));
        list.set_follow_mode(FollowMode::Tail);
        Drawer {
            ctx,
            _parent: parent,
            name,
            snap: Snap::default(),
            tab: Tab::Overview,
            lines: vec![],
            partial: String::new(),
            visible: vec![],
            list,
            search,
            stream: None,
            following: false,
            got_output: false,
            stream_unit: String::new(),
            _rx: None,
            _sub: sub,
        }
    }

    fn follow(&mut self, cx: &mut Context<Self>) {
        let Some(unit) = self.snap.row.as_ref().and_then(|r| r.unit.as_ref()).map(|u| u.id.clone()) else { return };
        self.stream.take();
        self._rx.take();
        self.lines.clear();
        self.partial.clear();
        self.got_output = false;
        self.stream_unit = unit.clone();
        self.refilter(cx);
        let cmd = format!("journalctl -u {} -n 300 -f -o short-iso --no-pager --no-hostname 2>&1", sh_quote(&unit));
        let (tx, rx) = async_channel::unbounded::<String>();
        let sudo = self.ctx.info.sudo != "no";
        match self.ctx.session.stream(&cmd, sudo, move |c| tx.send_blocking(c.to_owned()).is_ok()) {
            Ok(h) => self.stream = Some(h),
            Err(e) => {
                overlay::err(cx, format!("{e:#}"));
                return;
            }
        }
        self.following = true;
        self._rx = Some(cx.spawn(async move |this, cx| {
            while let Ok(mut chunk) = rx.recv().await {
                while let Ok(more) = rx.try_recv() {
                    chunk.push_str(&more);
                }
                if this
                    .update(cx, |d, cx| {
                        d.ingest(&chunk, cx);
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
                cx.background_executor().timer(Duration::from_millis(100)).await;
            }
            let _ = this.update(cx, |d, cx| {
                d.following = false;
                cx.notify();
            });
        }));
    }

    fn stop(&mut self) {
        self.stream.take();
        self._rx.take();
        self.following = false;
    }

    fn ingest(&mut self, text: &str, cx: &mut Context<Self>) {
        self.got_output = true;
        self.partial.push_str(&strip_ansi(text));
        let mut parts: Vec<String> = self.partial.split('\n').map(|s| s.trim_end_matches('\r').to_owned()).collect();
        self.partial = parts.pop().unwrap_or_default();
        for raw in parts {
            if raw.starts_with("-- ") || raw.trim().is_empty() {
                continue;
            }
            // "2026-12-13T20:53:22+0000 app[123]: message"
            let (time, rest) = match raw.split_once(' ') {
                Some((ts, rest)) if ts.len() >= 19 && ts.as_bytes()[10] == b'T' => (ts[11..19].to_owned(), rest),
                _ => (String::new(), raw.as_str()),
            };
            let text = match rest.split_once("]: ") {
                Some((ident, msg)) if !ident.contains(' ') => msg.to_owned(),
                _ => rest.to_owned(),
            };
            let level = detect_level(&text);
            self.lines.push(LogLine { time, text, level });
        }
        const CAP: usize = 5000;
        if self.lines.len() > CAP {
            self.lines.drain(..self.lines.len() - CAP);
        }
        self.refilter(cx);
    }

    fn refilter(&mut self, cx: &App) {
        let q = ui::value(&self.search, cx).to_lowercase();
        self.visible = (0..self.lines.len()).filter(|&i| q.is_empty() || self.lines[i].text.to_lowercase().contains(&q)).collect();
        self.list.reset(self.visible.len());
        self.list.set_follow_mode(FollowMode::Tail);
    }

    fn render_line(&self, ix: usize, t: &Theme) -> AnyElement {
        let Some(l) = self.visible.get(ix).and_then(|&i| self.lines.get(i)) else { return div().into_any_element() };
        let color = match l.level {
            Some(Level::Err) => t.danger,
            Some(Level::Wrn) => t.warn,
            _ => t.foreground,
        };
        h_flex()
            .px(px(10.))
            .gap(px(10.))
            .items_start()
            .font_family(MONO)
            .text_size(px(12.))
            .line_height(px(18.))
            .child(div().w(px(58.)).flex_none().text_color(t.dim).child(l.time.clone()))
            .child(div().flex_1().min_w_0().text_color(color).child(l.text.clone()))
            .into_any_element()
    }
}

impl Render for Drawer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let size = window.viewport_size();
        let close = ui::button("cd-close", "Close").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element();
        let Some(row) = self.snap.row.clone() else {
            return overlay::frame(&t, self.name.clone(), 520., div().text_size(px(12.5)).text_color(t.muted).child("Loading…"), vec![close]);
        };
        let unit = row.unit.clone();
        let running = row.running();
        // Restart the log stream if a deploy swapped the unit under us.
        if self.following && unit.as_ref().is_some_and(|u| u.id != self.stream_unit) {
            self.follow(cx);
        }
        let tabs = ui::segmented(&t, "cd-tab", &[(Tab::Overview, "Overview"), (Tab::Logs, "Logs")], &self.tab, {
            let e = cx.entity().downgrade();
            move |v, _, cx| {
                let _ = e.update(cx, |d, cx| {
                    d.tab = v;
                    if v == Tab::Logs && !d.following && d.lines.is_empty() {
                        d.follow(cx);
                    }
                    cx.notify();
                });
            }
        });
        let state = if running { ui::pill(&t, "running", Tone::Success) } else if unit.as_ref().is_some_and(|u| u.active == "failed") { ui::pill(&t, "failed", Tone::Danger) } else { ui::pill(&t, "stopped", Tone::Muted) };
        let sub = match &unit {
            Some(u) => format!("release #{} · user {} · pid {}", u.release, u.user, if u.pid > 0 { u.pid.to_string() } else { "—".into() }),
            None => "No unit loaded".into(),
        };
        let head = v_flex().gap(px(8.)).child(h_flex().gap(px(8.)).items_center().child(state).child(div().text_size(px(12.)).font_family(MONO).text_color(t.dim).child(sub))).child(tabs);
        let body: AnyElement = match self.tab {
            Tab::Overview => self.render_overview(&t, &row).into_any_element(),
            Tab::Logs => self.render_logs(&t, unit.is_some(), cx),
        };
        let w = (size.width.as_f32() * 0.8).clamp(640., 1100.);
        let h = (size.height.as_f32() * 0.76).max(420.);
        overlay::frame(&t, row.name.clone(), w, v_flex().h(px(h)).gap(px(12.)).child(head).child(body), vec![close])
    }
}

impl Drawer {
    fn render_overview(&self, t: &Theme, row: &Row) -> impl IntoElement {
        let s = &self.snap;
        let u = row.unit.as_ref();
        let tile = |label: &str, value: String, sub: String, spark: Option<(Vec<f32>, Hsla)>| {
            v_flex()
                .flex_1()
                .flex_basis(px(0.))
                .min_w(px(150.))
                .p(px(12.))
                .gap(px(4.))
                .rounded(px(8.))
                .border_1()
                .border_color(t.subtle_border)
                .bg(t.card)
                .child(div().text_size(px(10.5)).font_weight(FontWeight::MEDIUM).text_color(t.dim).child(label.to_uppercase()))
                .child(div().text_size(px(18.)).font_weight(FontWeight::SEMIBOLD).child(value))
                .child(div().text_size(px(11.)).text_color(t.dim).child(sub))
                .child(match spark {
                    Some((v, c)) if v.len() > 1 => ui::sparkline(ui::spark_scale(&v), c, 0., 26.).into_any_element(),
                    Some(_) => div().h(px(26.)).flex().items_end().text_size(px(10.5)).text_color(t.dim).child("History builds while this stays open").into_any_element(),
                    None => div().h(px(26.)).into_any_element(),
                })
        };
        let mem = u.filter(|u| u.running()).and_then(|u| u.mem);
        let mem_sub = match (mem, u.and_then(|u| u.mem_max)) {
            (Some(_), Some(max)) => format!("limit {}", ui::bytes(max as f64)),
            (Some(_), None) => "no limit".into(),
            _ => "not running".into(),
        };
        let p = row.proj.clone();
        let up = u.filter(|u| u.running() && u.since_us > 0).map(|u| s.uptime - u.since_us as f64 / 1e6).filter(|v| *v > 0.);
        let tiles = h_flex()
            .gap(px(10.))
            .flex_wrap()
            .items_stretch()
            .child(tile("CPU", row.cpu.map(|c| format!("{:.1}%", c * 100.)).unwrap_or("—".into()), format!("of one core · {} cores", s.cores), Some((s.hist.0.clone(), t.accent))))
            .child(tile("Memory", mem.map(|m| ui::bytes(m as f64)).unwrap_or("—".into()), mem_sub, Some((s.hist.1.clone(), t.working))))
            .child(tile("Database", p.as_ref().map(|p| ui::bytes(p.db_total() as f64)).unwrap_or("…".into()), p.as_ref().map(|p| format!("{} SQLite file{}", p.dbs.len(), if p.dbs.len() == 1 { "" } else { "s" })).unwrap_or_default(), None))
            .child(tile("Storage", p.as_ref().map(|p| ui::bytes((p.data + p.releases) as f64)).unwrap_or("…".into()), p.as_ref().map(|p| format!("data {} · releases {}", ui::bytes(p.data as f64), ui::bytes(p.releases as f64))).unwrap_or_default(), None));
        let mono = |v: String| div().text_size(px(12.)).font_family(MONO).child(v).into_any_element();
        let mut details: Vec<AnyElement> = vec![];
        if let Some(u) = u {
            details.push(ui::row(t, "Unit", None, Some(mono(u.id.clone()))).into_any_element());
            details.push(ui::row(t, "Runs as", None, Some(mono(u.user.clone()))).into_any_element());
            details.push(ui::row(t, "State", None, Some(mono(format!("{} ({})", u.active, u.sub)))).into_any_element());
            details.push(ui::row(t, "Uptime", None, Some(mono(up.map(|v| ui::duration(v as u64)).unwrap_or("—".into())))).into_any_element());
            details.push(ui::row(t, "Restarts", Some("By systemd since this release started".into()), Some(mono(u.restarts.to_string()))).into_any_element());
        }
        if let Some(port) = p.as_ref().and_then(|p| p.port) {
            details.push(ui::row(t, "Port", Some("Loopback only; Caddy proxies the app's domains to it".into()), Some(mono(format!("127.0.0.1:{port}")))).into_any_element());
        }
        details.push(ui::row(t, "Folder", None, Some(mono(format!("/var/lib/craftit/projects/{}", row.name)))).into_any_element());
        if let Some(p) = &p {
            details.push(ui::row(t, "Releases kept", None, Some(mono(format!("{} · {}", p.n_releases, ui::bytes(p.releases as f64))))).into_any_element());
        }
        let dbs: Vec<AnyElement> = match &p {
            Some(p) if !p.dbs.is_empty() => p
                .dbs
                .iter()
                .map(|d| {
                    h_flex()
                        .px(px(14.))
                        .py(px(9.))
                        .gap(px(12.))
                        .items_center()
                        .child(ui::icon("database", 14., t.dim))
                        .child(v_flex().flex_1().min_w_0().child(div().text_size(px(12.5)).font_family(MONO).truncate().child(d.path.clone())).child(div().text_size(px(11.)).text_color(t.dim).child(format!("changed {}", ui::ago(d.mtime)))))
                        .when(d.wal > 0, |e| e.child(div().text_size(px(11.)).font_family(MONO).text_color(t.dim).child(format!("WAL {}", ui::bytes(d.wal as f64)))))
                        .child(div().w(px(80.)).text_align(TextAlign::Right).text_size(px(12.5)).font_family(MONO).font_weight(FontWeight::MEDIUM).child(ui::bytes(d.size as f64)))
                        .into_any_element()
                })
                .collect(),
            Some(_) => vec![div().p(px(14.)).text_size(px(12.)).text_color(t.muted).child("No SQLite files in this app's data folder.").into_any_element()],
            None => vec![div().p(px(14.)).text_size(px(12.)).text_color(t.muted).child("Measuring…").into_any_element()],
        };
        v_flex()
            .id("cd-ov")
            .flex_1()
            .overflow_y_scroll()
            .gap(px(14.))
            .child(tiles)
            .child(ui::group(t, "Databases", dbs, Some("Sizes from the data folder; the WAL holds writes not yet merged into the main file.")))
            .child(ui::group(t, "Details", details, None))
    }

    fn render_logs(&mut self, t: &Theme, has_unit: bool, cx: &mut Context<Self>) -> AnyElement {
        if !has_unit {
            return ui::empty_state(t, "scroll-text", "No logs", "This app has no loaded unit, so journald has nothing current for it.", vec![]).into_any_element();
        }
        let this = cx.entity().downgrade();
        let tt = t.clone();
        let bar = h_flex()
            .gap(px(8.))
            .items_center()
            .child(div().w(px(260.)).child(ui::text_field(t, "cd-search", &self.search)))
            .child(div().flex_1())
            .child(if self.following {
                h_flex()
                    .gap(px(8.))
                    .items_center()
                    .child(h_flex().gap(px(5.)).items_center().child(ui::dot(t.success, 6.)).child(div().text_size(px(11.5)).text_color(t.muted).child("Live")))
                    .child(ui::button("cd-pause", "Pause").icon("pause").small().on_click(cx.listener(|d, _, _, cx| {
                        d.stop();
                        cx.notify();
                    })).render(t))
                    .into_any_element()
            } else {
                ui::button("cd-follow", "Follow").icon("play").small().on_click(cx.listener(|d, _, _, cx| d.follow(cx))).render(t).into_any_element()
            });
        let body: AnyElement = if self.following && !self.got_output {
            div().flex_1().flex().items_center().justify_center().child(h_flex().gap(px(8.)).items_center().child(ui::spinner("cd-load", 14., t.dim)).child(div().text_size(px(12.)).text_color(t.muted).child("Reading the journal…"))).into_any_element()
        } else if self.visible.is_empty() {
            div().flex_1().flex().items_center().justify_center().text_size(px(12.)).text_color(t.dim).child(if self.lines.is_empty() { "No log lines yet." } else { "No lines match." }).into_any_element()
        } else {
            list(self.list.clone(), move |ix, _, cx| match this.upgrade() {
                Some(e) => e.read(cx).render_line(ix, &tt),
                None => div().into_any_element(),
            })
            .flex_1()
            .py(px(6.))
            .into_any_element()
        };
        v_flex()
            .flex_1()
            .gap(px(10.))
            .child(bar)
            .child(v_flex().flex_1().rounded(px(8.)).border_1().border_color(t.subtle_border).bg(t.card).overflow_hidden().child(body))
            .child(div().text_size(px(11.)).text_color(t.dim).child("journalctl for this release's unit, last 300 lines then new ones as they come."))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_live, parse_sizes};

    #[test]
    fn live() {
        let out = "@@NOW|3400000.12|1765659000000000000|2|12000000000\n\
Id=sy-d013-abdullah-r9-mx7fglxr.service\nDescription=CraftIt abdullah release #9\nActiveState=active\nSubState=running\nCPUUsageNSec=46332504000\nMemoryCurrent=4296704\nMemoryMax=infinity\nActiveEnterTimestampMonotonic=3000000000000\nMainPID=4057758\nUser=syd013-15-abdullah\nNRestarts=0\n\n\
Id=sy-d013-build-abdullah-x.service\nDescription=CraftIt build for abdullah\nActiveState=active\n\n\
Id=craftit.service\nDescription=CraftIt\nActiveState=active\nCPUUsageNSec=1000\nMemoryCurrent=[not set]\n";
        let l = parse_live(out);
        assert_eq!(l.cores, 2);
        assert_eq!(l.units.len(), 1);
        let u = &l.units[0];
        assert_eq!((u.app.as_str(), u.release, u.pid), ("abdullah", 9, 4057758));
        assert_eq!(u.mem, Some(4296704));
        assert_eq!(u.mem_max, None);
        assert_eq!(l.platform.as_ref().and_then(|p| p.mem), None);
    }

    #[test]
    fn sizes() {
        let out = "@@DF|154000000000|140000000000\n@@TOTAL|9000\n@@PLAT|craftit.db|500\n@@PLAT|craftit.db-wal|20\n@@DIR|build-cache|700\n\
@@P|shop|380883064|1000|5|36483\n@@F|shop|350572544|1765600000.5|app.db\n@@F|shop|30244952|1765600001.1|app.db-wal\n@@P|empty|4096|0|0|\n@@END\n";
        let s = parse_sizes(out);
        assert_eq!(s.platform_db, 520);
        assert_eq!(s.build_cache, 700);
        let p = &s.projects["shop"];
        assert_eq!((p.port, p.n_releases), (Some(36483), 5));
        assert_eq!(p.dbs.len(), 1);
        assert_eq!(p.dbs[0].wal, 30244952);
        assert_eq!(p.db_total(), 350572544 + 30244952);
        assert_eq!(s.projects["empty"].port, None);
    }
}
