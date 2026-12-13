//! Overview (CtrlOps "Infra Details"): CPU, memory and root-disk gauges with
//! live history, load, every filesystem, network throughput, and the top
//! processes with Quit / Force Quit.

use super::{Ctx, is_visible, sudo_exec};
use crate::overlay;
use crate::theme::{MONO, Theme, alpha};
use crate::ui::{self, Tone};
use crate::workspace::Section;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::{h_flex, v_flex};
use std::collections::VecDeque;

const HISTORY: usize = 90;

const METRICS: &str = r#"S1=$(head -1 /proc/stat); N1=$(awk 'NR>2{rx+=$2;tx+=$10}END{print rx" "tx}' /proc/net/dev)
sleep 0.3
S2=$(head -1 /proc/stat); N2=$(awk 'NR>2{rx+=$2;tx+=$10}END{print rx" "tx}' /proc/net/dev)
echo "===CPU==="; printf '%s\n%s\n' "$S1" "$S2" | awk 'NR==1{t=0;for(i=2;i<=NF;i++)t+=$i;T1=t;I1=$5+$6}NR==2{t=0;for(i=2;i<=NF;i++)t+=$i;d=t-T1;di=$5+$6-I1;if(d>0)printf "%.1f\n",100*(d-di)/d;else print "0.0"}'
echo "===CORES==="; nproc 2>/dev/null || grep -c ^processor /proc/cpuinfo
echo "===LOAD==="; cut -d' ' -f1-3 /proc/loadavg
echo "===MEM==="; awk '/^(MemTotal|MemFree|MemAvailable|Buffers|Cached|SwapTotal|SwapFree):/{gsub(":","",$1);print $1, $2}' /proc/meminfo
echo "===NET==="; echo "$N1"; echo "$N2"
echo "===UPTIME==="; cut -d' ' -f1 /proc/uptime
echo "===FS==="; df -B1 -PT -x tmpfs -x devtmpfs -x squashfs -x overlay -x efivarfs 2>/dev/null | awk 'NR>1{print $1"\t"$2"\t"$3"\t"$4"\t"$5"\t"$7}'
echo "===PROC==="; ps -eo pid=,ppid=,user:32=,pcpu=,pmem=,rss=,comm= --sort=-pcpu 2>/dev/null | head -12"#;

const SELF_PROBE: &str = r#"echo "__SELF__$(id -un)"; p=$$; while [ -n "$p" ] && [ "$p" -gt 1 ] 2>/dev/null; do echo "__SELF__$p"; p=$(ps -o ppid= -p "$p" 2>/dev/null | tr -d ' '); done"#;

#[derive(Clone, Default)]
struct Mem {
    total: f64,
    free: f64,
    avail: f64,
    buffers: f64,
    cached: f64,
    swap_total: f64,
    swap_free: f64,
}

#[derive(Clone)]
struct Fs {
    device: String,
    kind: String,
    size: f64,
    used: f64,
    mount: String,
}

#[derive(Clone)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub user: String,
    pub cpu: f32,
    pub mem: f32,
    pub rss: f64,
    pub name: String,
}

pub struct OverviewView {
    ctx: Ctx,
    loaded: bool,
    error: Option<String>,
    cpu: f32,
    cores: u32,
    load: [f32; 3],
    mem: Mem,
    uptime: u64,
    fs: Vec<Fs>,
    procs: Vec<Proc>,
    net_rate: (f64, f64),
    cpu_hist: VecDeque<f32>,
    mem_hist: VecDeque<f32>,
    rx_hist: VecDeque<f32>,
    tx_hist: VecDeque<f32>,
    self_pids: Vec<u32>,
    self_user: String,
    fetching: bool,
    busy: Option<&'static str>,
    _poll: Task<()>,
}

impl OverviewView {
    pub fn new(ctx: Ctx, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let secs = crate::model::settings(cx).metrics_interval;
        let poll = crate::remote::every(cx, secs, |v: &mut Self, cx| {
            if is_visible(&v.ctx, Section::Overview, cx) {
                v.fetch(cx);
            }
        });
        let v = OverviewView {
            ctx,
            loaded: false,
            error: None,
            cpu: 0.,
            cores: 0,
            load: [0.; 3],
            mem: Mem::default(),
            uptime: 0,
            fs: vec![],
            procs: vec![],
            net_rate: (0., 0.),
            cpu_hist: VecDeque::new(),
            mem_hist: VecDeque::new(),
            rx_hist: VecDeque::new(),
            tx_hist: VecDeque::new(),
            self_pids: vec![],
            self_user: String::new(),
            fetching: false,
            busy: None,
            _poll: poll,
        };
        crate::remote::exec(cx, &v.ctx.session, SELF_PROBE, |v: &mut Self, out, _| {
            if let Ok(o) = out {
                let mut it = o.stdout.lines().filter_map(|l| l.trim().strip_prefix("__SELF__"));
                v.self_user = it.next().unwrap_or("").to_owned();
                v.self_pids = it.filter_map(|p| p.parse().ok()).collect();
            }
        })
        .detach();
        v
    }

