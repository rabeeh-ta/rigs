//! Docker dialogs: a confirmation with an option and typed text, Pull image,
//! Create network, and Prune (preview, pick groups, run).

use super::*;
use crate::ssh::{StreamHandle, sh_quote};
use regex::Regex;
use std::sync::LazyLock;

// ---------------------------------------------------------------- ask

pub struct CheckOpt {
    pub label: String,
    pub items: Vec<String>,
    pub warn: String,
}

pub struct AskSpec {
    pub title: String,
    pub lines: Vec<String>,
    pub detail: Option<String>,
    pub check: Option<CheckOpt>,
    pub typed: Option<String>,
    pub confirm: String,
    pub danger: bool,
}

pub struct Ask {
    spec: AskSpec,
    checked: bool,
    input: Option<Entity<InputState>>,
    typed_ok: bool,
    action: Rc<dyn Fn(bool, &mut Window, &mut App)>,
    _sub: Option<Subscription>,
}

/// A confirmation dialog with an optional checkbox and "type X to confirm".
pub fn ask(window: &mut Window, cx: &mut App, spec: AskSpec, action: impl Fn(bool, &mut Window, &mut App) + 'static) {
    let input = spec.typed.as_ref().map(|_| ui::input(window, cx, "", ""));
    if let Some(i) = &input {
        i.update(cx, |s, cx| s.focus(window, cx));
    }
    let v = cx.new(|cx| {
        let sub = input.as_ref().map(|i| {
            cx.subscribe(i, |a: &mut Ask, inp, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    a.typed_ok = a.spec.typed.as_deref().is_some_and(|want| ui::value(&inp, cx).trim() == want);
                    cx.notify();
                }
            })
        });
        Ask { spec, checked: false, input, typed_ok: false, action: Rc::new(action), _sub: sub }
    });
    overlay::open_modal(cx, v.into());
}

impl Render for Ask {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let s = &self.spec;
        let ok = s.typed.is_none() || self.typed_ok;
        let action = self.action.clone();
        let checked = self.checked;
        let body = v_flex()
            .gap(px(10.))
            .children(s.lines.iter().filter(|l| !l.is_empty()).map(|l| div().text_size(px(12.5)).line_height(px(18.)).text_color(t.muted).child(l.clone())))
            .when_some(s.detail.clone(), |d, x| d.child(div().px(px(10.)).py(px(8.)).rounded(px(6.)).bg(t.rail).font_family(MONO).text_size(px(11.5)).text_color(t.foreground).child(x)))
            .when_some(s.check.as_ref(), |d, c| {
                d.child(
                    v_flex()
                        .gap(px(6.))
                        .child(
                            h_flex()
                                .id("ask-check")
                                .gap(px(8.))
                                .items_center()
                                .cursor_pointer()
                                .on_click(cx.listener(|a, _, _, cx| {
                                    a.checked = !a.checked;
                                    cx.notify();
                                }))
                                .child(checkbox(&t, Some(checked)))
                                .child(div().text_size(px(12.5)).child(c.label.clone())),
                        )
                        .when(checked, |d| {
                            d.children(c.items.iter().take(10).map(|i| div().pl(px(22.)).text_size(px(11.5)).font_family(MONO).text_color(t.dim).child(i.clone())))
                                .when(c.items.len() > 10, |d| d.child(div().pl(px(22.)).text_size(px(11.5)).text_color(t.dim).child(format!("…and {} more", c.items.len() - 10))))
                                .child(div().pl(px(22.)).text_size(px(12.)).text_color(t.warn).child(c.warn.clone()))
                        }),
                )
            })
            .when_some(self.input.clone().zip(s.typed.clone()), |d, (i, want)| {
                d.child(ui::field(&t, &format!("Type {want} to confirm."), false, ui::mono_field(&t, "ask-typed", &i)))
            });
        overlay::frame(
            &t,
            s.title.clone(),
            460.,
            body,
            vec![
                ui::button("ask-cancel", "Cancel").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element(),
                ui::button("ask-ok", s.confirm.clone())
                    .kind(if s.danger { ui::Kind::Confirm } else { ui::Kind::Primary })
                    .disabled(!ok)
                    .on_click(move |_, w, cx| {
                        overlay::close_modal(cx);
                        action(checked, w, cx);
                    })
                    .render(&t)
                    .into_any_element(),
            ],
        )
    }
}

