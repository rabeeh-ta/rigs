//! PM2: detect pm2 through the user's login shell (nvm/fnm/volta aware),
//! install Node.js + PM2 when missing, list processes (grouped by app) with
//! live CPU/memory, run restart/reload/stop/delete/scale, toggle start-on-boot,
//! and open a process drawer with real metric history and a live log.

use super::logs::{Level, detect_level, is_continuation, strip_ansi};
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
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::LazyLock;
use std::time::Duration;

const PROBE: &str = r#"echo PM2_SHELL_OK; case "$-" in *r*) echo PM2_BLOCKED=restricted-shell;; esac; PFS="$(getent passwd "$(id -un)" | cut -d: -f7)"; [ -n "$PFS" ] && echo "PM2_LOGIN_SHELL=$PFS"; case "$PFS" in *rbash|*rksh|*rzsh|*nologin|*false|*lshell|*scponly|*rssh) echo PM2_BLOCKED=login-shell;; esac; if [ -z "$HOME" ]; then echo PM2_BLOCKED=no-home; else PFD="$HOME"; [ -d "$HOME/.pm2" ] && PFD="$HOME/.pm2"; echo "PM2_PROBE_DIR=$PFD"; if touch "$PFD/.rigs_pm2_wt.$$" 2>/dev/null; then rm -f "$PFD/.rigs_pm2_wt.$$"; else echo PM2_BLOCKED=not-writable; fi; fi; D='export NVM_DIR="${NVM_DIR:-$HOME/.nvm}"; [ -s "$NVM_DIR/nvm.sh" ] && . "$NVM_DIR/nvm.sh" >/dev/null 2>&1; command -v fnm >/dev/null 2>&1 && eval "$(fnm env 2>/dev/null)"; export PATH="$HOME/.volta/bin:$HOME/.local/bin:/usr/local/bin:/usr/bin:/usr/local/sbin:$PATH"; PP="$(command -v pm2 2>/dev/null)"; [ -z "$PP" ] && PP="$(find "$NVM_DIR/versions" -maxdepth 3 -name pm2 -type f 2>/dev/null | head -n1)"; if [ -n "$PP" ]; then if [ -x "$PP" ]; then echo "$PP"; else echo "PM2_NO_ACCESS=$PP"; fi; else echo PM2_NOT_INSTALLED; fi; NP="$(command -v node 2>/dev/null)"; [ -z "$NP" ] && NP="$(find "$NVM_DIR/versions" -maxdepth 3 -name node -type f 2>/dev/null | head -n1)"; [ -n "$NP" ] && echo "$NP" || echo NODE_NOT_FOUND; nproc 2>/dev/null || grep -c ^processor /proc/cpuinfo 2>/dev/null || echo 1; echo "PM2_USER=$(whoami)"; echo "PM2_HOME_DIR=$HOME"; echo "PM2_NODE_OPTIONS=$NODE_OPTIONS"'; LS="$(getent passwd "$(id -un)" 2>/dev/null | cut -d: -f7)"; [ -n "$LS" ] || LS="$SHELL"; case "$LS" in */zsh|*/bash) ;; *) LS=bash;; esac; "$LS" -ilc "$D" </dev/null 2>/dev/null; echo "__PM2_EXIT__$?""#;

const ENV: &str = r#"export NVM_DIR="${NVM_DIR:-$HOME/.nvm}"; [ -s "$NVM_DIR/nvm.sh" ] && . "$NVM_DIR/nvm.sh" >/dev/null 2>&1; command -v fnm >/dev/null 2>&1 && eval "$(fnm env 2>/dev/null)"; export PATH="$HOME/.volta/bin:$HOME/.local/bin:/usr/local/bin:/usr/bin:/usr/local/sbin:$PATH""#;

/// Runs `inner` in the login user's interactive login shell, like CtrlOps.
fn login_shell(inner: &str) -> String {
    format!(
        "D={}; LS=\"$(getent passwd \"$(id -un)\" 2>/dev/null | cut -d: -f7)\"; [ -n \"$LS\" ] || LS=\"$SHELL\"; case \"$LS\" in */zsh|*/bash) ;; *) LS=bash;; esac; \"$LS\" -ilc \"$D\" </dev/null; echo \"__PM2_EXIT__$?\"",
        sh_quote(inner)
    )
}

#[derive(Clone, Default, Debug)]
struct Probe {
    user: String,
    home: String,
    node_options: String,
    pm2: Option<String>,
    node_dir: Option<String>,
    cores: u32,
    readonly: Option<String>,
    login_shell: String,
    probe_dir: String,
    inaccessible: Option<String>,
    raw: String,
}

#[derive(Clone, PartialEq)]
enum State {
    Probing,
    ReadOnly,
    Inaccessible,
    Missing { node: bool },
    Ready,
    Error(String),
}

#[derive(Clone, Debug)]
struct Proc {
    id: i64,
    name: String,
    script: String,
    status: String,
    mode: String,
    cpu: f64,
    memory: f64,
    restarts: i64,
    pid: i64,
    uptime_ms: Option<i64>,
    node_env: String,
    node_version: String,
    max_mem: String,
    watch: bool,
    autorestart: bool,
    cwd: String,
    axm: Vec<(String, String, String)>,
}

impl Proc {
    fn online(&self) -> bool {
        self.status == "online"
    }
}

#[derive(Clone, Copy, PartialEq)]
enum InstallMode {
    User,
    System,
}

pub struct Pm2View {
    ctx: Ctx,
    state: State,
    probe: Probe,
    procs: Vec<Proc>,
    loaded: bool,
    list_error: Option<String>,
    failures: u32,
    fetching: bool,
    busy: HashSet<String>,
    expanded: HashSet<String>,
    history: HashMap<i64, (VecDeque<f32>, VecDeque<f32>)>,
    boot: Option<bool>,
    stray_unit: bool,
    boot_busy: bool,
    install_mode: InstallMode,
    installing: bool,
    install_log: Option<(bool, String)>,
    show_raw: bool,
    drawer: Option<Entity<Drawer>>,
    _poll: Task<()>,
}

impl Pm2View {
    pub fn new(ctx: Ctx, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let root = ctx.server.user == "root";
        let poll = cx.spawn(async move |this, cx| {
            let mut last_boot = 0u64;
            let mut tick = 0u64;
            loop {
                let delay = this
                    .update(cx, |v, cx| {
                        let visible = is_visible(&v.ctx, Section::Pm2, cx);
                        if visible && v.state == State::Ready && !v.fetching {
                            v.fetch(cx);
                            if tick >= last_boot + 6 || v.boot.is_none() {
                                last_boot = tick;
                                v.read_boot(cx);
                            }
                        }
                        if v.failures == 0 { 5 } else { (5u64 << v.failures.min(3)).min(40) }
                    })
                    .unwrap_or(0);
                if delay == 0 {
                    break;
                }
                tick += delay / 5;
                cx.background_executor().timer(Duration::from_secs(delay)).await;
            }
        });
        let mut v = Pm2View {
            ctx,
            state: State::Probing,
            probe: Probe::default(),
            procs: vec![],
            loaded: false,
            list_error: None,
            failures: 0,
            fetching: false,
            busy: HashSet::new(),
            expanded: HashSet::new(),
            history: HashMap::new(),
            boot: None,
            stray_unit: false,
            boot_busy: false,
            install_mode: if root { InstallMode::System } else { InstallMode::User },
            installing: false,
            install_log: None,
            show_raw: false,
            drawer: None,
            _poll: poll,
        };
        v.run_probe(cx);
        v
    }