    fn fetch(&mut self, cx: &mut Context<Self>) {
        if self.fetching {
            return;
        }
        self.fetching = true;
        crate::remote::exec(cx, &self.ctx.session, METRICS, |v: &mut Self, out, _| {
            v.fetching = false;
            match out {
                Ok(o) if o.stdout.contains("===CPU===") => {
                    v.parse(&o.stdout);
                    v.loaded = true;
                    v.error = None;
                }
                Ok(o) => v.error = Some(if o.stderr.trim().is_empty() { "The server returned no metrics.".into() } else { o.stderr.trim().to_owned() }),
                Err(e) => v.error = Some(format!("{e:#}")),
            }
        })
        .detach();
    }

    fn push(h: &mut VecDeque<f32>, v: f32) {
        if h.len() >= HISTORY {
            h.pop_front();
        }
        h.push_back(v);
    }

    fn parse(&mut self, out: &str) {
        let s = crate::remote::sections(out);
        let get = |k: &str| s.get(k).map(|x| x.as_str()).unwrap_or("");
        let raw: f32 = get("CPU").trim().parse().unwrap_or(0.);
        // Light smoothing, like CtrlOps (85% new, 15% previous).
        self.cpu = if self.loaded { raw * 0.85 + self.cpu * 0.15 } else { raw };
        self.cores = get("CORES").trim().parse().unwrap_or(1);
        let l: Vec<f32> = get("LOAD").split_whitespace().filter_map(|x| x.parse().ok()).collect();
        if l.len() == 3 {
            self.load = [l[0], l[1], l[2]];
        }
        let mut m = Mem::default();
        for line in get("MEM").lines() {
            let mut it = line.split_whitespace();
            let (Some(k), Some(v)) = (it.next(), it.next().and_then(|v| v.parse::<f64>().ok())) else { continue };
            let b = v * 1024.;
            match k {
                "MemTotal" => m.total = b,
                "MemFree" => m.free = b,
                "MemAvailable" => m.avail = b,
                "Buffers" => m.buffers = b,
                "Cached" => m.cached = b,
                "SwapTotal" => m.swap_total = b,
                "SwapFree" => m.swap_free = b,
                _ => {}
            }
        }
        self.mem = m;
        let net: Vec<Vec<f64>> = get("NET").lines().map(|l| l.split_whitespace().filter_map(|x| x.parse().ok()).collect()).collect();
        if net.len() == 2 && net[0].len() == 2 && net[1].len() == 2 {
            self.net_rate = (((net[1][0] - net[0][0]) / 0.3).max(0.), ((net[1][1] - net[0][1]) / 0.3).max(0.));
        }
        self.uptime = get("UPTIME").trim().parse::<f64>().unwrap_or(0.) as u64;
        self.fs = get("FS")
            .lines()
            .filter_map(|l| {
                let p: Vec<&str> = l.split('\t').collect();
                (p.len() == 6).then(|| Fs { device: p[0].into(), kind: p[1].into(), size: p[2].parse().unwrap_or(0.), used: p[3].parse().unwrap_or(0.), mount: p[5].into() })
            })
            .filter(|f| f.size > 0.)
            .collect();
        self.fs.sort_by(|a, b| (a.mount != "/").cmp(&(b.mount != "/")).then(a.mount.cmp(&b.mount)));
        self.procs = get("PROC")
            .lines()
            .filter_map(|l| {
                let p: Vec<&str> = l.split_whitespace().collect();
                if p.len() < 7 {
                    return None;
                }
                Some(Proc {
                    pid: p[0].parse().ok()?,
                    ppid: p[1].parse().unwrap_or(0),
                    user: p[2].into(),
                    cpu: p[3].parse().unwrap_or(0.),
                    mem: p[4].parse().unwrap_or(0.),
                    rss: p[5].parse::<f64>().unwrap_or(0.) * 1024.,
                    name: p[6..].join(" "),
                })
            })
            .filter(|p| p.name != "ps" && p.name != "head")
            .take(10)
            .collect();
        let mem_frac = self.mem_frac();
        let (rx, tx) = self.net_rate;
        Self::push(&mut self.cpu_hist, self.cpu / 100.);
        Self::push(&mut self.mem_hist, mem_frac);
        Self::push(&mut self.rx_hist, rx as f32);
        Self::push(&mut self.tx_hist, tx as f32);
    }