// ---------------------------------------------------------------- pull

pub struct PullDialog {
    ctx: Ctx,
    parent: WeakEntity<DockerView>,
    sudo: bool,
    input: Entity<InputState>,
    image: String,
    running: bool,
    rc: Option<i32>,
    lines: Vec<String>,
    partial: String,
    layers: Vec<(String, bool)>,
    stream: Option<StreamHandle>,
    _rx: Option<Task<()>>,
    _sub: Subscription,
}

impl PullDialog {
    pub fn new(ctx: Ctx, parent: WeakEntity<DockerView>, sudo: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = ui::input(window, cx, "nginx:latest or ghcr.io/owner/app:1.2", "");
        input.update(cx, |s, cx| s.focus(window, cx));
        let sub = cx.subscribe(&input, |d: &mut Self, _, ev: &InputEvent, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                d.start(cx);
            }
        });
        PullDialog { ctx, parent, sudo, input, image: String::new(), running: false, rc: None, lines: vec![], partial: String::new(), layers: vec![], stream: None, _rx: None, _sub: sub }
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._/:@+-]*$").unwrap());
        let image = ui::value(&self.input, cx).trim().to_owned();
        if self.running || image.is_empty() {
            return;
        }
        if !RE.is_match(&image) {
            overlay::err(cx, "That is not an image name. Use repository[:tag], for example nginx:1.27.");
            return;
        }
        self.image = image;
        self.running = true;
        self.rc = None;
        self.lines.clear();
        self.layers.clear();
        cx.notify();
        if self.sudo {
            // Make sure sudo has its password before streaming.
            sudo_exec(cx, &self.ctx.session.clone(), "true", |d: &mut Self, out, cx| match out {
                Ok(o) if o.ok() => d.stream(cx),
                Ok(o) => {
                    d.running = false;
                    overlay::err(cx, format!("sudo failed: {}", tail_text(&o)));
                }
                Err(e) => {
                    d.running = false;
                    overlay::err(cx, format!("{e:#}"));
                }
            });
        } else {
            self.stream(cx);
        }
    }

    fn stream(&mut self, cx: &mut Context<Self>) {
        let script = format!("{PATHFIX}\ndocker pull -- {} 2>&1\necho \"PULL_RC=$?\"", sh_quote(&self.image));
        let (tx, rx) = async_channel::unbounded::<String>();
        match self.ctx.session.stream(&script, self.sudo, move |c| tx.send_blocking(c.to_owned()).is_ok()) {
            Ok(h) => self.stream = Some(h),
            Err(e) => {
                self.running = false;
                overlay::err(cx, format!("{e:#}"));
                return;
            }
        }
        self._rx = Some(cx.spawn(async move |this, cx| {
            while let Ok(mut chunk) = rx.recv().await {
                while let Ok(more) = rx.try_recv() {
                    chunk.push_str(&more);
                }
                if this.update(cx, |d, cx| {
                    d.ingest(&chunk);
                    cx.notify();
                }).is_err() {
                    return;
                }
            }
            let _ = this.update(cx, |d, cx| d.finish(cx));
        }));
    }

    fn ingest(&mut self, text: &str) {
        static LAYER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([0-9a-f]{12}): (.+)$").unwrap());
        self.partial.push_str(&super::super::logs::strip_ansi(text));
        let mut parts: Vec<String> = self.partial.split('\n').map(|s| s.trim_end_matches('\r').to_owned()).collect();
        self.partial = parts.pop().unwrap_or_default();
        for l in parts {
            if let Some(rc) = l.strip_prefix("PULL_RC=") {
                self.rc = rc.trim().parse().ok();
                continue;
            }
            if let Some(c) = LAYER.captures(&l) {
                let done = c[2].contains("Pull complete") || c[2].contains("Already exists");
                match self.layers.iter_mut().find(|x| x.0 == c[1]) {
                    Some(x) => x.1 |= done,
                    None => self.layers.push((c[1].to_owned(), done)),
                }
            }
            self.lines.push(l);
        }
        if self.lines.len() > 500 {
            self.lines.drain(..100);
        }
    }

    fn finish(&mut self, cx: &mut Context<Self>) {
        self.running = false;
        self.stream = None;
        match self.rc {
            Some(0) => {
                overlay::ok(cx, format!("Pulled {}", self.image));
                let _ = self.parent.update(cx, |v, cx| v.refresh_now(cx));
            }
            Some(_) => {}
            None => self.rc = Some(-1),
        }
        cx.notify();
    }
}