    fn run_probe(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.state, State::ReadOnly | State::Inaccessible | State::Missing { .. }) {
            self.state = State::Probing;
        }
        cx.notify();
        crate::remote::run(cx, {
            let s = self.ctx.session.clone();
            move || s.exec_timeout(PROBE, Duration::from_secs(60))
        }, |v: &mut Self, out, cx| {
            match out {
                Err(e) => v.state = State::Error(format!("{e:#}")),
                Ok(o) => {
                    let (p, state) = parse_probe(&o.stdout);
                    v.probe = p;
                    v.state = state;
                    if v.state == State::Ready {
                        v.fetch(cx);
                        v.read_boot(cx);
                    }
                }
            }
        })
        .detach();
    }

    /// `pm2 <args>` with the detected node on PATH.
    fn runner(&self, args: &str) -> String {
        let pm2 = self.probe.pm2.clone().unwrap_or_else(|| "pm2".into());
        let path = self.probe.node_dir.as_ref().map(|d| format!("PATH={}:\"$PATH\" ", sh_quote(d))).unwrap_or_default();
        format!("{path}NODE_OPTIONS={} {} {args} </dev/null; echo \"__PM2_EXIT__$?\"", sh_quote(&self.probe.node_options), sh_quote(&pm2))
    }

    fn fetch(&mut self, cx: &mut Context<Self>) {
        if self.fetching {
            return;
        }
        self.fetching = true;
        let script = self.runner("jlist");
        let s = self.ctx.session.clone();
        crate::remote::run(cx, move || s.exec_timeout(&script, Duration::from_secs(35)), |v: &mut Self, out, cx| {
            v.fetching = false;
            v.loaded = true;
            match out.map(|o| split_exit(&o)) {
                Ok((text, code, stderr)) => {
                    if code == Some(127) || BIN_MISSING.is_match(&text) || BIN_MISSING.is_match(&stderr) {
                        v.run_probe(cx);
                        return;
                    }
                    match parse_jlist(&text) {
                        Some(procs) => {
                            for p in &procs {
                                let h = v.history.entry(p.id).or_default();
                                push(&mut h.0, p.cpu as f32);
                                push(&mut h.1, p.memory as f32);
                            }
                            v.procs = procs;
                            v.list_error = None;
                            v.failures = 0;
                        }
                        None => {
                            v.failures += 1;
                            let t = text.trim();
                            v.list_error = Some(match code {
                                Some(c) if c != 0 => format!("pm2 jlist failed (exit {c}): {}", if stderr.trim().is_empty() { t } else { stderr.trim() }.chars().take(200).collect::<String>()),
                                _ if t.is_empty() => "PM2 returned no process list.".into(),
                                _ => format!("PM2 returned no process list: {}", t.chars().take(160).collect::<String>()),
                            });
                        }
                    }
                }
                Err(e) => {
                    v.failures += 1;
                    v.list_error = Some(format!("{e:#}"));
                }
            }
            if let Some(d) = v.drawer.clone() {
                let procs = v.procs.clone();
                let hist = v.history.clone();
                d.update(cx, |d, cx| d.refresh(&procs, &hist, cx));
            }
        })
        .detach();
    }

    fn act(&mut self, verb: &'static str, target: String, label: String, cx: &mut Context<Self>) {
        let key = format!("{verb}:{target}");
        if !self.busy.insert(key.clone()) {
            return;
        }
        cx.notify();
        let args = match verb {
            "scale" => target.clone(),
            "restart-all" => "restart all".into(),
            "save" => "save".into(),
            _ => format!("{verb} {}", sh_quote(&target)),
        };
        let args = if verb == "scale" { format!("scale {args}") } else { args };
        let script = self.runner(&args);
        crate::remote::exec(cx, &self.ctx.session, script, move |v: &mut Self, out, cx| {
            v.busy.remove(&key);
            let past = match verb {
                "restart" | "restart-all" => "Restarted",
                "reload" => "Reloaded",
                "stop" => "Stopped",
                "start" => "Started",
                "delete" => "Deleted",
                "scale" => "Scaled",
                "save" => "Saved",
                _ => "Done",
            };
            match out.map(|o| split_exit(&o)) {
                Ok((_, Some(0), _)) => overlay::ok(
                    cx,
                    match verb {
                        "save" => "Process list saved".into(),
                        "restart-all" => "Restarted all processes".into(),
                        _ => format!("{past} {label}"),
                    },
                ),
                Ok((text, code, stderr)) => {
                    let detail = if !stderr.trim().is_empty() { stderr.trim().to_owned() } else if !text.trim().is_empty() { text.trim().lines().last().unwrap_or("").to_owned() } else { code.map(|c| format!("exit code {c}")).unwrap_or("no exit status".into()) };
                    overlay::err(cx, format!("{} failed: {detail}", capitalize(verb.trim_end_matches("-all"))));
                }
                Err(e) => overlay::err(cx, format!("{e:#}")),
            }
            v.fetch(cx);
        })
        .detach();
    }

    fn confirm_act(&mut self, verb: &'static str, target: String, name: String, n: usize, worker: bool, cx: &mut Context<Self>) {
        let (title, body, ok, danger) = match (verb, worker) {
            ("restart", false) => (format!("Restart {name}?"), if n > 1 { format!("All {n} instances will restart. Traffic drops briefly.") } else { "The process will restart. Traffic drops briefly.".into() }, "Restart", false),
            ("reload", false) => (format!("Reload {name}?"), if n > 1 { format!("All {n} instances reload one at a time, with no downtime.") } else { "A fork process restarts on reload, so traffic drops briefly.".into() }, "Reload", false),
            ("stop", false) => (format!("Stop {name}?"), if n > 1 { format!("All {n} instances stop serving traffic until started again.") } else { "The process stops serving traffic until started again.".into() }, "Stop", true),
            ("delete", false) => (format!("Delete {name}?"), if n > 1 { format!("This removes all {n} instances from PM2.") } else { "This removes the process from PM2. Its files stay on the server.".into() }, "Delete", true),
            ("restart", true) => (format!("Restart worker {target}?"), format!("{name}: this worker restarts. Traffic drops briefly."), "Restart", false),
            ("reload", true) => (format!("Reload worker {target}?"), format!("{name}: this worker reloads without dropping its connections."), "Reload", false),
            ("stop", true) => (format!("Stop worker {target}?"), format!("{name}: this worker stops until started again."), "Stop", true),
            ("delete", true) => (format!("Delete worker {target}?"), "This removes the process from PM2.".into(), "Delete", true),
            ("restart-all", _) => ("Restart all processes?".into(), format!("This restarts all {} processes on this server. Traffic drops briefly.", self.procs.len()), "Restart all", true),
            _ => (format!("{} {name}?", capitalize(verb)), String::new(), "Continue", false),
        };
        let weak = cx.entity().downgrade();
        overlay::confirm(cx, title, body, None, ok, danger, move |_, cx| {
            let (t, n) = (target.clone(), name.clone());
            let _ = weak.update(cx, |v, cx| v.act(verb, t, n, cx));
        });
    }

    fn read_boot(&mut self, cx: &mut Context<Self>) {
        let user = sh_quote(&format!("pm2-{}", self.probe.user));
        let script = format!("command -v systemctl >/dev/null 2>&1 && {{ systemctl is-enabled {user} 2>/dev/null; echo \"PM2_STRAY=$(systemctl is-enabled pm2-undefined 2>/dev/null)\"; echo PM2_SYSTEMD_OK; }}; true");
        crate::remote::exec(cx, &self.ctx.session, script, |v: &mut Self, out, _| {
            if let Ok(o) = out {
                static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^\s*(enabled-runtime|enabled|disabled|masked|not-found)\s*$").unwrap());
                if let Some(c) = RE.captures(&o.stdout) {
                    v.boot = Some(c[1].starts_with("enabled"));
                } else if o.stdout.contains("PM2_SYSTEMD_OK") {
                    v.boot = Some(false);
                }
                v.stray_unit = o.stdout.lines().find_map(|l| l.strip_prefix("PM2_STRAY=")).is_some_and(|x| !x.trim().is_empty() && x.trim() != "not-found");
            }
        })
        .detach();
    }

    fn set_boot(&mut self, enable: bool, restore: bool, cx: &mut Context<Self>) {
        self.boot_busy = true;
        cx.notify();
        let verb = if enable { "startup" } else { "unstartup" };
        let p = &self.probe;
        let base = self.runner(&format!("{verb} -u {} --hp {}", sh_quote(&p.user), sh_quote(&p.home)));
        let save = self.runner("save --force");
        let resurrect = self.runner("resurrect");
        let s = self.ctx.session.clone();
        // Step 1: as the user (pm2 prints the sudo command it needs).
        crate::remote::run(
            cx,
            move || {
                if !enable && restore {
                    let _ = s.exec(&save);
                }
                s.exec_timeout(&base, Duration::from_secs(60))
            },
            move |v: &mut Self, out, cx| {
                static HINT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^\s*(sudo\s+env\s+PATH=.*)$").unwrap());
                static VALID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^sudo\s+env\s+PATH=\S+\s+\S+\s+(un)?startup\b").unwrap());
                static BAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[;|&`><\n\r]|\$\(").unwrap());
                let o = match out {
                    Ok(o) => o,
                    Err(e) => {
                        v.boot_busy = false;
                        overlay::err(cx, format!("{e:#}"));
                        return;
                    }
                };
                let all = format!("{}\n{}", o.stdout, o.stderr);
                let hint = HINT.captures(&all).map(|c| c[1].trim().to_owned()).filter(|h| VALID.is_match(h) && !BAD.is_match(h));
                let after = move |v: &mut Self, cx: &mut Context<Self>| {
                    // Step 3: bring processes back and re-read what the server says.
                    if !enable && restore {
                        let r = resurrect.clone();
                        crate::remote::exec(cx, &v.ctx.session, r, |v: &mut Self, out, cx| {
                            match out.map(|o| split_exit(&o)) {
                                Ok((_, Some(0), _)) => overlay::ok(cx, "Processes restored"),
                                Ok((t, _, e)) => overlay::err(cx, format!("Boot startup was disabled, but the processes could not be restored: {}. Run manually: pm2 resurrect", if e.trim().is_empty() { t.trim().to_owned() } else { e.trim().to_owned() })),
                                Err(e) => overlay::err(cx, format!("{e:#}")),
                            }
                            v.fetch(cx);
                        })
                        .detach();
                    }
                    v.boot_busy = false;
                    v.boot = Some(enable);
                    let stray = v.stray_unit;
                    overlay::ok(
                        cx,
                        format!(
                            "Boot startup {}{}",
                            if enable { "enabled" } else { "disabled" },
                            if stray { ". A leftover pm2-undefined.service exists; remove it with: sudo rm /etc/systemd/system/pm2-undefined.service" } else { "" }
                        ),
                    );
                    v.read_boot(cx);
                };
                let code = split_exit(&o).1;
                if code == Some(0) && hint.is_none() {
                    after(v, cx);
                    return;
                }
                // Step 2: run pm2's own sudo command (or ours) as root.
                let root_cmd = match &hint {
                    Some(h) => h.trim_start_matches("sudo").trim_start().to_owned(),
                    None => {
                        let p = &v.probe;
                        let pm2 = p.pm2.clone().unwrap_or("pm2".into());
                        let path = p.node_dir.as_ref().map(|d| format!("{}:$PATH", d)).unwrap_or("$PATH".into());
                        format!("env PATH=\"{path}\" {} {verb} -u {} --hp {}", sh_quote(&pm2), sh_quote(&p.user), sh_quote(&p.home))
                    }
                };
                sudo_exec(cx, &v.ctx.session.clone(), format!("{root_cmd} </dev/null"), move |v: &mut Self, out, cx| match out {
                    Ok(o) if o.ok() => after(v, cx),
                    Ok(o) => {
                        v.boot_busy = false;
                        let t = format!("{}\n{}", o.stdout, o.stderr);
                        overlay::err(
                            cx,
                            if Regex::new(r"(?i)init system not found|unknown init system|(could not|unable to) detect.*init system").unwrap().is_match(&t) {
                                "PM2 couldn't find a supported startup system (such as systemd) on this server.".to_owned()
                            } else {
                                format!("Couldn't change start-on-boot: {}", o.stderr.trim().lines().last().unwrap_or(o.stdout.trim()))
                            },
                        );
                        v.read_boot(cx);
                    }
                    Err(e) => {
                        v.boot_busy = false;
                        overlay::err(cx, format!("{e:#}"));
                    }
                });
            },
        )
        .detach();
    }

    fn toggle_boot(&mut self, cx: &mut Context<Self>) {
        if self.boot_busy {
            return;
        }
        if self.boot != Some(true) {
            self.set_boot(true, false, cx);
            return;
        }
        let user = self.probe.user.clone();
        let weak = cx.entity().downgrade();
        overlay::confirm(
            cx,
            "Disable start on boot?",
            format!("This runs pm2 unstartup, which stops and disables the pm2-{user} service and removes its unit file. Stopping it shuts down the PM2 daemon; Rigs saves the list first and brings your processes back right after, so they keep running. Only the boot startup is removed."),
            Some(format!("systemctl stop pm2-{user}\nsystemctl disable pm2-{user}\nrm /etc/systemd/system/pm2-{user}.service")),
            "Disable anyway",
            true,
            move |_, cx| {
                let _ = weak.update(cx, |v, cx| v.set_boot(false, true, cx));
            },
        );
    }

    fn install(&mut self, cx: &mut Context<Self>) {
        let State::Missing { node } = self.state.clone() else { return };
        if self.installing {
            return;
        }
        self.installing = true;
        self.install_log = None;
        cx.notify();
        let (what, done_msg) = if node { ("node", "Node.js installed") } else { ("pm2", "PM2 installed") };
        let finish = move |v: &mut Self, out: anyhow::Result<Output>, cx: &mut Context<Self>| {
            v.installing = false;
            match out {
                Ok(o) => {
                    let (text, code, stderr) = split_exit(&o);
                    let ok = code == Some(0) || (code.is_none() && o.ok());
                    if ok {
                        overlay::ok(cx, done_msg);
                        v.install_log = None;
                        v.run_probe(cx);
                    } else {
                        v.install_log = Some((false, format!("{}\n{}", text.trim(), stderr.trim()).trim().to_owned()));
                    }
                }
                Err(e) => v.install_log = Some((false, format!("{e:#}"))),
            }
        };
        match (self.install_mode, what) {
            (InstallMode::User, "node") => {
                let inner = r#"export NVM_DIR="$HOME/.nvm"; mkdir -p "$NVM_DIR"; if command -v curl >/dev/null 2>&1; then curl -o- https://raw.githubusercontent.com/nvm-sh/nvm/HEAD/install.sh | bash 2>&1; else wget -qO- https://raw.githubusercontent.com/nvm-sh/nvm/HEAD/install.sh | bash 2>&1; fi; [ -s "$NVM_DIR/nvm.sh" ] || { echo "ERROR: $NVM_DIR/nvm.sh not found after install."; exit 1; }; . "$NVM_DIR/nvm.sh"; nvm install -b --lts 2>&1 && nvm use --lts 2>&1 && nvm alias default "lts/*" 2>&1 && npm install -g pm2 2>&1 && node -v && pm2 -v"#;
                let s = self.ctx.session.clone();
                let script = login_shell(inner);
                crate::remote::run(cx, move || s.exec_timeout(&script, Duration::from_secs(600)), finish).detach();
            }
            (InstallMode::User, _) => {
                let s = self.ctx.session.clone();
                let script = login_shell(&format!("{ENV}; npm install -g pm2 2>&1"));
                crate::remote::run(cx, move || s.exec_timeout(&script, Duration::from_secs(600)), finish).detach();
            }
            (InstallMode::System, "node") => {
                let script = r#"export DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a NEEDRESTART_SUSPEND=1; if command -v apt-get >/dev/null 2>&1; then apt-get install -y nodejs 2>&1 && { command -v npm >/dev/null 2>&1 || apt-get install -y npm 2>&1; }; elif command -v dnf >/dev/null 2>&1; then dnf install -y nodejs npm 2>&1; elif command -v yum >/dev/null 2>&1; then yum install -y nodejs npm 2>&1; else echo "No supported package manager found (apt-get, dnf or yum)."; exit 1; fi && npm install -g pm2 2>&1 && node -v && echo "__PM2_EXIT__0""#;
                sudo_exec(cx, &self.ctx.session.clone(), script, finish);
            }
            (InstallMode::System, _) => {
                let dir = self.probe.node_dir.clone().unwrap_or("/usr/bin".into());
                let script = format!("env PATH={}:\"$PATH\" npm install -g pm2 2>&1 && echo \"__PM2_EXIT__0\"", sh_quote(&dir));
                sudo_exec(cx, &self.ctx.session.clone(), script, finish);
            }
        }
    }

    fn open_drawer(&mut self, id: i64, tab: DrawerTab, window: &mut Window, cx: &mut Context<Self>) {
        let parent = cx.entity().downgrade();
        let ctx = self.ctx.clone();
        let pm2 = self.probe.pm2.clone().unwrap_or("pm2".into());
        let runner_prefix = self.runner("").trim_end_matches(" </dev/null; echo \"__PM2_EXIT__$?\"").to_owned();
        let procs = self.procs.clone();
        let hist = self.history.clone();
        let d = cx.new(|cx| Drawer::new(ctx, parent, id, tab, pm2, runner_prefix, &procs, &hist, window, cx));
        self.drawer = Some(d.clone());
        overlay::open_modal(cx, d.into());
    }

    // ---- render ----

    fn render_not_ready(&mut self, t: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let p = &self.probe;
        let retry = || ui::button("retry", "Retry").icon("refresh-cw").on_click(cx.listener(|v, _, _, cx| v.run_probe(cx))).render(t).into_any_element();
        Some(match &self.state {
            State::Ready => return None,
            State::Probing => div().size_full().flex().items_center().justify_center().child(v_flex().items_center().gap(px(10.)).child(ui::spinner("probe", 20., t.dim)).child(div().text_size(px(12.5)).text_color(t.muted).child("Looking for PM2…"))).into_any_element(),
            State::Error(e) => ui::empty_state(t, "triangle-alert", "Could not detect PM2", e.clone(), vec![retry()]).into_any_element(),
            State::Inaccessible => ui::empty_state(
                t,
                "triangle-alert",
                "PM2 found but not accessible",
                format!("pm2 is installed at {} but this user can't run it. It belongs to another account (often root) or lacks execute permission. Connect as that user, or install pm2 for this user.", p.inaccessible.clone().unwrap_or_default()),
                vec![retry()],
            )
            .into_any_element(),
            State::ReadOnly => {
                let reason = p.readonly.clone().unwrap_or_default();
                let body = match reason.as_str() {
                    "login-shell" | "restricted-shell" => format!("This account ({}) logs in with a restricted shell ({}), which can't run PM2. Connect with an account that has a normal login shell.", p.user, p.login_shell),
                    "not-writable" => format!("This account ({}) can't write to {}. PM2 keeps its process list, logs and socket there, so it can't run.", p.user, p.probe_dir),
                    "no-home" => format!("This account ({}) has no home directory, and PM2 needs one.", p.user),
                    _ => format!("The login shell for this account refused to run commands, so PM2 can't be used or detected. The server said: {}", p.raw.trim()),
                };
                ui::empty_state(t, "lock", "Read-only user: PM2 not allowed", body, vec![retry()]).into_any_element()
            }
            State::Missing { node } => self.render_install(t, *node, cx),
        })
    }

    fn render_install(&mut self, t: &Theme, node: bool, cx: &mut Context<Self>) -> AnyElement {
        let root = self.ctx.server.user == "root";
        let user = if self.probe.user.is_empty() { self.ctx.server.user.clone() } else { self.probe.user.clone() };
        let home = if self.probe.home.is_empty() { "~".into() } else { self.probe.home.clone() };
        let mode = self.install_mode;
        let option = |id: &'static str, m: InstallMode, title: &str, tag: Option<&str>, blurb: String, cmd: &str, disabled: Option<&'static str>, cx: &mut Context<Self>| {
            let selected = mode == m && disabled.is_none();
            v_flex()
                .id(id)
                .p(px(14.))
                .gap(px(8.))
                .rounded(px(10.))
                .border_1()
                .border_color(if selected { t.accent } else { t.subtle_border })
                .bg(if selected { alpha(t.accent, 0.06) } else { t.card })
                .when(disabled.is_none(), |d| d.cursor_pointer())
                .when(disabled.is_some(), |d| d.opacity(0.55))
                .on_click(cx.listener(move |v, _, _, cx| {
                    if disabled.is_none() {
                        v.install_mode = m;
                        cx.notify();
                    }
                }))
                .child(
                    h_flex()
                        .gap(px(8.))
                        .items_center()
                        .child(div().size(px(14.)).rounded_full().border_2().border_color(if selected { t.accent } else { t.border }).when(selected, |d| d.child(div().m(px(2.)).size(px(6.)).rounded_full().bg(t.accent))))
                        .child(div().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).child(title.to_owned()))
                        .when_some(tag, |d, tg| d.child(ui::pill(t, tg.to_owned(), if tg == "Recommended" { Tone::Success } else { Tone::Warn }))),
                )
                .child(div().text_size(px(12.)).text_color(t.muted).child(disabled.map(|d| d.to_owned()).unwrap_or(blurb)))
                .child(ui::code_block(t, SharedString::from(format!("{id}-cmd")), cmd.to_owned()))
                .into_any_element()
        };
        let (title, desc, cta) = if node {
            ("Node.js is not installed on this server", format!("PM2 runs on Node.js, and no node binary was found for {user}. Choose where to install it. PM2 is installed right after."), "Install Node.js and PM2")
        } else {
            ("PM2 is not installed", "Node.js is ready. One more step: install PM2 itself, so processes on this server can be started, restarted and watched from here.".into(), "Install PM2")
        };
        let user_cmd = if node { "curl -o- https://raw.githubusercontent.com/nvm-sh/nvm/HEAD/install.sh | bash && nvm install --lts && npm install -g pm2" } else { "npm install -g pm2" };
        let sys_cmd = if node { "sudo apt-get install -y nodejs npm && sudo npm install -g pm2" } else { "sudo npm install -g pm2" };
        let mut col = v_flex()
            .max_w(px(680.))
            .gap(px(14.))
            .child(ui::page_header(t, title, Some(desc.into()), vec![]))
            .child(option(
                "opt-user",
                InstallMode::User,
                "Just for this user",
                (!root).then_some("Recommended"),
                format!("Installs into {home}{}. No admin password needed, and nothing else on the server changes.", if node { " with nvm" } else { "" }),
                user_cmd,
                root.then_some("You're connected as root, so this would install into /root where no other account could use it. Use the system-wide option."),
                cx,
            ))
            .child(option(
                "opt-sys",
                InstallMode::System,
                "For everyone on this server",
                Some(if root { "Recommended" } else { "Admin password" }),
                "Installs as a system package, so other users and system services can use it too.".into(),
                sys_cmd,
                None,
                cx,
            ))
            .child(
                h_flex()
                    .gap(px(10.))
                    .items_center()
                    .child(ui::primary("install", if self.installing { "Installing…" } else { cta }).icon("download").loading(self.installing).on_click(cx.listener(|v, _, _, cx| v.install(cx))).render(t))
                    .child(div().text_size(px(11.5)).text_color(t.dim).child(match mode {
                        InstallMode::User => format!("Runs as {user} · no admin password"),
                        InstallMode::System if root => "Runs as root".into(),
                        InstallMode::System => "Runs with sudo · Rigs asks for the password if needed".into(),
                    })),
            )
            .child(div().text_size(px(11.5)).text_color(t.dim).child("Nothing already running on the server is touched. Installing PM2 doesn't start any app on its own."));
        if let Some((_, log)) = self.install_log.clone() {
            let msg = classify_install(&log);
            col = col.child(
                ui::notice(t, Tone::Danger, "circle-alert", msg, Some(ui::button("raw", if self.show_raw { "Hide raw output" } else { "Show raw output" }).small().on_click(cx.listener(|v, _, _, cx| {
                    v.show_raw = !v.show_raw;
                    cx.notify()
                })).render(t).into_any_element())),
            );
            if self.show_raw {
                col = col.child(ui::code_block(t, "raw-out", log.chars().rev().take(6000).collect::<String>().chars().rev().collect::<String>()));
            }
        }
        super::page("pm2-install").child(col).into_any_element()
    }

    fn row_actions(&self, t: &Theme, p: &RowInfo, cx: &mut Context<Self>) -> AnyElement {
        let busy = |verb: &str| self.busy.contains(&format!("{verb}:{}", p.target));
        let target = p.target.clone();
        let name = p.name.clone();
        let n = p.instances;
        let worker = p.worker;
        let id_s = p.key.clone();
        let mut row = h_flex().gap(px(2.)).items_center();
        if busy("restart") || busy("start") || busy("stop") || busy("reload") || busy("delete") || busy("scale") {
            row = row.child(div().size(px(26.)).flex().items_center().justify_center().child(ui::spinner(SharedString::from(format!("b-{id_s}")), 12., t.dim)));
        } else if p.online {
            let (tg, nm) = (target.clone(), name.clone());
            row = row.child(ui::icon_button(t, SharedString::from(format!("rs-{id_s}")), "rotate-ccw", "Restart", |_, _, _| {}).on_click(cx.listener(move |v, _, _, cx| v.confirm_act("restart", tg.clone(), nm.clone(), n, worker, cx))));
        } else {
            let (tg, nm) = (target.clone(), name.clone());
            row = row.child(ui::icon_button(t, SharedString::from(format!("st-{id_s}")), "play", "Start", |_, _, _| {}).on_click(cx.listener(move |v, _, _, cx| v.act("start", tg.clone(), nm.clone(), cx))));
        }
        if let Some(id) = p.id {
            row = row.child(ui::icon_button(t, SharedString::from(format!("lg-{id_s}")), "scroll-text", "Logs", |_, _, _| {}).on_click(cx.listener(move |v, _, window, cx| v.open_drawer(id, DrawerTab::Logs, window, cx))));
        }
        if p.cluster && !worker {
            let (a, b) = (target.clone(), target.clone());
            let cores = self.probe.cores;
            row = row
                .child(ui::icon_button(t, SharedString::from(format!("sd-{id_s}")), "minus", &format!("Scale down (now {n})"), |_, _, _| {}).on_click(cx.listener(move |v, _, _, cx| {
                    if n <= 1 {
                        let weak = cx.entity().downgrade();
                        let a2 = a.clone();
                        overlay::confirm(cx, format!("Scale {a2} to 0?"), "This deletes every worker and removes the app from PM2.", None, "Scale to 0", true, move |_, cx| {
                            let a3 = a2.clone();
                            let _ = weak.update(cx, |v, cx| v.act("scale", format!("{} 0", sh_quote(&a3)), a3.clone(), cx));
                        });
                    } else {
                        v.act("scale", format!("{} {}", sh_quote(&a), n - 1), format!("{a} to {}", n - 1), cx)
                    }
                })))
                .child(ui::icon_button(t, SharedString::from(format!("su-{id_s}")), "plus", &format!("Scale up · {cores} cores available"), |_, _, _| {}).on_click(cx.listener(move |v, _, _, cx| v.act("scale", format!("{} {}", sh_quote(&b), n + 1), format!("{b} to {}", n + 1), cx))));
        }
        // More menu
        let weak = cx.entity().downgrade();
        let mut items: Vec<(&'static str, String, bool, Rc<dyn Fn(&mut Window, &mut App)>)> = vec![];
        let mk = |verb: &'static str, w: WeakEntity<Self>, tg: String, nm: String| -> Rc<dyn Fn(&mut Window, &mut App)> {
            Rc::new(move |_, cx: &mut App| {
                let (tg, nm) = (tg.clone(), nm.clone());
                let _ = w.update(cx, |v, cx| v.confirm_act(verb, tg, nm, n, worker, cx));
            })
        };
        if p.online {
            items.push(("square", "Stop".into(), false, mk("stop", weak.clone(), target.clone(), name.clone())));
        }
        if p.cluster || p.online {
            items.push(("refresh-cw", if p.cluster { "Reload (zero-downtime)".into() } else { "Reload".into() }, false, mk("reload", weak.clone(), target.clone(), name.clone())));
        }
        if let Some(id) = p.id {
            let w = weak.clone();
            items.push(("info", "View details".into(), false, Rc::new(move |window: &mut Window, cx: &mut App| {
                let _ = w.update(cx, |v, cx| v.open_drawer(id, DrawerTab::Overview, window, cx));
            })));
        }
        items.push(("trash-2", "Delete".into(), true, mk("delete", weak, target, name)));
        let tt = t.clone();
        row.child(ui::menu(t, format!("menu-{id_s}"), move |open| ui::icon_trigger(&tt, "ellipsis", open).into_any_element(), items)).into_any_element()
    }

    fn render_table(&mut self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        // Group by app name, keeping first-seen order.
        let mut order: Vec<String> = vec![];
        let mut groups: HashMap<String, Vec<Proc>> = HashMap::new();
        for p in &self.procs {
            if !groups.contains_key(&p.name) {
                order.push(p.name.clone());
            }
            groups.entry(p.name.clone()).or_default().push(p.clone());
        }
        let header = h_flex()
            .px(px(14.))
            .py(px(8.))
            .gap(px(10.))
            .child(div().w(px(36.)).child(ui::th(t, "ID")))
            .child(div().flex_1().child(ui::th(t, "NAME")))
            .child(div().w(px(96.)).child(ui::th(t, "STATUS")))
            .child(div().w(px(40.)).child(ui::th(t, "↺")))
            .child(div().w(px(84.)).child(ui::th(t, "MODE")))
            .child(div().w(px(70.)).child(ui::th(t, "CPU")))
            .child(div().w(px(80.)).child(ui::th(t, "MEMORY")))
            .child(div().w(px(84.)).child(ui::th(t, "UPTIME")))
            .child(div().w(px(150.)))
            .into_any_element();
        let mut rows = vec![header];
        for name in order {
            let ws = groups.remove(&name).unwrap_or_default();
            if ws.len() == 1 {
                let p = &ws[0];
                rows.push(self.proc_row(t, p, RowInfo::single(p), cx));
            } else {
                let info = RowInfo::group(&name, &ws);
                let open = self.expanded.contains(&name);
                rows.push(self.group_row(t, &ws, info, open, cx));
                if open {
                    for w in &ws {
                        rows.push(self.proc_row(t, w, RowInfo::worker(w), cx));
                    }
                }
            }
        }
        ui::card(t, rows).into_any_element()
    }

    fn status_pill(t: &Theme, status: &str) -> Div {
        let tone = match status {
            "online" => Tone::Success,
            "errored" => Tone::Danger,
            "launching" | "stopping" => Tone::Warn,
            _ => Tone::Muted,
        };
        ui::pill(t, status.to_owned(), tone)
    }

    fn proc_row(&self, t: &Theme, p: &Proc, info: RowInfo, cx: &mut Context<Self>) -> AnyElement {
        let id = p.id;
        let hover = t.row_hover;
        let indent = info.worker;
        let restarts_color = if p.restarts > 5 { t.danger } else if p.restarts > 0 { t.warn } else { t.dim };
        h_flex()
            .id(SharedString::from(format!("p-{}", info.key)))
            .px(px(14.))
            .py(px(7.))
            .gap(px(10.))
            .items_center()
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .on_click(cx.listener(move |v, _, window, cx| v.open_drawer(id, DrawerTab::Logs, window, cx)))
            .child(div().w(px(36.)).text_size(px(12.)).font_family(MONO).text_color(t.dim).child(p.id.to_string()))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .when(indent, |d| d.pl(px(16.)))
                    .child(div().truncate().text_size(px(13.)).font_weight(FontWeight::MEDIUM).child(if indent { format!("worker {}", p.id) } else { p.name.clone() }))
                    .child(div().truncate().text_size(px(11.)).font_family(MONO).text_color(t.dim).child(if p.cwd.is_empty() { p.script.clone() } else { format!("{} · {}", p.script, p.cwd) })),
            )
            .child(div().w(px(96.)).flex().child(Self::status_pill(t, &p.status)))
            .child(div().w(px(40.)).text_size(px(12.)).font_family(MONO).text_color(restarts_color).child(p.restarts.to_string()))
            .child(div().w(px(84.)).text_size(px(12.)).text_color(t.muted).child(format!("{} ×{}", p.mode, info.instances)))
            .child(div().w(px(70.)).text_size(px(12.)).font_family(MONO).text_color(if p.cpu > 50. { t.warn } else { t.foreground }).child(format!("{:.0}%", p.cpu)))
            .child(div().w(px(80.)).text_size(px(12.)).font_family(MONO).child(ui::bytes(p.memory)))
            .child(div().w(px(84.)).text_size(px(12.)).text_color(t.muted).child(uptime(p)))
            .child(div().w(px(150.)).flex().justify_end().on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()).child(self.row_actions(t, &info, cx)))
            .into_any_element()
    }

    fn group_row(&self, t: &Theme, ws: &[Proc], info: RowInfo, open: bool, cx: &mut Context<Self>) -> AnyElement {
        let name = info.name.clone();
        let hover = t.row_hover;
        let worst = ["errored", "stopped", "unknown"].into_iter().find(|s| ws.iter().any(|w| w.status == *s)).unwrap_or("online");
        let cpu: f64 = ws.iter().map(|w| w.cpu).sum();
        let mem: f64 = ws.iter().map(|w| w.memory).sum();
        let restarts: i64 = ws.iter().map(|w| w.restarts).sum();
        h_flex()
            .id(SharedString::from(format!("g-{name}")))
            .px(px(14.))
            .py(px(7.))
            .gap(px(10.))
            .items_center()
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .on_click(cx.listener(move |v, _, _, cx| {
                if !v.expanded.remove(&name) {
                    v.expanded.insert(name.clone());
                }
                cx.notify();
            }))
            .child(div().w(px(36.)).child(ui::icon(if open { "chevron-down" } else { "chevron-right" }, 12., t.dim)))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().truncate().text_size(px(13.)).font_weight(FontWeight::MEDIUM).child(info.name.clone()))
                    .child(div().text_size(px(11.)).font_family(MONO).text_color(t.dim).child(format!("{} instances · {}", ws.len(), ws[0].script))),
            )
            .child(div().w(px(96.)).flex().child(Self::status_pill(t, worst)))
            .child(div().w(px(40.)).text_size(px(12.)).font_family(MONO).text_color(if restarts > 5 { t.danger } else { t.dim }).child(restarts.to_string()))
            .child(div().w(px(84.)).text_size(px(12.)).text_color(t.muted).child(format!("{} ×{}", ws[0].mode, ws.len())))
            .child(div().w(px(70.)).text_size(px(12.)).font_family(MONO).child(format!("{cpu:.0}%")))
            .child(div().w(px(80.)).text_size(px(12.)).font_family(MONO).child(ui::bytes(mem)))
            .child(div().w(px(84.)))
            .child(div().w(px(150.)).flex().justify_end().on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()).child(self.row_actions(t, &info, cx)))
            .into_any_element()
    }
}

#[derive(Clone)]
struct RowInfo {
    key: String,
    target: String,
    name: String,
    id: Option<i64>,
    instances: usize,
    online: bool,
    cluster: bool,
    worker: bool,
}

impl RowInfo {
    fn single(p: &Proc) -> Self {
        RowInfo { key: p.id.to_string(), target: p.name.clone(), name: p.name.clone(), id: Some(p.id), instances: 1, online: p.online(), cluster: p.mode == "cluster", worker: false }
    }
    fn worker(p: &Proc) -> Self {
        RowInfo { key: format!("w{}", p.id), target: p.id.to_string(), name: p.name.clone(), id: Some(p.id), instances: 1, online: p.online(), cluster: p.mode == "cluster", worker: true }
    }
    fn group(name: &str, ws: &[Proc]) -> Self {
        RowInfo { key: format!("g{name}"), target: name.to_owned(), name: name.to_owned(), id: None, instances: ws.len(), online: ws.iter().any(|w| w.online()), cluster: ws[0].mode == "cluster", worker: false }
    }
}

impl Render for Pm2View {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        if let Some(el) = self.render_not_ready(&t, cx) {
            return div().size_full().child(el).into_any_element();
        }
        let online = self.procs.iter().filter(|p| p.online()).count();
        let errored = self.procs.iter().filter(|p| p.status == "errored").count();
        let stopped = self.procs.iter().filter(|p| p.status == "stopped").count();
        let cpu: f64 = self.procs.iter().map(|p| p.cpu).sum::<f64>() + 0.0;
        let mem: f64 = self.procs.iter().map(|p| p.memory).sum::<f64>() + 0.0;
        let busy_all = self.busy.contains("restart-all:all");
        let header = ui::page_header(
            &t,
            "PM2 Processes",
            Some(format!("Processes of {} · PM2 runs one list per OS user", self.probe.user).into()),
            vec![
                ui::button("save", "Save list").icon("save").loading(self.busy.contains("save:list")).tooltip("pm2 save: remember this list for resurrect and boot").on_click(cx.listener(|v, _, _, cx| v.act("save", "list".into(), "list".into(), cx))).render(&t).into_any_element(),
                ui::primary("restart-all", "Restart all")
                    .icon("rotate-ccw")
                    .loading(busy_all)
                    .disabled(self.procs.is_empty())
                    .on_click(cx.listener(|v, _, _, cx| v.confirm_act("restart-all", "all".into(), "all".into(), 0, false, cx)))
                    .render(&t)
                    .into_any_element(),
            ],
        );
        let loaded = self.loaded;
        let stat = |label: &str, value: String, color: Hsla, icon: &str, hint: String| {
            if loaded { ui::tile(&t, icon, color, label, value, hint) } else { ui::tile(&t, icon, t.dim, label, "—", "Reading…") }
        };
        let totals = h_flex()
            .gap(px(10.))
            .flex_wrap()
            .child(stat("Online", online.to_string(), t.success, "circle-play", "running now".into()))
            .child(stat("Errored", errored.to_string(), if errored > 0 { t.danger } else { t.dim }, "circle-alert", if errored > 0 { "need a look".into() } else { "none".into() }))
            .child(stat("Stopped", stopped.to_string(), t.idle, "circle-stop", "not running".into()))
            .child(stat("CPU", format!("{cpu:.1}%"), t.accent, "cpu", "all processes".into()))
            .child(stat("Memory", ui::bytes(mem), t.working, "memory-stick", "all processes".into()));
        let body: AnyElement = if !self.loaded {
            v_flex().gap(px(8.)).children((0..4).map(|_| ui::skeleton(&t, relative(1.).into(), 40.))).into_any_element()
        } else if self.procs.is_empty() && self.list_error.is_none() {
            ui::empty_state(
                &t,
                "activity",
                "No PM2 processes yet",
                format!("Start an app in the Terminal with `pm2 start app.js` and it shows up here by itself. This list shows only the processes of {}.", self.probe.user),
                vec![ui::button("open-term", "Open Terminal").icon("square-terminal").on_click(cx.listener(|v, _, window, cx| {
                    let _ = v.ctx.workspace.update(cx, |w, cx| w.select(Section::Terminal, window, cx));
                })).render(&t).into_any_element()],
            )
            .into_any_element()
        } else {
            self.render_table(&t, cx)
        };
        let boot = h_flex()
            .p(px(14.))
            .gap(px(12.))
            .items_center()
            .rounded(px(10.))
            .border_1()
            .border_color(t.subtle_border)
            .bg(t.card)
            .child(ui::icon("power", 16., if self.boot == Some(true) { t.success } else { t.dim }))
            .child(
                v_flex()
                    .flex_1()
                    .child(div().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).child("Start on boot"))
                    .child(div().text_size(px(12.)).text_color(t.muted).child(match self.boot {
                        Some(true) => "Enabled: a systemd service brings the saved process list back after any reboot.".to_owned(),
                        Some(false) => "Disabled: processes will not come back by themselves if the server restarts.".to_owned(),
                        None => "Checking…".to_owned(),
                    })),
            )
            .child(if self.boot_busy {
                ui::spinner("boot-busy", 14., t.dim).into_any_element()
            } else {
                ui::toggle(&t, "boot-toggle", self.boot == Some(true), |_, _, _| {}).on_click(cx.listener(|v, _, _, cx| v.toggle_boot(cx))).into_any_element()
            });
        super::page("pm2")
            .child(
                v_flex()
                    .gap(px(16.))
                    .child(header)
                    .child(totals)
                    .when_some(self.list_error.clone(), |d, e| d.child(ui::notice(&t, Tone::Danger, "circle-alert", e, Some(ui::button("rp", "Retry").small().on_click(cx.listener(|v, _, _, cx| v.fetch(cx))).render(&t).into_any_element()))))
                    .child(body)
                    .child(boot),
            )
            .into_any_element()
    }
}

// ---- drawer ----

#[derive(Clone, Copy, PartialEq)]
enum DrawerTab {
    Logs,
    Overview,
}

#[derive(Clone)]
struct LogLine {
    text: SharedString,
    level: Option<Level>,
}

pub struct Drawer {
    ctx: Ctx,
    parent: WeakEntity<Pm2View>,
    id: i64,
    tab: DrawerTab,
    pm2: String,
    prefix: String,
    proc_: Option<Proc>,
    hist: (Vec<f32>, Vec<f32>),
    lines: Vec<LogLine>,
    partial: String,
    list: ListState,
    following: bool,
    n_lines: usize,
    query: Entity<InputState>,
    q: String,
    levels: HashSet<Level>,
    visible: Vec<usize>,
    got_output: bool,
    stream: Option<StreamHandle>,
    _rx: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

impl Drawer {
    #[allow(clippy::too_many_arguments)]
    fn new(ctx: Ctx, parent: WeakEntity<Pm2View>, id: i64, tab: DrawerTab, pm2: String, prefix: String, procs: &[Proc], hist: &HashMap<i64, (VecDeque<f32>, VecDeque<f32>)>, window: &mut Window, cx: &mut Context<Self>) -> Self {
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
        let mut d = Drawer {
            ctx,
            parent,
            id,
            tab,
            pm2,
            prefix,
            proc_: None,
            hist: (vec![], vec![]),
            lines: vec![],
            partial: String::new(),
            list,
            following: false,
            n_lines: 200,
            query,
            q: String::new(),
            levels: HashSet::new(),
            visible: vec![],
            got_output: false,
            stream: None,
            _rx: None,
            _subs: vec![sub],
        };
        d.refresh(procs, hist, cx);
        d.follow(cx);
        d
    }

    fn refresh(&mut self, procs: &[Proc], hist: &HashMap<i64, (VecDeque<f32>, VecDeque<f32>)>, cx: &mut Context<Self>) {
        self.proc_ = procs.iter().find(|p| p.id == self.id).cloned();
        if let Some(h) = hist.get(&self.id) {
            self.hist = (h.0.iter().copied().collect(), h.1.iter().copied().collect());
        }
        cx.notify();
    }

    fn follow(&mut self, cx: &mut Context<Self>) {
        self.stream.take();
        self._rx.take();
        self.lines.clear();
        self.partial.clear();
        self.got_output = false;
        self.refilter();
        let cmd = format!("{} {} logs {} --raw --lines {} 2>&1", self.prefix.replace(&format!(" {}", sh_quote(&self.pm2)), ""), sh_quote(&self.pm2), self.id, self.n_lines);
        let (tx, rx) = async_channel::unbounded::<String>();
        match self.ctx.session.stream(&cmd, false, move |c| tx.send_blocking(c.to_owned()).is_ok()) {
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
                if this.update(cx, |d, cx| {
                    d.ingest(&chunk);
                    cx.notify();
                }).is_err() {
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

    fn ingest(&mut self, text: &str) {
        self.partial.push_str(&strip_ansi(text));
        let mut parts: Vec<String> = self.partial.split('\n').map(|s| s.trim_end_matches('\r').to_owned()).collect();
        self.partial = parts.pop().unwrap_or_default();
        let mut prev = self.lines.last().and_then(|l| l.level);
        let start = self.lines.len();
        for raw in parts {
            if raw.starts_with("[TAILING]") {
                continue;
            }
            self.got_output = true;
            let level = if is_continuation(&raw) { prev } else { detect_level(&raw) };
            prev = level;
            self.lines.push(LogLine { text: raw.into(), level });
        }
        if self.lines.len() > 6000 {
            self.lines.drain(..1000);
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

    fn act(&mut self, verb: &'static str, cx: &mut Context<Self>) {
        let Some(p) = self.proc_.clone() else { return };
        let _ = self.parent.update(cx, |v, cx| {
            if verb == "start" {
                v.act("start", p.id.to_string(), p.name.clone(), cx)
            } else {
                v.confirm_act(verb, p.id.to_string(), p.name.clone(), 1, true, cx)
            }
        });
    }

    fn render_line(&self, ix: usize, t: &Theme) -> AnyElement {
        let Some(l) = self.visible.get(ix).and_then(|&i| self.lines.get(i)) else { return div().into_any_element() };
        let warnish = matches!(l.level, Some(Level::Wrn) | Some(Level::Err));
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
            .child(div().flex_1().min_w_0().text_color(t.terminal_foreground).child(l.text.clone()))
            .into_any_element()
    }
}

impl Drop for Drawer {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Render for Drawer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let size = window.viewport_size();
        let Some(p) = self.proc_.clone() else {
            return overlay::frame(&t, "Process", 520., div().text_size(px(12.5)).text_color(t.muted).child("This process is no longer in PM2's list."), vec![ui::button("close", "Close").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element()]);
        };
        let tabs = ui::segmented(&t, "dtab", &[(DrawerTab::Logs, "Logs"), (DrawerTab::Overview, "Overview")], &self.tab, {
            let e = cx.entity().downgrade();
            move |v, _, cx| {
                let _ = e.update(cx, |d, cx| {
                    d.tab = v;
                    cx.notify();
                });
            }
        });
        let actions = h_flex()
            .gap(px(6.))
            .when(p.online(), |d| {
                d.child(ui::button("d-restart", "Restart").icon("rotate-ccw").small().on_click(cx.listener(|d, _, _, cx| d.act("restart", cx))).render(&t))
                    .child(ui::button("d-reload", "Reload").icon("refresh-cw").small().on_click(cx.listener(|d, _, _, cx| d.act("reload", cx))).render(&t))
                    .child(ui::button("d-stop", "Stop").icon("square").small().on_click(cx.listener(|d, _, _, cx| d.act("stop", cx))).render(&t))
            })
            .when(!p.online(), |d| d.child(ui::primary("d-start", "Start").icon("play").small().on_click(cx.listener(|d, _, _, cx| d.act("start", cx))).render(&t)))
            .when(p.mode != "cluster", |d| d.child(ui::button("d-del", "Delete").icon("trash-2").small().kind(ui::Kind::Danger).on_click(cx.listener(|d, _, _, cx| d.act("delete", cx))).render(&t)));
        let head = v_flex()
            .gap(px(6.))
            .child(
                h_flex()
                    .gap(px(8.))
                    .items_center()
                    .child(Pm2View::status_pill(&t, &p.status))
                    .child(div().text_size(px(12.)).font_family(MONO).text_color(t.dim).child(format!("id {} · pid {} · {} · up {}", p.id, if p.pid > 0 { p.pid.to_string() } else { "—".into() }, p.mode, uptime(&p))))
                    .child(div().flex_1())
                    .child(actions),
            )
            .child(tabs);
        let body: AnyElement = match self.tab {
            DrawerTab::Overview => {
                let tile = |label: &str, value: String, spark: Option<(Vec<f32>, Hsla)>| {
                    v_flex()
                        .flex_1()
                        .min_w(px(150.))
                        .p(px(12.))
                        .gap(px(4.))
                        .rounded(px(8.))
                        .border_1()
                        .border_color(t.subtle_border)
                        .bg(t.card)
                        .child(div().text_size(px(10.5)).font_weight(FontWeight::MEDIUM).text_color(t.dim).child(label.to_uppercase()))
                        .child(div().text_size(px(18.)).font_weight(FontWeight::SEMIBOLD).child(value))
                        .child(match spark {
                            Some((s, c)) if s.len() > 1 => ui::sparkline(ui::spark_scale(&s), c, 0., 26.).into_any_element(),
                            Some(_) => div().h(px(26.)).flex().items_end().text_size(px(10.5)).text_color(t.dim).child("History builds while this stays open").into_any_element(),
                            None => div().h(px(26.)).into_any_element(),
                        })
                };
                let axm = p.axm.clone();
                v_flex()
                    .id("d-ov")
                    .flex_1()
                    .overflow_y_scroll()
                    .gap(px(14.))
                    .child(
                        h_flex()
                            .gap(px(10.))
                            .flex_wrap()
                            .items_stretch()
                            .child(tile("CPU", format!("{:.0}%", p.cpu), Some((self.hist.0.clone(), t.accent))))
                            .child(tile("Memory", ui::bytes(p.memory), Some((self.hist.1.clone(), t.working))))
                            .child(tile("Restarts", p.restarts.to_string(), None))
                            .child(tile("Uptime", uptime(&p), None)),
                    )
                    .child(ui::group(
                        &t,
                        format!("Node.js runtime{}", if p.node_version.is_empty() { String::new() } else { format!(" · v{}", p.node_version) }),
                        if axm.is_empty() {
                            vec![div().p(px(14.)).text_size(px(12.)).text_color(t.muted).child("No runtime metrics for this process. Heap and event-loop numbers come from the @pm2/io agent, which PM2 only injects when it launches a Node script itself (not `pm2 start npm -- start`).").into_any_element()]
                        } else {
                            axm.iter().map(|(k, v, u)| ui::row(&t, k.clone(), None, Some(div().text_size(px(12.5)).font_family(MONO).child(format!("{v} {u}").trim().to_owned()).into_any_element())).into_any_element()).collect()
                        },
                        None,
                    ))
                    .child(ui::group(
                        &t,
                        "Process",
                        vec![
                            ui::row(&t, "Script", None, Some(div().text_size(px(12.)).font_family(MONO).child(p.script.clone()).into_any_element())).into_any_element(),
                            ui::row(&t, "Working directory", None, Some(div().text_size(px(12.)).font_family(MONO).child(p.cwd.clone()).into_any_element())).into_any_element(),
                            ui::row(&t, "NODE_ENV", None, Some(div().text_size(px(12.)).font_family(MONO).child(p.node_env.clone()).into_any_element())).into_any_element(),
                            ui::row(&t, "Max memory restart", None, Some(div().text_size(px(12.)).child(if p.max_mem.is_empty() { "not set".to_owned() } else { p.max_mem.clone() }).into_any_element())).into_any_element(),
                            ui::row(&t, "Watch & reload", None, Some(div().text_size(px(12.)).child(if p.watch { "on" } else { "off" }).into_any_element())).into_any_element(),
                            ui::row(&t, "Autorestart", None, Some(div().text_size(px(12.)).child(if p.autorestart { "on" } else { "off" }).into_any_element())).into_any_element(),
                        ],
                        None,
                    ))
                    .into_any_element()
            }
            DrawerTab::Logs => {
                let this = cx.entity().downgrade();
                let tt = t.clone();
                let e = cx.entity().downgrade();
                let lines_dd = ui::dropdown(&t, "d-lines", Some("lines"), [100usize, 200, 500, 1000, 5000].iter().map(|n| (*n, n.to_string())).collect(), &self.n_lines, move |n, _, cx| {
                    let _ = e.update(cx, |d, cx| {
                        d.n_lines = n;
                        d.follow(cx);
                    });
                });
                let chips = h_flex().gap(px(4.)).children(Level::ALL.iter().map(|l| {
                    let on = self.levels.contains(l);
                    let l2 = *l;
                    div()
                        .id(SharedString::from(format!("dl-{}", l.tag())))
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
                            .child(div().w(px(200.)).child(ui::text_field(&t, "d-search", &self.query)))
                            .child(div().flex_1())
                            .child(if self.following {
                                h_flex().gap(px(5.)).items_center().child(ui::dot(t.success, 6.)).child(div().text_size(px(11.)).text_color(t.success).child("Live")).into_any_element()
                            } else {
                                ui::button("d-follow", "Follow").icon("play").small().on_click(cx.listener(|d, _, _, cx| d.follow(cx))).render(&t).into_any_element()
                            })
                            .child(ui::icon_button(&t, "d-clear", "eraser", "Clear view", |_, _, _| {}).on_click(cx.listener(|d, _, _, cx| {
                                d.lines.clear();
                                d.refilter();
                                cx.notify();
                            }))),
                    )
                    .child(if self.following && !self.got_output {
                        div().flex_1().flex().items_center().justify_center().child(h_flex().gap(px(8.)).items_center().child(ui::spinner("d-load", 14., t.dim)).child(div().text_size(px(12.)).text_color(t.muted).child(format!("Reading the last {} lines… big log files take a few seconds.", self.n_lines)))).into_any_element()
                    } else if self.lines.is_empty() {
                        div().flex_1().flex().items_center().justify_center().text_size(px(12.)).text_color(t.dim).child(if self.following { "No output yet. New lines show here." } else { "Not following." }).into_any_element()
                    } else {
                        list(self.list.clone(), move |ix, _, cx| match this.upgrade() {
                            Some(e) => e.read(cx).render_line(ix, &tt),
                            None => div().into_any_element(),
                        })
                        .flex_1()
                        .py(px(6.))
                        .into_any_element()
                    })
                    .into_any_element()
            }
        };
        let w = (size.width.as_f32() * 0.82).clamp(640., 1200.);
        let h = (size.height.as_f32() * 0.78).max(420.);
        overlay::frame(&t, p.name.clone(), w, v_flex().h(px(h)).gap(px(12.)).child(head).child(body), vec![ui::button("d-close", "Close").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element()])
    }
}

// ---- parsing ----

static BIN_MISSING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)command not found|No such file or directory|env: ['"]?node['"]?: No such file"#).unwrap());

fn split_exit(o: &Output) -> (String, Option<i32>, String) {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"__PM2_EXIT__(\d+)\s*$").unwrap());
    let s = o.stdout.trim_end();
    match RE.captures(s) {
        Some(c) => (s[..c.get(0).unwrap().start()].to_owned(), c[1].parse().ok(), o.stderr.clone()),
        None => (s.to_owned(), None, o.stderr.clone()),
    }
}

fn parse_probe(out: &str) -> (Probe, State) {
    let (text, code) = {
        static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"__PM2_EXIT__(\d+)\s*$").unwrap());
        let s = out.trim_end();
        match RE.captures(s) {
            Some(c) => (s[..c.get(0).unwrap().start()].to_owned(), c[1].parse::<i32>().ok()),
            None => (s.to_owned(), None),
        }
    };
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let last = |pre: &str| lines.iter().rev().find_map(|l| l.strip_prefix(pre)).map(|s| s.to_owned());
    let mut p = Probe {
        user: last("PM2_USER=").unwrap_or_default(),
        home: last("PM2_HOME_DIR=").unwrap_or_default(),
        node_options: last("PM2_NODE_OPTIONS=").unwrap_or_default(),
        inaccessible: last("PM2_NO_ACCESS="),
        login_shell: last("PM2_LOGIN_SHELL=").unwrap_or_default(),
        probe_dir: last("PM2_PROBE_DIR=").unwrap_or_default(),
        raw: text.clone(),
        cores: 1,
        ..Default::default()
    };
    if !lines.iter().any(|l| l.starts_with("PM2_SHELL_OK")) {
        p.readonly = Some("shell-blocked".into());
    } else {
        let blocked: Vec<String> = lines.iter().filter_map(|l| l.strip_prefix("PM2_BLOCKED=")).map(|s| s.to_owned()).collect();
        p.readonly = ["login-shell", "restricted-shell", "no-home", "not-writable"].into_iter().find(|r| blocked.iter().any(|b| b == r)).map(|s| s.to_owned());
    }
    let rest: Vec<&str> = lines.iter().copied().filter(|l| !["PM2_USER=", "PM2_HOME_DIR=", "PM2_NODE_OPTIONS=", "PM2_NO_ACCESS=", "PM2_SHELL_OK", "PM2_BLOCKED=", "PM2_LOGIN_SHELL=", "PM2_PROBE_DIR="].iter().any(|pre| l.starts_with(pre))).collect();
    p.cores = rest.iter().rev().find(|l| l.chars().all(|c| c.is_ascii_digit())).and_then(|l| l.parse().ok()).unwrap_or(1).max(1);
    let node = rest.iter().rev().find(|l| l.starts_with('/') && l.ends_with("/node")).map(|s| s.to_string());
    p.node_dir = node.map(|n| n.trim_end_matches("/node").to_owned());
    p.pm2 = if rest.iter().any(|l| l.contains("PM2_NOT_INSTALLED")) { None } else { rest.iter().rev().find(|l| l.starts_with('/') && l.ends_with("/pm2")).map(|s| s.to_string()) };
    let state = if p.readonly.is_some() {
        State::ReadOnly
    } else if code.is_none() {
        State::Error("The server's reply was cut short before the check finished, so pm2 could not be detected. This is usually a slow login shell. Try again.".into())
    } else if p.node_dir.is_none() {
        p.pm2 = None;
        State::Missing { node: true }
    } else if p.pm2.is_some() {
        State::Ready
    } else if p.inaccessible.is_some() {
        State::Inaccessible
    } else {
        State::Missing { node: false }
    };
    (p, state)
}

fn parse_jlist(text: &str) -> Option<Vec<Proc>> {
    static START: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[\s*[\{\]]").unwrap());
    let start = START.find(text)?.start();
    let end = text.rfind(']')?;
    let arr: Vec<serde_json::Value> = serde_json::from_str(&text[start..=end]).ok()?;
    let now = crate::store::now() * 1000;
    Some(
        arr.iter()
            .map(|p| {
                let env = &p["pm2_env"];
                let s = |v: &serde_json::Value| v.as_str().unwrap_or("").to_owned();
                let status = env["status"].as_str().unwrap_or("unknown").to_owned();
                let mut axm = vec![];
                if let Some(m) = env["axm_monitor"].as_object() {
                    for (k, v) in m {
                        let val = v.get("value").map(|x| if let Some(s) = x.as_str() { s.to_owned() } else { x.to_string() }).unwrap_or_default();
                        axm.push((k.clone(), val, v.get("unit").and_then(|u| u.as_str()).unwrap_or("").to_owned()));
                    }
                }
                Proc {
                    id: p["pm_id"].as_i64().unwrap_or(-1),
                    name: p["name"].as_str().filter(|s| !s.is_empty()).unwrap_or("—").to_owned(),
                    script: env["pm_exec_path"].as_str().map(|x| x.rsplit('/').next().unwrap_or(x).to_owned()).unwrap_or_default(),
                    mode: env["exec_mode"].as_str().unwrap_or("").replace("_mode", "").to_string().chars().collect::<String>().pipe_or("fork"),
                    cpu: p["monit"]["cpu"].as_f64().unwrap_or(0.),
                    memory: p["monit"]["memory"].as_f64().unwrap_or(0.),
                    restarts: env["restart_time"].as_i64().unwrap_or(0),
                    pid: p["pid"].as_i64().unwrap_or(0),
                    uptime_ms: (status == "online").then(|| env["pm_uptime"].as_i64().map(|u| now - u)).flatten(),
                    node_env: env["NODE_ENV"].as_str().or(env["env"]["NODE_ENV"].as_str()).unwrap_or("—").to_owned(),
                    node_version: s(&env["node_version"]).trim_start_matches('v').to_owned(),
                    max_mem: env["max_memory_restart"].as_f64().map(ui::bytes).unwrap_or_default(),
                    watch: env["watch"].as_bool().unwrap_or(false),
                    autorestart: env["autorestart"].as_bool() != Some(false),
                    cwd: s(&env["pm_cwd"]),
                    axm,
                    status,
                }
            })
            .collect(),
    )
}

trait PipeOr {
    fn pipe_or(self, d: &str) -> String;
}
impl PipeOr for String {
    fn pipe_or(self, d: &str) -> String {
        if self.is_empty() { d.to_owned() } else { self }
    }
}

fn uptime(p: &Proc) -> String {
    match p.uptime_ms {
        Some(ms) if ms > 0 => {
            let m = ms / 60000;
            if m >= 1440 {
                format!("{}d {}h", m / 1440, (m % 1440) / 60)
            } else if m >= 60 {
                format!("{}h {}m", m / 60, m % 60)
            } else {
                format!("{m}m")
            }
        }
        _ => "—".into(),
    }
}

fn push(h: &mut VecDeque<f32>, v: f32) {
    if h.len() >= 60 {
        h.pop_front();
    }
    h.push_back(v);
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

fn classify_install(log: &str) -> String {
    let rules: [(&str, &str); 7] = [
        (r"(?i)error while loading shared libraries", "Node.js was installed but can't start, because this server is missing a system library it needs. Install it with “For everyone on this server”."),
        (r"(?i)is not in the sudoers file|not allowed to run sudo|may not run sudo", "This account isn't allowed to use sudo. Ask your server administrator for sudo access, or install just for this user."),
        (r"(?i)sorry, try again|incorrect password", "That sudo password was not correct. Try again."),
        (r"(?i)EACCES|permission denied|cannot create directory|Read-only file system|Operation not permitted", "You don't have permission to write to that folder, so the install couldn't be saved. Try “For everyone on this server”."),
        (r"(?i)could not resolve|temporary failure in name resolution|network is unreachable|connection timed out|ETIMEDOUT|ENOTFOUND|EAI_AGAIN", "The server couldn't reach the internet to download the files. Check its internet access, proxy or firewall, then try again."),
        (r"(?i)no space left on device|ENOSPC", "The server has run out of disk space. Free up space and try again."),
        (r"(?i)command not found", "A command the install needs isn't installed on this server. The server's output below names it."),
    ];
    for (re, msg) in rules {
        if Regex::new(re).unwrap().is_match(log) {
            return msg.to_owned();
        }
    }
    "The install did not finish. The server's own output is below.".to_owned()
}

#[cfg(test)]
mod tests {
    use super::{State, parse_jlist, parse_probe};

    #[test]
    fn probe_ready() {
        let out = "PM2_SHELL_OK\nPM2_LOGIN_SHELL=/bin/bash\nPM2_PROBE_DIR=/home/u/.pm2\n/home/u/.nvm/versions/node/v20.1.0/bin/pm2\n/home/u/.nvm/versions/node/v20.1.0/bin/node\n4\nPM2_USER=u\nPM2_HOME_DIR=/home/u\nPM2_NODE_OPTIONS=\n__PM2_EXIT__0\n";
        let (p, s) = parse_probe(out);
        assert!(s == State::Ready);
        assert_eq!(p.cores, 4);
        assert_eq!(p.node_dir.as_deref(), Some("/home/u/.nvm/versions/node/v20.1.0/bin"));
    }

    #[test]
    fn probe_missing() {
        let (_, s) = parse_probe("PM2_SHELL_OK\nPM2_NOT_INSTALLED\nNODE_NOT_FOUND\n2\nPM2_USER=u\n__PM2_EXIT__0");
        assert!(s == State::Missing { node: true });
    }

    #[test]
    fn jlist() {
        let j = r#"warn something
[{"pm_id":0,"name":"web","pid":12,"monit":{"cpu":3,"memory":1048576},"pm2_env":{"status":"online","exec_mode":"cluster_mode","pm_exec_path":"/app/server.js","restart_time":2,"pm_uptime":1}}]"#;
        let v = parse_jlist(j).unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].mode, "cluster");
        assert_eq!(v[0].script, "server.js");
    }
}