    fn mem_frac(&self) -> f32 {
        if self.mem.total > 0. { ((self.mem.total - self.mem.avail) / self.mem.total) as f32 } else { 0. }
    }

    fn root(&self) -> Option<&Fs> {
        self.fs.iter().find(|f| f.mount == "/").or(self.fs.first())
    }

    fn run_maintenance(&mut self, what: &'static str, cx: &mut Context<Self>) {
        let script = match what {
            "cache" => "sync; echo 3 > /proc/sys/vm/drop_caches && echo done",
            _ => {
                "find /var/log -type f \\( -name '*.gz' -o -regex '.*\\.[0-9]+' -o -name '*.old' \\) -mtime +2 -delete 2>/dev/null; \
                 journalctl --vacuum-time=3d >/dev/null 2>&1; \
                 find /tmp /var/tmp -mindepth 1 -maxdepth 1 -mtime +2 -exec rm -rf {} + 2>/dev/null; \
                 (command -v apt-get >/dev/null && apt-get clean) || (command -v dnf >/dev/null && dnf clean all >/dev/null) || (command -v yum >/dev/null && yum clean all >/dev/null); echo done"
            }
        };
        self.busy = Some(what);
        cx.notify();
        let before = self.root().map(|f| f.size - f.used).unwrap_or(0.);
        sudo_exec(cx, &self.ctx.session, script, move |v: &mut Self, out, cx| {
            v.busy = None;
            match out {
                Ok(o) if o.ok() => {
                    v.fetch(cx);
                    if what == "cache" {
                        overlay::ok(cx, "Buffer and page cache cleared");
                    } else {
                        let freed = v.root().map(|f| f.size - f.used).unwrap_or(0.) - before;
                        overlay::ok(cx, if freed > 1e6 { format!("Disk cleanup finished, about {} freed", ui::bytes(freed)) } else { "Disk cleanup finished".into() });
                    }
                }
                Ok(o) => overlay::err(cx, format!("Failed: {}", o.stderr.trim())),
                Err(e) => overlay::err(cx, format!("{e:#}")),
            }
        });
    }

    fn confirm_cleanup(&mut self, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        overlay::confirm(
            cx,
            "Clean up disk space?",
            "Deletes rotated and compressed logs older than 2 days, trims the systemd journal to 3 days, removes files in /tmp and /var/tmp untouched for 2 days, and clears the package cache. Runs with sudo.",
            None,
            "Clean up",
            true,
            move |_, cx| {
                let _ = weak.update(cx, |v, cx| v.run_maintenance("disk", cx));
            },
        );
    }

    fn open_alerts(&self, template: &str, window: &mut Window, cx: &mut Context<Self>) {
        super::alerts::engine::request_open(cx, self.ctx.server.id, template);
        let _ = self.ctx.workspace.update(cx, |w, cx| w.select(Section::Alerts, window, cx));
    }

    fn quit(&mut self, p: Proc, window: &mut Window, cx: &mut Context<Self>) {
        let (ctx, pids, user) = (self.ctx.clone(), self.self_pids.clone(), self.self_user.clone());
        let v = cx.new(|cx| QuitDialog::new(ctx, p, pids, user, window, cx));
        overlay::open_modal(cx, v.into());
    }