impl Render for PullDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let done = self.layers.iter().filter(|l| l.1).count();
        let total = self.layers.len();
        let failed = self.rc.is_some_and(|r| r != 0);
        let err_line = self.lines.iter().rev().find(|l| {
            let l = l.to_lowercase();
            ["error", "denied", "not found", "manifest unknown", "toomanyrequests", "no space", "unauthorized", "timeout"].iter().any(|k| l.contains(k))
        });
        let shown = self.lines.len().saturating_sub(200);
        let body = v_flex()
            .gap(px(12.))
            .child(div().text_size(px(12.5)).text_color(t.muted).child("Downloads an image from Docker Hub or another registry to this server. Use the full name for other registries, for example ghcr.io/owner/app:tag."))
            .child(ui::field(&t, "Image", true, ui::mono_field(&t, "pull-input", &self.input)))
            .when(self.running || self.rc.is_some(), |d| {
                d.child(
                    v_flex()
                        .gap(px(6.))
                        .child(
                            h_flex()
                                .gap(px(8.))
                                .items_center()
                                .child(if self.running { ui::spinner("pull-spin", 13., t.accent).into_any_element() } else if failed { ui::icon("circle-x", 13., t.danger).into_any_element() } else { ui::icon("circle-check", 13., t.success).into_any_element() })
                                .child(div().text_size(px(12.5)).child(if self.running {
                                    if total > 0 { format!("Pulling {} · {done}/{total} layers", self.image) } else { format!("Pulling {}…", self.image) }
                                } else if failed {
                                    format!("Could not pull {}{}", self.image, err_line.map(|l| format!(": {l}")).unwrap_or_default())
                                } else {
                                    format!("Pulled {}", self.image)
                                })),
                        )
                        .when(total > 0, |d| d.child(ui::meter(&t, if total > 0 { done as f32 / total as f32 } else { 0. }, if failed { t.danger } else { t.accent }, 0.)))
                        .child(
                            div()
                                .id("pull-log")
                                .h(px(200.))
                                .overflow_y_scroll()
                                .p(px(8.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(t.border)
                                .bg(t.background)
                                .font_family(MONO)
                                .text_size(px(11.))
                                .line_height(px(16.))
                                .text_color(t.muted)
                                .children(self.lines.iter().skip(shown).map(|l| div().child(l.clone()))),
                        ),
                )
            })
            .when(self.running, |d| d.child(ui::caption(&t, "Keep this window open. Closing it stops the pull.")));
        let footer = vec![
            ui::button("pull-close", if self.running { "Stop" } else { "Close" }).on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element(),
            ui::primary("pull-go", if self.rc == Some(0) { "Pull another" } else { "Pull" }).icon("download").loading(self.running).on_click(cx.listener(|d, _, _, cx| d.start(cx))).render(&t).into_any_element(),
        ];
        overlay::frame(&t, "Pull image", 560., body, footer)
    }
}

// ---------------------------------------------------------------- create network

pub struct NetworkDialog {
    ctx: Ctx,
    parent: WeakEntity<DockerView>,
    sudo: bool,
    name: Entity<InputState>,
    subnet: Entity<InputState>,
    gateway: Entity<InputState>,
    parent_if: Entity<InputState>,
    driver: &'static str,
    internal: bool,
    attachable: bool,
    busy: bool,
    error: Option<String>,
}

