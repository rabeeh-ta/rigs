//! Docker: the container drawer (Overview, Logs, Stats, Inspect).

use super::*;
use super::super::logs::{Level, detect_level, is_continuation, strip_ansi};
use crate::ssh::{StreamHandle, sh_quote};
use serde_json::Value;

#[derive(Clone, Copy, PartialEq)]
pub enum DTab {
    Overview,
    Logs,
    Stats,
    Inspect,
}

#[derive(Clone)]
struct LogLine {
    text: SharedString,
    level: Option<Level>,
}

pub struct ContainerDrawer {
    ctx: Ctx,
    parent: WeakEntity<DockerView>,
    pub id: String,
    tab: DTab,
    sudo: bool,
    c: Option<Container>,
    stats: Option<Stats>,
    slim: Option<Slim>,
    hist: (Vec<f32>, Vec<f32>),
    inspect: Option<Value>,
    inspect_lines: Vec<SharedString>,
    inspect_err: Option<String>,
    inspect_key: String,
    inspecting: bool,
    show_env: bool,
    // logs
    lines: Vec<LogLine>,
    partial: String,
    list: ListState,
    following: bool,
    started: bool,
    n_lines: usize,
    timestamps: bool,
    query: Entity<InputState>,
    q: String,
    levels: HashSet<Level>,
    visible: Vec<usize>,
    stream: Option<StreamHandle>,
    _rx: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

impl ContainerDrawer {
    pub fn new(ctx: Ctx, parent: WeakEntity<DockerView>, id: String, tab: DTab, sudo: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let query = ui::input(window, cx, "Search logs…", "");
        let sub = cx.subscribe(&query, |d: &mut Self, input, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                d.q = ui::value(&input, cx).to_lowercase();
                d.refilter();
                cx.notify();
            }
        });
        let list = ListState::new(0, ListAlignment::Top, px(300.));
        list.set_follow_mode(FollowMode::Tail);
        ContainerDrawer {
            ctx,
            parent,
            id,
            tab,
            sudo,
            c: None,
            stats: None,
            slim: None,
            hist: (vec![], vec![]),
            inspect: None,
            inspect_lines: vec![],
            inspect_err: None,
            inspect_key: String::new(),
            inspecting: false,
            show_env: false,
            lines: vec![],
            partial: String::new(),
            list,
            following: false,
            started: false,
            n_lines: 200,
            timestamps: true,
            query,
            q: String::new(),
            levels: HashSet::new(),
            visible: vec![],
            stream: None,
            _rx: None,
            _subs: vec![sub],
        }
    }

    pub fn refresh(&mut self, c: Option<Container>, stats: Option<Stats>, slim: Option<Slim>, hist: (Vec<f32>, Vec<f32>), sudo: bool, cx: &mut Context<Self>) {
        let was_running = self.c.as_ref().is_some_and(|c| c.state == "running");
        self.sudo = sudo;
        self.c = c;
        self.stats = stats;
        self.hist = hist;
        let key = format!("{}|{}", self.c.as_ref().map(|c| c.state.clone()).unwrap_or_default(), slim.as_ref().map(|s| s.started_at.clone()).unwrap_or_default());
        self.slim = slim;
        if self.c.is_some() && key != self.inspect_key {
            self.inspect_key = key;
            self.load_inspect(cx);
        }
        let running = self.c.as_ref().is_some_and(|c| c.state == "running");
        if !self.started && self.c.is_some() {
            self.started = true;
            self.follow(cx);
        } else if running && !was_running && !self.following && self.c.is_some() {
            // The container came back: reopen the stream.
            self.follow(cx);
        }
        cx.notify();
    }

    fn load_inspect(&mut self, cx: &mut Context<Self>) {
        if self.inspecting {
            return;
        }
        self.inspecting = true;
        let script = format!("{PATHFIX}\ndocker container inspect --format '{{{{json .}}}}' -- {} 2>&1", sh_quote(&self.id));
        dexec(cx, &self.ctx.session.clone(), self.sudo, script, |d: &mut Self, out, _| {
            d.inspecting = false;
            match out {
                Ok(o) if o.ok() => match serde_json::from_str::<Value>(o.stdout.trim()) {
                    Ok(v) => {
                        d.inspect_lines = serde_json::to_string_pretty(&v).unwrap_or_default().lines().map(|l| SharedString::from(l.to_owned())).collect();
                        d.inspect = Some(v);
                        d.inspect_err = None;
                    }
                    Err(e) => d.inspect_err = Some(format!("Could not read the inspect output: {e}")),
                },
                Ok(o) => d.inspect_err = Some(tail_text(&o)),
                Err(e) => d.inspect_err = Some(format!("{e:#}")),
            }
        });
    }

    // ---------------------------------------------------------------- logs

    fn follow(&mut self, cx: &mut Context<Self>) {
        self.stream.take();
        self._rx.take();
        self.lines.clear();
        self.partial.clear();
        self.refilter();
        let running = self.c.as_ref().is_some_and(|c| c.state == "running");
        let cmd = format!(
            "{PATHFIX}\ndocker container logs{} --tail {}{} -- {} 2>&1",
            if self.timestamps { " --timestamps" } else { "" },
            self.n_lines,
            if running { " --follow" } else { "" },
            sh_quote(&self.id)
        );
        let (tx, rx) = async_channel::unbounded::<String>();
        match self.ctx.session.stream(&cmd, self.sudo, move |c| tx.send_blocking(c.to_owned()).is_ok()) {
            Ok(h) => self.stream = Some(h),
            Err(e) => {
                overlay::err(cx, format!("Rigs cannot open the log stream: {e:#}"));
                return;
            }
        }
        self.following = running;
        self._rx = Some(cx.spawn(async move |this, cx| {
            while let Ok(mut chunk) = rx.recv().await {
                while let Ok(more) = rx.try_recv() {
                    chunk.push_str(&more);
                }
                if this.update(cx, |d, cx| {
                    d.ingest(&chunk);
                    cx.notify();
                }).is_err() {
                    break;
                }
                cx.background_executor().timer(Duration::from_millis(100)).await;
            }
            let _ = this.update(cx, |d, cx| {
                if !d.partial.is_empty() {
                    d.ingest("\n");
                }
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

    fn ingest(&mut self, text: &str) {
        self.partial.push_str(&strip_ansi(text));
        let mut parts: Vec<String> = self.partial.split('\n').map(|s| s.trim_end_matches('\r').to_owned()).collect();
        self.partial = parts.pop().unwrap_or_default();
        let mut prev = self.lines.last().and_then(|l| l.level);
        let start = self.lines.len();
        for raw in parts {
            let body = if self.timestamps { raw.split_once(' ').map(|(_, b)| b).unwrap_or(&raw) } else { &raw };
            let level = if is_continuation(body) { prev } else { detect_level(body) };
            prev = level;
            self.lines.push(LogLine { text: raw.into(), level });
        }
        if self.lines.len() > 8000 {
            self.lines.drain(..1500);
            self.refilter();
            return;
        }
        let before = self.visible.len();
        for i in start..self.lines.len() {
            if self.matches(&self.lines[i]) {
                self.visible.push(i);
            }
        }
        self.list.splice(before..before, self.visible.len() - before);
    }

    fn matches(&self, l: &LogLine) -> bool {
        (self.levels.is_empty() || l.level.is_some_and(|x| self.levels.contains(&x))) && (self.q.is_empty() || l.text.to_lowercase().contains(&self.q))
    }

    fn refilter(&mut self) {
        self.visible = (0..self.lines.len()).filter(|&i| self.matches(&self.lines[i])).collect();
        self.list.reset(self.visible.len());
        self.list.set_follow_mode(FollowMode::Tail);
    }

    fn render_line(&self, ix: usize, t: &Theme) -> AnyElement {
        let Some(l) = self.visible.get(ix).and_then(|&i| self.lines.get(i)) else { return div().into_any_element() };
        let warnish = matches!(l.level, Some(Level::Wrn) | Some(Level::Err));
        let (ts, body) = if self.timestamps {
            match l.text.split_once(' ') {
                Some((a, b)) if a.len() >= 20 && a.as_bytes()[4] == b'-' => (Some(a[11..19].to_owned()), b.to_owned()),
                _ => (None, l.text.to_string()),
            }
        } else {
            (None, l.text.to_string())
        };
        h_flex()
            .px(px(12.))
            .py(px(1.))
            .gap(px(10.))
            .items_start()
            .font_family(MONO)
            .text_size(px(12.))
            .line_height(px(18.))
            .when(warnish, |d| d.bg(alpha(l.level.unwrap().color(), 0.06)).border_l_2().border_color(alpha(l.level.unwrap().color(), 0.7)))
            .child(div().flex_none().w(px(26.)).text_size(px(10.5)).font_weight(FontWeight::SEMIBOLD).text_color(l.level.map(|x| x.color()).unwrap_or(t.dim)).child(l.level.map(|x| x.tag()).unwrap_or("")))
            .when_some(ts, |d, ts| d.child(div().flex_none().text_color(t.dim).child(ts)))
            .child(div().flex_1().min_w_0().text_color(t.terminal_foreground).child(body))
            .into_any_element()
    }

    fn act(&mut self, verb: Verb, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.id.clone();
        let _ = self.parent.update(cx, |v, cx| v.confirm_act(verb, vec![id], window, cx));
    }

    // ---------------------------------------------------------------- tabs

    fn render_overview(&self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let Some(v) = self.inspect.clone() else {
            return match &self.inspect_err {
                Some(e) => ui::notice(t, Tone::Danger, "circle-alert", format!("Could not inspect the container: {e}"), None).into_any_element(),
                None => v_flex().gap(px(8.)).children((0..5).map(|_| ui::skeleton(t, relative(1.).into(), 30.))).into_any_element(),
            };
        };
        let s = |p: &str| v.pointer(p).map(|x| match x {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        }).unwrap_or_default();
        let mono = |x: String| div().text_size(px(12.)).font_family(MONO).max_w(px(460.)).truncate().child(if x.is_empty() { "—".into() } else { x }).into_any_element();
        let row = |k: &str, val: AnyElement| ui::row(t, k.to_owned(), None, Some(val)).into_any_element();
        let cmd = {
            let ep: Vec<String> = v.pointer("/Config/Entrypoint").and_then(|x| x.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect()).unwrap_or_default();
            let c: Vec<String> = v.pointer("/Config/Cmd").and_then(|x| x.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect()).unwrap_or_default();
            [ep, c].concat().join(" ")
        };
        let mem_limit = v.pointer("/HostConfig/Memory").and_then(|x| x.as_f64()).unwrap_or(0.);
        let cpus = v.pointer("/HostConfig/NanoCpus").and_then(|x| x.as_f64()).unwrap_or(0.) / 1e9;
        let policy = s("/HostConfig/RestartPolicy/Name");
        let retries = v.pointer("/HostConfig/RestartPolicy/MaximumRetryCount").and_then(|x| x.as_i64()).unwrap_or(0);
        let health = v.pointer("/State/Health").map(|h| {
            let st = h.get("Status").and_then(|x| x.as_str()).unwrap_or("");
            let fails = h.get("FailingStreak").and_then(|x| x.as_i64()).unwrap_or(0);
            if fails > 0 { format!("{st} · {fails} failures in a row") } else { st.to_owned() }
        });
        let started = s("/State/StartedAt");
        let details = vec![
            row("ID", mono(self.id.chars().take(12).collect::<String>() + "…")),
            row("Image", mono(s("/Config/Image"))),
            row("Status", mono(format!("{} · exit {}{}", s("/State/Status"), s("/State/ExitCode"), if v.pointer("/State/OOMKilled").and_then(|x| x.as_bool()) == Some(true) { " · OOM killed" } else { "" }))),
            row("Created", mono(s("/Created").chars().take(19).collect::<String>().replace('T', " "))),
            row("Started", mono(if started.starts_with("0001") { String::new() } else { started.chars().take(19).collect::<String>().replace('T', " ") })),
            row("Restart policy", mono(if policy.is_empty() || policy == "no" { "no".into() } else if policy == "on-failure" && retries > 0 { format!("on-failure:{retries}") } else { policy })),
            row("Restarts", mono(s("/RestartCount"))),
            row("Health", mono(health.unwrap_or_else(|| "no health check".into()))),
            row("Command", mono(cmd)),
            row("Memory limit", mono(if mem_limit > 0. { ui::bytes(mem_limit) } else { "no limit".into() })),
            row("CPU limit", mono(if cpus > 0. { format!("{cpus:.2} CPUs") } else { "no limit".into() })),
        ];
        // Ports
        let mut ports: Vec<AnyElement> = vec![];
        if let Some(map) = v.pointer("/NetworkSettings/Ports").and_then(|x| x.as_object()) {
            for (cport, binds) in map {
                let host = binds.as_array().map(|a| a.iter().map(|b| format!("{}:{}", b.get("HostIp").and_then(|x| x.as_str()).unwrap_or(""), b.get("HostPort").and_then(|x| x.as_str()).unwrap_or(""))).collect::<Vec<_>>().join(", ")).unwrap_or_default();
                ports.push(row(cport, mono(if host.is_empty() { "not published".into() } else { host })));
            }
        }
        // Networks
        let mut nets: Vec<AnyElement> = vec![];
        if let Some(map) = v.pointer("/NetworkSettings/Networks").and_then(|x| x.as_object()) {
            for (name, n) in map {
                let g = |k: &str| n.get(k).and_then(|x| x.as_str()).unwrap_or("").to_owned();
                nets.push(row(name, mono(format!("IP {} · gateway {} · MAC {}", or_dash(g("IPAddress")), or_dash(g("Gateway")), or_dash(g("MacAddress"))))));
            }
        }
        // Mounts
        let mut mounts: Vec<AnyElement> = vec![];
        if let Some(arr) = v.pointer("/Mounts").and_then(|x| x.as_array()) {
            for m in arr {
                let g = |k: &str| m.get(k).and_then(|x| x.as_str()).unwrap_or("").to_owned();
                let src = if g("Type") == "volume" { g("Name") } else { g("Source") };
                let rw = if m.get("RW").and_then(|x| x.as_bool()) == Some(false) { "ro" } else { "rw" };
                mounts.push(row(&g("Destination"), mono(format!("{} {src} · {rw}", g("Type")))));
            }
        }
        // Env
        let env: Vec<(String, String)> = v.pointer("/Config/Env").and_then(|x| x.as_array()).map(|a| a.iter().filter_map(|x| x.as_str()).map(|e| e.split_once('=').map(|(k, v)| (k.to_owned(), v.to_owned())).unwrap_or((e.to_owned(), String::new()))).collect()).unwrap_or_default();
        let show = self.show_env;
        let env_rows: Vec<AnyElement> = env
            .iter()
            .map(|(k, val)| {
                let shown = if show { val.clone() } else if val.is_empty() { String::new() } else { "••••••".into() };
                h_flex().px(px(14.)).py(px(6.)).gap(px(12.)).child(div().w(px(220.)).flex_none().truncate().text_size(px(12.)).font_family(MONO).text_color(t.muted).child(k.clone())).child(div().flex_1().min_w_0().truncate().text_size(px(12.)).font_family(MONO).child(shown)).into_any_element()
            })
            .collect();
        let none = |text: &str| vec![div().px(px(14.)).py(px(10.)).text_size(px(12.)).text_color(t.dim).child(text.to_owned()).into_any_element()];
        let env_all = env.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("\n");
        v_flex()
            .gap(px(14.))
            .child(ui::group(t, "Details", details, None))
            .child(ui::group(t, "Ports", if ports.is_empty() { none("No ports.") } else { ports }, None))
            .child(ui::group(t, "Networks", if nets.is_empty() { none("No networks.") } else { nets }, None))
            .child(ui::group(t, "Mounts", if mounts.is_empty() { none("No mounts.") } else { mounts }, None))
            .child(
                v_flex()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(ui::heading(t, format!("Environment · {}", env.len()), None))
                            .child(
                                h_flex()
                                    .gap(px(4.))
                                    .pb(px(6.))
                                    .child(ui::button("env-show", if show { "Hide values" } else { "Show values" }).icon(if show { "eye-off" } else { "eye" }).small().on_click(cx.listener(|d, _, _, cx| {
                                        d.show_env = !d.show_env;
                                        cx.notify();
                                    })).render(t))
                                    .child(ui::button("env-copy", "Copy").icon("copy").small().on_click(move |_, _, cx| copy(cx, env_all.clone(), "Environment")).render(t)),
                            ),
                    )
                    .child(ui::card(t, if env_rows.is_empty() { none("No variables.") } else { env_rows }))
                    .child(ui::caption(t, "To change a value, change the compose file or the run command and recreate the container.")),
            )
            .into_any_element()
    }

    fn render_stats(&self, t: &Theme) -> AnyElement {
        let running = self.c.as_ref().is_some_and(|c| c.state == "running");
        if !running {
            return ui::empty_state(t, "activity", "No live stats", "Docker reports stats for running containers only.", vec![]).into_any_element();
        }
        let Some(s) = self.stats.clone() else {
            return v_flex().gap(px(8.)).child(h_flex().gap(px(10.)).children((0..3).map(|_| ui::skeleton(t, relative(1.).into(), 90.).flex_1()))).child(ui::caption(t, "Waiting for docker stats…")).into_any_element();
        };
        let tile = |label: &str, value: String, sub: String, spark: Option<(Vec<f32>, Hsla)>| {
            v_flex()
                .flex_1()
                .min_w(px(170.))
                .p(px(12.))
                .gap(px(4.))
                .rounded(px(8.))
                .border_1()
                .border_color(t.subtle_border)
                .bg(t.card)
                .child(div().text_size(px(10.5)).font_weight(FontWeight::MEDIUM).text_color(t.dim).child(label.to_uppercase()))
                .child(div().text_size(px(18.)).font_weight(FontWeight::SEMIBOLD).child(value))
                .child(div().text_size(px(11.5)).text_color(t.muted).child(sub))
                .when_some(spark, |d, (v, c)| {
                    d.child(ui::sparkline(ui::spark_scale(&v), c, 0., 30.))
                })
        };
        let mem_frac = if s.mem_limit > 0. { (s.mem / s.mem_limit) as f32 } else { 0. };
        v_flex()
            .gap(px(12.))
            .child(
                h_flex()
                    .gap(px(10.))
                    .flex_wrap()
                    .child(tile("CPU", format!("{:.1}%", s.cpu), format!("peak {:.1}% in view", self.hist.0.iter().cloned().fold(0., f32::max)), Some((self.hist.0.clone(), t.accent))))
                    .child(tile("Memory", ui::bytes(s.mem), format!("{:.1}% of {}", mem_frac * 100., ui::bytes(s.mem_limit)), Some((self.hist.1.clone(), t.working)))),
            )
            .child(
                h_flex()
                    .gap(px(10.))
                    .flex_wrap()
                    .child(tile("Network I/O", format!("↓ {}", ui::bytes(s.net_rx)), format!("↑ {} sent since start", ui::bytes(s.net_tx)), None))
                    .child(tile("Block I/O", format!("{} read", ui::bytes(s.blk_read)), format!("{} written since start", ui::bytes(s.blk_write)), None))
                    .child(tile("Processes", s.pids.clone(), "PIDs in the container".into(), None)),
            )
            .child(ui::caption(t, format!("From docker stats, every {} s while this window is open. 100% CPU is one full core.", if self.sudo { 10 } else { 5 })))
            .into_any_element()
    }

    fn render_inspect(&self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        if self.inspect.is_none() {
            return match &self.inspect_err {
                Some(e) => ui::notice(t, Tone::Danger, "circle-alert", e.clone(), None).into_any_element(),
                None => ui::skeleton(t, relative(1.).into(), 300.).into_any_element(),
            };
        }
        let json = self.inspect_lines.iter().map(|s| s.to_string()).collect::<Vec<_>>().join("\n");
        let tt = t.clone();
        v_flex()
            .flex_1()
            .min_h_0()
            .gap(px(8.))
            .child(
                h_flex()
                    .gap(px(6.))
                    .child(div().flex_1().text_size(px(12.)).text_color(t.muted).child(format!("docker container inspect · {} lines", self.inspect_lines.len())))
                    .child(ui::button("ins-reload", "Reload").icon("refresh-cw").small().loading(self.inspecting).on_click(cx.listener(|d, _, _, cx| d.load_inspect(cx))).render(t))
                    .child(ui::button("ins-copy", "Copy JSON").icon("copy").small().on_click(move |_, _, cx| copy(cx, json.clone(), "JSON")).render(t)),
            )
            .child(
                div().flex_1().min_h_0().rounded(px(8.)).border_1().border_color(t.border).bg(t.background).py(px(6.)).child(
                    uniform_list("ins-list", self.inspect_lines.len(), cx.processor(move |d: &mut Self, range: std::ops::Range<usize>, _, _| {
                        range.map(|i| div().px(px(12.)).font_family(MONO).text_size(px(11.5)).line_height(px(17.)).whitespace_nowrap().text_color(tt.terminal_foreground).child(d.inspect_lines[i].clone()).into_any_element()).collect::<Vec<_>>()
                    }))
                    .size_full(),
                ),
            )
            .into_any_element()
    }

    fn render_logs(&self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity().downgrade();
        let tt = t.clone();
        let e = cx.entity().downgrade();
        let lines_dd = ui::dropdown(t, "dl-lines", Some("tail"), [100usize, 200, 500, 1000, 5000].iter().map(|n| (*n, n.to_string())).collect(), &self.n_lines, move |n, _, cx| {
            let _ = e.update(cx, |d, cx| {
                d.n_lines = n;
                d.follow(cx);
            });
        });
        let chips = h_flex().gap(px(4.)).children(Level::ALL.iter().map(|l| {
            let on = self.levels.contains(l);
            let l2 = *l;
            div()
                .id(SharedString::from(format!("dlv-{}", l.tag())))
                .px(px(7.))
                .h(px(24.))
                .flex()
                .items_center()
                .rounded(px(6.))
                .border_1()
                .border_color(if on { alpha(l.color(), 0.6) } else { t.subtle_border })
                .bg(if on { alpha(l.color(), 0.12) } else { t.control })
                .cursor_pointer()
                .text_size(px(11.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(l.color())
                .child(l.tag())
                .on_click(cx.listener(move |d, _, _, cx| {
                    if !d.levels.remove(&l2) {
                        d.levels.insert(l2);
                    }
                    d.refilter();
                    cx.notify();
                }))
        }));
        let running = self.c.as_ref().is_some_and(|c| c.state == "running");
        let footer = match self.c.as_ref() {
            _ if self.following => "Streaming · following new output".to_owned(),
            Some(c) if c.state == "exited" => format!("Container stopped · exit {}", c.exit_code.map(|x| x.to_string()).unwrap_or("?".into())),
            Some(c) if c.state == "created" => "Container not started".into(),
            Some(c) if c.state == "paused" => "Container paused".into(),
            _ if running => "Not following".into(),
            _ => "The log stream ended.".into(),
        };
        v_flex()
            .flex_1()
            .min_h_0()
            .rounded(px(8.))
            .border_1()
            .border_color(t.border)
            .bg(t.background)
            .child(
                h_flex()
                    .p(px(8.))
                    .gap(px(6.))
                    .items_center()
                    .border_b_1()
                    .border_color(t.border)
                    .child(lines_dd)
                    .child(chips)
                    .child(div().w(px(200.)).child(ui::text_field(t, "dl-search", &self.query)))
                    .child(div().flex_1())
                    .child(ui::button("dl-ts", "Timestamps").icon(if self.timestamps { "square-check" } else { "square" }).small().kind(ui::Kind::Ghost).on_click(cx.listener(|d, _, _, cx| {
                        d.timestamps = !d.timestamps;
                        d.follow(cx);
                    })).render(t))
                    .child(if self.following {
                        h_flex().gap(px(5.)).items_center().child(ui::dot(t.success, 6.)).child(div().text_size(px(11.)).text_color(t.success).child("Live")).into_any_element()
                    } else {
                        ui::button("dl-follow", if running { "Follow" } else { "Reload" }).icon(if running { "play" } else { "refresh-cw" }).small().on_click(cx.listener(|d, _, _, cx| d.follow(cx))).render(t).into_any_element()
                    })
                    .child(ui::icon_button(t, "dl-clear", "eraser", "Clear view", |_, _, _| {}).on_click(cx.listener(|d, _, _, cx| {
                        d.lines.clear();
                        d.refilter();
                        cx.notify();
                    }))),
            )
            .child(if self.lines.is_empty() {
                div().flex_1().flex().items_center().justify_center().text_size(px(12.)).text_color(t.dim).child(if self.following { "No output yet. New lines show here." } else { "No log lines." }).into_any_element()
            } else {
                list(self.list.clone(), move |ix, _, cx| match this.upgrade() {
                    Some(e) => e.read(cx).render_line(ix, &tt),
                    None => div().into_any_element(),
                })
                .flex_1()
                .py(px(6.))
                .into_any_element()
            })
            .child(div().px(px(10.)).py(px(5.)).border_t_1().border_color(t.border).text_size(px(11.)).text_color(t.dim).child(footer))
            .into_any_element()
    }
}

fn or_dash(s: String) -> String {
    if s.is_empty() { "—".into() } else { s }
}

impl Drop for ContainerDrawer {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Render for ContainerDrawer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let size = window.viewport_size();
        let Some(c) = self.c.clone() else {
            return overlay::frame(&t, "Container", 520., div().text_size(px(12.5)).text_color(t.muted).child("This container is not on the server now."), vec![ui::button("d-close", "Close").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element()]);
        };
        let e = cx.entity().downgrade();
        let tabs = ui::segmented(&t, "dk-dtab", &[(DTab::Overview, "Overview"), (DTab::Logs, "Logs"), (DTab::Stats, "Stats"), (DTab::Inspect, "Inspect")], &self.tab, move |v, _, cx| {
            let _ = e.update(cx, |d, cx| {
                d.tab = v;
                cx.notify();
            });
        });
        let locked = c.swarm || c.state == "removing";
        let actions = h_flex()
            .gap(px(6.))
            .when(!locked && matches!(c.state.as_str(), "running" | "restarting"), |d| {
                d.child(ui::button("d-restart", "Restart").icon("rotate-ccw").small().on_click(cx.listener(|d, _, window, cx| d.act(Verb::Restart, window, cx))).render(&t))
                    .child(ui::button("d-stop", "Stop").icon("square").small().on_click(cx.listener(|d, _, window, cx| d.act(Verb::Stop, window, cx))).render(&t))
            })
            .when(!locked && matches!(c.state.as_str(), "exited" | "created"), |d| d.child(ui::primary("d-start", "Start").icon("play").small().on_click(cx.listener(|d, _, window, cx| d.act(Verb::Start, window, cx))).render(&t)))
            .when(!locked, |d| d.child(ui::button("d-del", "Delete").icon("trash-2").small().kind(ui::Kind::Danger).on_click(cx.listener(|d, _, window, cx| d.act(Verb::Remove, window, cx))).render(&t)));
        let head = v_flex()
            .gap(px(8.))
            .child(
                h_flex()
                    .gap(px(8.))
                    .items_center()
                    .child(DockerView::state_pill(&t, &c, self.slim.as_ref()))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(12.)).font_family(MONO).text_color(t.dim).child(format!("{} · ID {}{}", c.image, c.short(), if c.project.is_empty() { String::new() } else { format!(" · stack {} / {}", c.project, c.service) })))
                    .child(actions),
            )
            .child(tabs);
        let body: AnyElement = match self.tab {
            DTab::Overview => div().id("d-ov").flex_1().min_h_0().overflow_y_scroll().child(self.render_overview(&t, cx)).into_any_element(),
            DTab::Stats => div().id("d-st").flex_1().min_h_0().overflow_y_scroll().child(self.render_stats(&t)).into_any_element(),
            DTab::Inspect => self.render_inspect(&t, cx),
            DTab::Logs => self.render_logs(&t, cx),
        };
        let w = (size.width.as_f32() * 0.82).clamp(640., 1200.);
        let h = (size.height.as_f32() * 0.78).max(420.);
        overlay::frame(&t, c.name.clone(), w, v_flex().h(px(h)).gap(px(12.)).child(head).child(body), vec![ui::button("d-close", "Close").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element()])
    }
}