    fn card(&self, t: &Theme, id: &'static str, icon: &'static str, kicker: &str, title: &str, frac: f32, caption: &str, action: Option<AnyElement>, hist: Option<Vec<f32>>, footer: Vec<(String, String)>, bottom: AnyElement) -> impl IntoElement {
        let color = ui::load_color(t, frac);
        // Header, then gauge beside the key figures, then the trend, then a
        // bottom bar pinned to the card's base so side-by-side cards line up.
        v_flex()
            .id(id)
            .flex_1()
            .flex_basis(px(0.))
            .min_w(px(260.))
            .rounded(px(10.))
            .border_1()
            .border_color(t.subtle_border)
            .bg(t.card)
            .overflow_hidden()
            .child(
                h_flex()
                    .px(px(14.))
                    .pt(px(12.))
                    .gap(px(10.))
                    .items_center()
                    .child(div().size(px(26.)).flex_none().rounded(px(7.)).bg(alpha(color, 0.12)).flex().items_center().justify_center().child(ui::icon(icon, 13., color)))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_size(px(10.5)).font_weight(FontWeight::MEDIUM).text_color(t.dim).child(kicker.to_uppercase()))
                            .child(div().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).text_color(t.foreground).child(title.to_owned())),
                    )
                    .when_some(action, |d, a| d.child(a)),
            )
            .child(
                h_flex()
                    .px(px(14.))
                    .pt(px(12.))
                    .gap(px(16.))
                    .items_center()
                    .child(
                        div()
                            .relative()
                            .size(px(92.))
                            .flex_none()
                            .child(ui::gauge(t, frac, color, 92., 7.))
                            .child(
                                v_flex()
                                    .absolute()
                                    .inset_0()
                                    .items_center()
                                    .justify_center()
                                    .child(div().text_size(px(18.)).font_weight(FontWeight::SEMIBOLD).text_color(t.foreground).child(if self.loaded { format!("{:.1}%", frac * 100.) } else { "—".into() }))
                                    .child(div().text_size(px(10.)).text_color(t.dim).child(caption.to_owned())),
                            ),
                    )
                    .child(v_flex().flex_1().min_w_0().gap(px(6.)).children(footer.into_iter().map(|(k, v)| {
                        h_flex()
                            .gap(px(8.))
                            .justify_between()
                            .text_size(px(12.))
                            .child(div().flex_none().text_color(t.muted).child(k))
                            .child(div().min_w_0().truncate().font_family(MONO).text_color(t.foreground).child(v))
                    }))),
            )
            .child(div().px(px(14.)).pt(px(12.)).h(px(40.)).when_some(hist, |d, h| d.child(ui::sparkline(h, color, 0., 28.).into_any_element())))
            .child(div().mt_auto().px(px(14.)).py(px(8.)).border_t_1().border_color(t.subtle_border).child(bottom))
    }
}