impl NetworkDialog {
    pub fn new(ctx: Ctx, parent: WeakEntity<DockerView>, sudo: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = ui::input(window, cx, "my-network", "");
        name.update(cx, |s, cx| s.focus(window, cx));
        NetworkDialog {
            ctx,
            parent,
            sudo,
            name,
            subnet: ui::input(window, cx, "Automatic, or e.g. 172.28.0.0/16", ""),
            gateway: ui::input(window, cx, "Automatic, or e.g. 172.28.0.1", ""),
            parent_if: ui::input(window, cx, "eth0", ""),
            driver: "bridge",
            internal: false,
            attachable: true,
            busy: false,
            error: None,
        }
    }

    fn create(&mut self, cx: &mut Context<Self>) {
        static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9][a-zA-Z0-9_.-]*$").unwrap());
        static CIDR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-fA-F:.]+/\d{1,3}$").unwrap());
        static IP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-fA-F:.]+$").unwrap());
        let name = ui::value(&self.name, cx).trim().to_owned();
        let subnet = ui::value(&self.subnet, cx).trim().to_owned();
        let gateway = ui::value(&self.gateway, cx).trim().to_owned();
        let pif = ui::value(&self.parent_if, cx).trim().to_owned();
        self.error = if !NAME.is_match(&name) {
            Some("Name: letters, digits, '.', '-' or '_', starting with a letter or digit.".into())
        } else if !subnet.is_empty() && !CIDR.is_match(&subnet) {
            Some("Subnet must be in CIDR form, for example 172.28.0.0/16.".into())
        } else if !gateway.is_empty() && (subnet.is_empty() || !IP.is_match(&gateway)) {
            Some("A gateway needs a subnet and must be an IP address.".into())
        } else if matches!(self.driver, "macvlan" | "ipvlan") && pif.is_empty() {
            Some(format!("{} needs the parent interface of the host, for example eth0.", self.driver))
        } else {
            None
        };
        if self.error.is_some() {
            cx.notify();
            return;
        }
        let mut args = format!("--driver {}", self.driver);
        if self.driver == "overlay" && self.attachable {
            args.push_str(" --attachable");
        }
        if matches!(self.driver, "macvlan" | "ipvlan") {
            args.push_str(&format!(" -o parent={}", sh_quote(&pif)));
        }
        if !subnet.is_empty() {
            args.push_str(&format!(" --subnet {}", sh_quote(&subnet)));
            if !gateway.is_empty() {
                args.push_str(&format!(" --gateway {}", sh_quote(&gateway)));
            }
        }
        if self.internal {
            args.push_str(" --internal");
        }
        let script = format!("{PATHFIX}\ndocker network create {args} --label rigs.managed=true -- {} 2>&1\necho \"NET_RC=$?\"", sh_quote(&name));
        self.busy = true;
        cx.notify();
        dexec(cx, &self.ctx.session.clone(), self.sudo, script, move |d: &mut Self, out, cx| {
            d.busy = false;
            match out {
                Ok(o) if o.stdout.contains("NET_RC=0") => {
                    overlay::close_modal(cx);
                    overlay::ok(cx, format!("Network {name} created"));
                    let _ = d.parent.update(cx, |v, cx| v.refresh_now(cx));
                }
                Ok(o) => {
                    let text: String = o.stdout.lines().filter(|l| !l.starts_with("NET_RC=")).collect::<Vec<_>>().join(" ");
                    d.error = Some(if text.trim().is_empty() { tail_text(&o) } else { text.trim().to_owned() });
                }
                Err(e) => d.error = Some(format!("{e:#}")),
            }
        });
    }
}