impl Render for OverviewView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        if !self.loaded {
            if let Some(e) = &self.error {
                return super::page("overview")
                    .child(ui::empty_state(&t, "triangle-alert", "Couldn't read metrics", e.clone(), vec![ui::button("retry", "Try again").icon("refresh-cw").on_click(cx.listener(|v, _, _, cx| v.fetch(cx))).render(&t).into_any_element()]))
                    .into_any_element();
            }
            return super::page("overview")
                .child(
                    v_flex()
                        .gap(px(14.))
                        .child(h_flex().gap(px(12.)).children((0..3).map(|_| ui::skeleton(&t, relative(1.).into(), 232.).flex_1())))
                        .child(ui::skeleton(&t, relative(1.).into(), 240.)),
                )
                .into_any_element();
        }
        let m = &self.mem;
        let mem_frac = self.mem_frac();
        let root = self.root().cloned();
        let disk_frac = root.as_ref().map(|f| (f.used / f.size) as f32).unwrap_or(0.);
        let alert_btn = |id: &'static str, template: &'static str| {
            ui::button(id, "Set alert").icon("bell").small().on_click(cx.listener(move |v, _, window, cx| v.open_alerts(template, window, cx))).render(&t).into_any_element()
        };
        let load_frac = if self.cores > 0 { self.load[0] / self.cores as f32 } else { 0. };

        let cpu_card = self.card(
            &t,
            "cpu-card",
            "cpu",
            "Processor",
            "CPU Usage",
            self.cpu / 100.,
            "Load",
            None,
            Some(self.cpu_hist.iter().copied().collect()),
            vec![
                ("Cores".into(), self.cores.to_string()),
                ("Load".into(), format!("{:.2} {:.2} {:.2}", self.load[0], self.load[1], self.load[2])),
                ("Uptime".into(), ui::duration(self.uptime)),
            ],
            h_flex()
                .justify_between()
                .items_center()
                .child(ui::pill(&t, format!("{:.0}% of {} cores busy (1m)", load_frac * 100., self.cores), if load_frac > 1. { Tone::Danger } else if load_frac > 0.7 { Tone::Warn } else { Tone::Muted }))
                .child(alert_btn("cpu-alert", "cpu-usage"))
                .into_any_element(),
        );
        let ram_card = self.card(
            &t,
            "ram-card",
            "memory-stick",
            "Memory",
            "RAM Status",
            mem_frac,
            "Used",
            Some(
                ui::icon_button(&t, "drop-caches", if self.busy == Some("cache") { "loader-circle" } else { "eraser" }, "Clear buffer/page cache", |_, _, _| {})
                    .on_click(cx.listener(|v, _, _, cx| {
                        if v.busy.is_none() {
                            v.run_maintenance("cache", cx)
                        }
                    }))
                    .into_any_element(),
            ),
            Some(self.mem_hist.iter().copied().collect()),
            vec![
                ("Used".into(), format!("{} / {}", ui::bytes(m.total - m.avail), ui::bytes(m.total))),
                ("Buffers / cache".into(), ui::bytes(m.buffers + m.cached)),
                ("Swap".into(), if m.swap_total > 0. { format!("{} / {}", ui::bytes(m.swap_total - m.swap_free), ui::bytes(m.swap_total)) } else { "None".into() }),
            ],
            h_flex().items_center().child(div().text_size(px(11.)).text_color(t.dim).child(format!("{} available", ui::bytes(m.avail)))).child(div().flex_1()).child(alert_btn("mem-alert", "memory-usage")).into_any_element(),
        );
        let disk_card = self.card(
            &t,
            "disk-card",
            "hard-drive",
            "Storage",
            "Root Disk",
            disk_frac,
            "Used",
            Some(
                ui::icon_button(&t, "clean-disk", if self.busy == Some("disk") { "loader-circle" } else { "trash-2" }, "Clean up disk space (old logs, temp files, package cache)", |_, _, _| {})
                    .on_click(cx.listener(|v, _, _, cx| {
                        if v.busy.is_none() {
                            v.confirm_cleanup(cx)
                        }
                    }))
                    .into_any_element(),
            ),
            None,
            match &root {
                Some(f) => vec![("Used".into(), format!("{} / {}", ui::bytes(f.used), ui::bytes(f.size))), ("Device".into(), f.device.clone()), ("Type".into(), f.kind.clone())],
                None => vec![("Used".into(), "—".into())],
            },
            h_flex().items_center().child(div().text_size(px(11.)).text_color(t.dim).child(root.as_ref().map(|f| format!("{} free", ui::bytes(f.size - f.used))).unwrap_or_default())).child(div().flex_1()).child(alert_btn("disk-alert", "disk-usage")).into_any_element(),
        );

        // Network
        let max_rate = self.rx_hist.iter().chain(self.tx_hist.iter()).fold(1024f32, |a, b| a.max(*b));
        let norm = |h: &VecDeque<f32>| h.iter().map(|v| v / max_rate).collect::<Vec<_>>();
        let net = v_flex()
            .flex_1()
            .min_w(px(300.))
            .gap(px(10.))
            .p(px(14.))
            .rounded(px(10.))
            .border_1()
            .border_color(t.subtle_border)
            .bg(t.card)
            .child(ui::heading(&t, "Network", Some("All interfaces".into())))
            .child(
                h_flex()
                    .gap(px(18.))
                    .child(v_flex().child(div().text_size(px(11.)).text_color(t.dim).child("↓ Receiving")).child(div().text_size(px(16.)).font_weight(FontWeight::SEMIBOLD).text_color(t.accent).child(format!("{}/s", ui::bytes(self.net_rate.0)))))
                    .child(v_flex().child(div().text_size(px(11.)).text_color(t.dim).child("↑ Sending")).child(div().text_size(px(16.)).font_weight(FontWeight::SEMIBOLD).text_color(t.working).child(format!("{}/s", ui::bytes(self.net_rate.1))))),
            )
            .child(div().relative().w_full().h(px(56.)).child(div().absolute().inset_0().child(ui::sparkline(norm(&self.rx_hist), t.accent, 0., 56.))).child(div().absolute().inset_0().child(ui::sparkline(norm(&self.tx_hist), t.working, 0., 56.))));

        // Filesystems
        let fs_rows: Vec<AnyElement> = self
            .fs
            .iter()
            .map(|f| {
                let frac = (f.used / f.size) as f32;
                h_flex()
                    .px(px(14.))
                    .py(px(8.))
                    .gap(px(12.))
                    .items_center()
                    .child(div().w(px(130.)).truncate().text_size(px(12.5)).font_family(MONO).text_color(t.foreground).child(f.mount.clone()))
                    .child(div().flex_1().child(ui::meter(&t, frac, ui::load_color(&t, frac), 0.)))
                    .child(div().w(px(44.)).text_size(px(12.)).text_color(ui::load_color(&t, frac)).child(format!("{:.0}%", frac * 100.)))
                    .child(div().w(px(150.)).text_size(px(12.)).font_family(MONO).text_color(t.muted).child(format!("{} / {}", ui::bytes(f.used), ui::bytes(f.size))))
                    .into_any_element()
            })
            .collect();
        let fs_panel = v_flex().flex_1().min_w(px(300.)).gap(px(8.)).child(ui::heading(&t, "Filesystems", Some(format!("{} mounted", self.fs.len()).into()))).child(ui::card(&t, fs_rows));

        // Processes
        let header = h_flex()
            .px(px(14.))
            .py(px(8.))
            .gap(px(12.))
            .child(div().w(px(70.)).child(ui::th(&t, "PID")))
            .child(div().flex_1().child(ui::th(&t, "PROCESS")))
            .child(div().w(px(90.)).child(ui::th(&t, "USER")))
            .child(div().w(px(160.)).child(ui::th(&t, "CPU %")))
            .child(div().w(px(160.)).child(ui::th(&t, "MEMORY")))
            .child(div().w(px(36.)))
            .into_any_element();
        let mut rows = vec![header];
        for (i, p) in self.procs.iter().enumerate() {
            let protected = if p.pid == 1 {
                Some("PID 1 is the init system. Ending it would halt the server.")
            } else if p.pid == 2 || p.ppid == 2 {
                Some("Kernel threads are managed by the kernel.")
            } else if self.self_pids.contains(&p.pid) {
                Some("Part of your own SSH session. Ending it would drop this connection.")
            } else {
                None
            };
            let cpu_frac = (p.cpu / (100. * self.cores.max(1) as f32)).min(1.);
            let p2 = p.clone();
            let hover = t.row_hover;
            rows.push(
                h_flex()
                    .id(("proc", i))
                    .px(px(14.))
                    .py(px(7.))
                    .gap(px(12.))
                    .items_center()
                    .hover(move |s| s.bg(hover))
                    .child(div().w(px(70.)).text_size(px(12.)).font_family(MONO).text_color(t.muted).child(p.pid.to_string()))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(12.5)).font_weight(FontWeight::MEDIUM).child(p.name.clone()))
                    .child(div().w(px(90.)).truncate().text_size(px(12.)).text_color(t.muted).child(p.user.clone()))
                    .child(h_flex().w(px(160.)).gap(px(8.)).items_center().child(div().w(px(46.)).text_size(px(12.)).font_family(MONO).child(format!("{:.1}", p.cpu))).child(div().flex_1().child(ui::meter(&t, cpu_frac, t.accent, 0.))))
                    .child(h_flex().w(px(160.)).gap(px(8.)).items_center().child(div().w(px(64.)).text_size(px(12.)).font_family(MONO).child(ui::bytes(p.rss))).child(div().flex_1().child(ui::meter(&t, p.mem / 100., t.working, 0.))))
                    .child(div().w(px(36.)).child(match protected {
                        Some(why) => ui::icon_button(&t, ("q", i), "shield", why, |_, _, _| {}).opacity(0.5).into_any_element(),
                        None => ui::icon_button(&t, ("q", i), "circle-x", &format!("Quit {}", p.name), |_, _, _| {}).on_click(cx.listener(move |v, _, window, cx| v.quit(p2.clone(), window, cx))).into_any_element(),
                    }))
                    .into_any_element(),
            );
        }

        super::page("overview")
            .child(
                v_flex()
                    .gap(px(18.))
                    .child(ui::page_header(
                        &t,
                        "System Resources",
                        Some(format!("Live, every {}s", crate::model::settings(cx).metrics_interval).into()),
                        vec![
                            ui::button("refresh", "Refresh").icon("refresh-cw").loading(self.fetching).on_click(cx.listener(|v, _, _, cx| v.fetch(cx))).render(&t).into_any_element(),
                        ],
                    ))
                    .when_some(self.error.clone(), |d, e| d.child(ui::notice(&t, Tone::Warn, "wifi-off", format!("Last refresh failed: {e}"), None)))
                    .child(h_flex().flex_wrap().gap(px(14.)).items_stretch().child(cpu_card).child(ram_card).child(disk_card))
                    .child(h_flex().flex_wrap().gap(px(14.)).items_start().child(fs_panel).child(net))
                    .child(v_flex().gap(px(8.)).child(ui::heading(&t, "Top Processes", Some("By CPU. 100% is one full core.".into()))).child(ui::card(&t, rows))),
            )
            .into_any_element()
    }
}

// ---- Quit dialog ----

#[derive(Clone, PartialEq)]
enum QPhase {
    Confirm,
    Working,
    StillRunning,
}

pub struct QuitDialog {
    ctx: Ctx,
    proc_: Proc,
    self_pids: Vec<u32>,
    self_user: String,
    command: Option<String>,
    children: Vec<(u32, String)>,
    include_children: bool,
    phase: QPhase,
}

impl QuitDialog {
    fn new(ctx: Ctx, proc_: Proc, self_pids: Vec<u32>, self_user: String, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let pid = proc_.pid;
        let script = "ps -eo pid=,ppid=,args= 2>/dev/null";
        let selfp = self_pids.clone();
        crate::remote::exec(cx, &ctx.session, script, move |d: &mut Self, out, _| {
            let Ok(o) = out else { return };
            let rows: Vec<(u32, u32, String)> = o
                .stdout
                .lines()
                .filter_map(|l| {
                    let l = l.trim_start();
                    let (a, rest) = l.split_once(char::is_whitespace)?;
                    let rest = rest.trim_start();
                    let (b, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
                    Some((a.parse().ok()?, b.parse().ok()?, args.trim().to_owned()))
                })
                .collect();
            d.command = rows.iter().find(|r| r.0 == pid).map(|r| r.2.clone());
            let mut queue = vec![pid];
            let mut kids = vec![];
            while let Some(p) = queue.pop() {
                for r in rows.iter().filter(|r| r.1 == p && r.0 > 2 && !selfp.contains(&r.0)) {
                    kids.push((r.0, r.2.chars().take(60).collect()));
                    queue.push(r.0);
                }
            }
            d.children = kids;
        })
        .detach();
        QuitDialog { ctx, proc_, self_pids, self_user, command: None, children: vec![], include_children: true, phase: QPhase::Confirm }
    }

    fn pids(&self) -> Vec<u32> {
        let mut v = vec![self.proc_.pid];
        if self.include_children {
            v.extend(self.children.iter().map(|c| c.0));
        }
        v.retain(|p| *p > 2 && !self.self_pids.contains(p));
        v
    }

    fn signal(&mut self, sig: &'static str, cx: &mut Context<Self>) {
        let pids = self.pids().iter().map(|p| p.to_string()).collect::<Vec<_>>().join(" ");
        let wait = if sig == "TERM" { 6 } else { 3 };
        let check = format!("for i in $(seq {wait}); do alive=''; for p in {pids}; do s=$(awk '{{print $3}}' /proc/$p/stat 2>/dev/null); [ -n \"$s\" ] && [ \"$s\" != Z ] && alive=\"$alive $p\"; done; [ -z \"$alive\" ] && break; sleep 0.5; done; echo \"__ALIVE__$alive\"");
        let mine = self.proc_.user == self.self_user;
        self.phase = QPhase::Working;
        cx.notify();
        let label = self.proc_.name.clone();
        let pid = self.proc_.pid;
        let nkids = if self.include_children { self.children.len() } else { 0 };
        let done = move |d: &mut Self, out: anyhow::Result<crate::ssh::Output>, cx: &mut Context<Self>| match out {
            Ok(o) if o.stdout.contains("__ALIVE__") => {
                let alive = o.stdout.split("__ALIVE__").nth(1).unwrap_or("").trim().to_owned();
                if alive.is_empty() {
                    overlay::close_modal(cx);
                    overlay::ok(cx, if nkids > 0 { format!("{label} (PID {pid}) and {nkids} child processes ended") } else { format!("{label} (PID {pid}) ended") });
                } else if sig == "TERM" {
                    d.phase = QPhase::StillRunning;
                } else {
                    overlay::close_modal(cx);
                    overlay::err(cx, format!("Still running after SIGKILL: PID {alive}"));
                }
            }
            Ok(o) => {
                d.phase = QPhase::Confirm;
                overlay::err(cx, format!("Couldn't signal {label}: {}", o.stderr.trim()));
            }
            Err(e) => {
                d.phase = QPhase::Confirm;
                overlay::err(cx, format!("{e:#}"));
            }
        };
        if mine {
            let script = format!("kill -{sig} {pids} 2>&1 | grep -v 'No such process' >&2; {check}");
            let s = self.ctx.session.clone();
            let sudo_script = format!("kill -{sig} {pids} 2>/dev/null; {check}");
            crate::remote::run(cx, move || s.exec(&script), move |d: &mut Self, out, cx| {
                // Permission denied on a process we thought was ours: retry with sudo.
                if matches!(&out, Ok(o) if o.stderr.to_lowercase().contains("not permitted")) {
                    sudo_exec(cx, &d.ctx.session.clone(), sudo_script, done);
                } else {
                    done(d, out, cx);
                }
            })
            .detach();
        } else {
            sudo_exec(cx, &self.ctx.session.clone(), format!("kill -{sig} {pids} 2>/dev/null; {check}"), done);
        }
    }
}

impl Render for QuitDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let p = &self.proc_;
        let working = self.phase == QPhase::Working;
        let body = v_flex()
            .gap(px(12.))
            .child(div().text_size(px(12.)).text_color(t.muted).child(format!("Owner: {} · CPU {:.1}% · Memory {:.1}%", p.user, p.cpu, p.mem)))
            .when_some(self.command.clone(), |d, c| d.child(ui::code_block(&t, "cmdline", c.chars().take(300).collect::<String>())))
            .when(self.phase == QPhase::StillRunning, |d| {
                d.child(ui::notice(&t, Tone::Warn, "triangle-alert", "Still running after 3 seconds. It ignored SIGTERM or is taking a while to shut down. Force Quit ends it immediately, without cleanup.", None))
            })
            .when(self.phase != QPhase::StillRunning, |d| {
                d.child(div().text_size(px(12.5)).text_color(t.foreground).child("Quit sends SIGTERM: the process shuts itself down cleanly, flushing writes and closing connections."))
                    .child(div().text_size(px(12.5)).text_color(t.foreground).child("Force Quit sends SIGKILL: the kernel ends it at once. Nothing is flushed; in-flight work is lost."))
            })
            .when(!self.children.is_empty(), |d| {
                let n = self.children.len();
                d.child(
                    v_flex()
                        .gap(px(6.))
                        .child(
                            h_flex()
                                .id("kids")
                                .gap(px(8.))
                                .items_center()
                                .cursor_pointer()
                                .on_click(cx.listener(|d, _, _, cx| {
                                    d.include_children = !d.include_children;
                                    cx.notify();
                                }))
                                .child(ui::icon(if self.include_children { "square-check" } else { "square" }, 14., if self.include_children { t.accent } else { t.dim }))
                                .child(div().text_size(px(12.5)).child(format!("Also quit its {n} child process{}", if n == 1 { "" } else { "es" }))),
                        )
                        .children(self.children.iter().take(6).map(|(pid, a)| div().pl(px(22.)).text_size(px(11.5)).font_family(MONO).text_color(t.dim).child(format!("{pid} · {a}"))))
                        .when(n > 6, |d| d.child(div().pl(px(22.)).text_size(px(11.5)).text_color(t.dim).child(format!("…and {} more", n - 6))))
                        .when(!self.include_children, |d| d.child(div().text_size(px(11.5)).text_color(t.muted).child("The child processes will keep running, re-parented to init. Anything they hold (a port, a lock file) stays held."))),
                )
            })
            .when(p.user != self.self_user && !self.self_user.is_empty(), |d| d.child(div().text_size(px(12.)).text_color(t.warn).child(format!("Owned by {}: ending it needs sudo on this server.", p.user))))
            .when(self.self_pids.is_empty(), |d| d.child(ui::notice(&t, Tone::Warn, "triangle-alert", "This server's own session PIDs could not be read, so Rigs can't confirm this isn't your SSH connection.", None)));
        let mut footer = vec![ui::button("q-cancel", "Cancel").disabled(working).on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element()];
        footer.push(ui::button("q-kill", "Force Quit").kind(ui::Kind::Danger).disabled(working).on_click(cx.listener(|d, _, _, cx| d.signal("KILL", cx))).render(&t).into_any_element());
        if self.phase != QPhase::StillRunning {
            footer.push(ui::primary("q-term", "Quit").loading(working).on_click(cx.listener(|d, _, _, cx| d.signal("TERM", cx))).render(&t).into_any_element());
        }
        overlay::frame(&t, format!("Quit “{}” (PID {})?", p.name, p.pid), 500., body, footer)
    }
}