impl Render for NetworkDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let e = cx.entity().downgrade();
        let drivers = ui::dropdown(&t, "net-driver", Some("driver"), ["bridge", "overlay", "macvlan", "ipvlan"].iter().map(|d| (*d, d.to_string())).collect(), &self.driver, move |d, _, cx| {
            let _ = e.update(cx, |n, cx| {
                n.driver = d;
                cx.notify();
            });
        });
        let toggle_row = |id: &'static str, title: &str, about: &str, on: bool, cx: &mut Context<Self>, f: fn(&mut Self)| {
            ui::row(&t, title.to_owned(), Some(about.to_owned().into()), Some(ui::toggle(&t, id, on, |_, _, _| {}).on_click(cx.listener(move |n, _, _, cx| {
                f(n);
                cx.notify();
            })).into_any_element()))
        };
        let body = v_flex()
            .gap(px(12.))
            .child(ui::field(&t, "Name", true, ui::text_field(&t, "net-name", &self.name)))
            .child(h_flex().gap(px(8.)).items_center().child(drivers).child(div().text_size(px(11.5)).text_color(t.dim).child(match self.driver {
                "bridge" => "Containers on this host reach each other by name.",
                "overlay" => "Spans the nodes of a swarm.",
                "macvlan" => "Gives each container its own MAC address on the host network.",
                _ => "Shares the host interface's MAC address.",
            })))
            .when(matches!(self.driver, "macvlan" | "ipvlan"), |d| d.child(ui::field(&t, "Parent interface", true, ui::mono_field(&t, "net-parent", &self.parent_if))))
            .child(h_flex().gap(px(10.)).child(div().flex_1().child(ui::field(&t, "Subnet", false, ui::mono_field(&t, "net-subnet", &self.subnet)))).child(div().flex_1().child(ui::field(&t, "Gateway", false, ui::mono_field(&t, "net-gw", &self.gateway)))))
            .child(
                ui::card(
                    &t,
                    vec![toggle_row("net-internal", "Internal", "No access to the outside world.", self.internal, cx, |n| n.internal = !n.internal).into_any_element()]
                        .into_iter()
                        .chain((self.driver == "overlay").then(|| toggle_row("net-attach", "Attachable", "Plain containers can join, not only swarm services.", self.attachable, cx, |n| n.attachable = !n.attachable).into_any_element()))
                        .collect(),
                ),
            )
            .when_some(self.error.clone(), |d, e| d.child(ui::notice(&t, Tone::Danger, "circle-alert", e, None)));
        overlay::frame(
            &t,
            "Create network",
            480.,
            body,
            vec![
                ui::button("net-cancel", "Cancel").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element(),
                ui::primary("net-create", "Create").loading(self.busy).on_click(cx.listener(|n, _, _, cx| n.create(cx))).render(&t).into_any_element(),
            ],
        )
    }
}

// ---------------------------------------------------------------- prune

enum PPhase {
    Loading,
    Error(String),
    Preview,
    Running,
    Done(PruneOutcome),
}

pub struct PruneDialog {
    ctx: Ctx,
    parent: WeakEntity<DockerView>,
    kind: PruneKind,
    sudo: bool,
    phase: PPhase,
    groups: Vec<PruneGroup>,
    expanded: HashSet<&'static str>,
    input: Entity<InputState>,
    typed: String,
    _sub: Subscription,
}

impl PruneDialog {
    pub fn new(ctx: Ctx, parent: WeakEntity<DockerView>, kind: PruneKind, sudo: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = ui::input(window, cx, "", "");
        let sub = cx.subscribe(&input, |d: &mut Self, i, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                d.typed = ui::value(&i, cx).trim().to_owned();
                cx.notify();
            }
        });
        let mut d = PruneDialog { ctx, parent, kind, sudo, phase: PPhase::Loading, groups: vec![], expanded: HashSet::new(), input, typed: String::new(), _sub: sub };
        d.load(cx);
        d
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        self.phase = PPhase::Loading;
        cx.notify();
        let kind = self.kind;
        dexec(cx, &self.ctx.session.clone(), self.sudo, prune_preview_script(kind), move |d: &mut Self, out, _| match out {
            Ok(o) => {
                let (groups, err) = parse_prune_preview(kind, &o.stdout);
                match err {
                    Some(e) => d.phase = PPhase::Error(if o.stderr.trim().is_empty() { e } else { format!("{e} {}", tail_text(&o)) }),
                    None => {
                        d.groups = groups;
                        d.phase = PPhase::Preview;
                    }
                }
            }
            Err(e) => d.phase = PPhase::Error(format!("{e:#}")),
        });
    }

    fn selected(&self) -> usize {
        self.groups.iter().filter(|g| g.on).map(|g| g.items.len()).sum()
    }

    fn want(&self) -> String {
        if self.kind == PruneKind::Volumes { format!("delete {}", self.selected()) } else { "prune".into() }
    }

    fn run(&mut self, cx: &mut Context<Self>) {
        if self.selected() == 0 || self.typed != self.want() {
            return;
        }
        self.phase = PPhase::Running;
        cx.notify();
        let script = prune_run_script(&self.groups);
        dexec(cx, &self.ctx.session.clone(), self.sudo, script, |d: &mut Self, out, cx| {
            let _ = d.parent.update(cx, |v, cx| v.refresh_now(cx));
            match out {
                Ok(o) => {
                    let r = parse_prune_run(&o.stdout);
                    if !r.complete && r.removed == 0 {
                        d.phase = PPhase::Error(format!("The prune stopped. {}", tail_text(&o)));
                        overlay::err(cx, "The prune stopped before it removed anything.");
                        return;
                    }
                    if !r.complete {
                        overlay::err(cx, format!("The prune stopped. Rigs removed {} items before the stop.", r.removed));
                    } else if r.kept.is_empty() {
                        overlay::ok(cx, format!("Prune finished. About {} freed.", ui::bytes(r.freed)));
                    } else {
                        overlay::toast(cx, Tone::Warn, format!("Prune finished. Docker kept {} items.", r.kept.len()));
                    }
                    d.phase = PPhase::Done(r);
                }
                Err(e) => d.phase = PPhase::Error(format!("{e:#}")),
            }
        });
    }

    fn name_of(&self, id: &str) -> String {
        self.groups.iter().flat_map(|g| g.items.iter()).find(|i| i.id == id).map(|i| i.label.clone()).unwrap_or_else(|| id.trim_start_matches("sha256:").chars().take(12).collect())
    }
}

impl Render for PruneDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let title = self.kind.title();
        let close = || ui::button("pr-close", "Close").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element();
        match &self.phase {
            PPhase::Loading => overlay::frame(&t, title, 560., h_flex().py(px(24.)).gap(px(10.)).justify_center().items_center().child(ui::spinner("pr-load", 16., t.dim)).child(div().text_size(px(12.5)).text_color(t.muted).child("Reading what can be removed…")), vec![close()]),
            PPhase::Error(e) => overlay::frame(&t, title, 560., ui::notice(&t, Tone::Danger, "circle-alert", e.clone(), None), vec![close(), ui::button("pr-retry", "Try again").on_click(cx.listener(|d, _, _, cx| d.load(cx))).render(&t).into_any_element()]),
            PPhase::Running => overlay::frame(
                &t,
                title,
                560.,
                v_flex().py(px(16.)).gap(px(10.)).items_center().child(ui::spinner("pr-run", 18., t.accent)).child(div().text_size(px(12.5)).child(format!("Removing {}…", plural(self.selected(), "item", "items")))).child(ui::caption(&t, "Closing this window does not stop the prune on the server.")),
                vec![close()],
            ),
            PPhase::Done(r) => {
                let kept: Vec<AnyElement> = r.kept.iter().take(12).map(|(k, id, why)| div().text_size(px(11.5)).font_family(MONO).text_color(t.muted).child(format!("Kept {k} {}: {}", self.name_of(id), if why == "base" { "other images use it as a base" } else { why })).into_any_element()).collect();
                overlay::frame(
                    &t,
                    title,
                    560.,
                    v_flex()
                        .gap(px(10.))
                        .child(h_flex().gap(px(8.)).items_center().child(ui::icon("circle-check", 15., t.success)).child(div().text_size(px(13.)).font_weight(FontWeight::MEDIUM).child(format!("Removed {}. About {} freed.", plural(r.removed, "item", "items"), ui::bytes(r.freed)))))
                        .children(kept),
                    vec![close()],
                )
            }
            PPhase::Preview => {
                let total: usize = self.groups.iter().map(|g| g.items.len()).sum();
                let sel = self.selected();
                let size: f64 = self.groups.iter().filter(|g| g.on).map(|g| g.size).sum();
                let want = self.want();
                let groups: Vec<AnyElement> = self
                    .groups
                    .iter()
                    .enumerate()
                    .map(|(gi, g)| {
                        let open = self.expanded.contains(g.key);
                        let key = g.key;
                        let empty = g.items.is_empty();
                        v_flex()
                            .px(px(12.))
                            .py(px(9.))
                            .gap(px(4.))
                            .child(
                                h_flex()
                                    .gap(px(10.))
                                    .items_center()
                                    .child(
                                        div()
                                            .id(("prg", gi))
                                            .when(!empty, |d| d.cursor_pointer())
                                            .on_click(cx.listener(move |d, _, _, cx| {
                                                if let Some(g) = d.groups.get_mut(gi) {
                                                    if !g.items.is_empty() {
                                                        g.on = !g.on;
                                                    }
                                                }
                                                cx.notify();
                                            }))
                                            .child(checkbox(&t, Some(g.on && !empty))),
                                    )
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .child(div().text_size(px(12.5)).font_weight(FontWeight::MEDIUM).text_color(if empty { t.dim } else { t.foreground }).child(g.title))
                                            .child(div().text_size(px(11.5)).text_color(t.muted).child(if empty { "Nothing to remove.".to_owned() } else { format!("{} · about {} · {}", plural(g.items.len(), "item", "items"), ui::bytes(g.size), g.hint) })),
                                    )
                                    .when(!empty && g.key != "buildcache", |d| {
                                        d.child(ui::icon_button(&t, ("prx", gi), if open { "chevron-up" } else { "chevron-down" }, "Show items", |_, _, _| {}).on_click(cx.listener(move |d, _, _, cx| {
                                            if !d.expanded.remove(key) {
                                                d.expanded.insert(key);
                                            }
                                            cx.notify();
                                        })))
                                    }),
                            )
                            .when(open, |d| {
                                d.children(g.items.iter().take(30).map(|i| div().pl(px(24.)).truncate().text_size(px(11.5)).font_family(MONO).text_color(t.dim).child(format!("{}{}", i.label, if i.size > 0. { format!(" · {}", ui::bytes(i.size)) } else { String::new() }))))
                                    .when(g.items.len() > 30, |d| d.child(div().pl(px(24.)).text_size(px(11.5)).text_color(t.dim).child(format!("…and {} more", g.items.len() - 30))))
                            })
                            .into_any_element()
                    })
                    .collect();
                let body = v_flex()
                    .gap(px(12.))
                    .child(div().text_size(px(12.5)).text_color(t.muted).child(if total == 0 { "Nothing to remove. Docker uses everything it holds.".to_owned() } else { "Pick what to remove. Rigs checks each item again right before it removes it and keeps anything that came into use.".to_owned() }))
                    .child(div().id("pr-groups").max_h(px(380.)).overflow_y_scroll().child(ui::card(&t, groups)))
                    .when(sel > 0, |d| d.child(ui::field(&t, &format!("Type {want} to confirm. Removes {} · about {}.", plural(sel, "item", "items"), ui::bytes(size)), false, ui::mono_field(&t, "pr-typed", &self.input))));
                overlay::frame(
                    &t,
                    title,
                    560.,
                    body,
                    vec![
                        ui::button("pr-cancel", "Cancel").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element(),
                        ui::button("pr-run-btn", if sel > 0 { format!("Remove {sel}") } else { "Remove".into() }).kind(ui::Kind::Confirm).disabled(sel == 0 || self.typed != want).on_click(cx.listener(|d, _, _, cx| d.run(cx))).render(&t).into_any_element(),
                    ],
                )
            }
        }
    }
}
