//! Deployments: a guided "deploy a Git repo" run (clone, .env, Node, install,
//! build, PM2, health check, nginx + Let's Encrypt), with live step progress,
//! retry from the failed step, and a local history that supports one-click
//! redeploys (pull, install, build, restart).

use super::{Ctx, ensure_sudo, is_visible};
use crate::overlay;
use crate::ssh::{StreamHandle, sh_quote};
use crate::theme::{MONO, Theme, alpha};
use crate::ui::{self, Tone};
use crate::workspace::Section;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::input::{InputEvent, InputState};
use gpui_base::{h_flex, v_flex};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::rc::Rc;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

const ENV: &str = r#"export NVM_DIR="${NVM_DIR:-$HOME/.nvm}"; [ -s "$NVM_DIR/nvm.sh" ] && . "$NVM_DIR/nvm.sh" >/dev/null 2>&1; command -v fnm >/dev/null 2>&1 && eval "$(fnm env 2>/dev/null)"; export PATH="$HOME/.volta/bin:$HOME/.local/bin:/usr/local/bin:/usr/bin:/usr/local/sbin:$PATH""#;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
enum AppType {
    Node,
    React,
    Next,
    Static,
}

impl AppType {
    fn label(self) -> &'static str {
        match self {
            AppType::Node => "Node.js",
            AppType::React => "React / Vite",
            AppType::Next => "Next.js",
            AppType::Static => "Static folder",
        }
    }
    fn defaults(self) -> (&'static str, &'static str, &'static str) {
        match self {
            AppType::Node => ("npm install", "", "npm start"),
            AppType::React => ("npm install", "npm run build", "dist"),
            AppType::Next => ("npm install", "npm run build", "npm start"),
            AppType::Static => ("", "", "."),
        }
    }
    /// React and static sites are served as files; the "start" field is the folder.
    fn serves_folder(self) -> bool {
        matches!(self, AppType::React | AppType::Static)
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
struct Plan {
    name: String,
    env: String,
    repo: String,
    branch: String,
    app_type: AppType,
    node: String,
    install: String,
    build: String,
    start: String,
    port: u16,
    #[serde(default)]
    envs: Vec<(String, String)>,
    domain: String,
    ssl_email: String,
}

impl Plan {
    fn slug(&self) -> String {
        static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^a-z0-9]+").unwrap());
        let s = RE.replace_all(&format!("{}-{}", self.env, self.name).to_lowercase(), "-").trim_matches('-').to_owned();
        s.chars().take(60).collect()
    }
    /// Remote folder, relative to $HOME so it expands on the server.
    fn dir(&self) -> String {
        format!("$HOME/apps/{}", self.slug())
    }
    fn shown_dir(&self) -> String {
        format!("~/apps/{}", self.slug())
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    plan: Plan,
    at: i64,
    ok: bool,
    port: u16,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Check,
    InstallGit,
    Clone,
    Pull,
    EnvFile,
    Node,
    Install,
    Build,
    Start,
    Restart,
    Health,
    Proxy,
    Ssl,
}

impl Kind {
    fn title(self) -> &'static str {
        match self {
            Kind::Check => "Check the server",
            Kind::InstallGit => "Install git",
            Kind::Clone => "Clone the repository",
            Kind::Pull => "Pull the latest code",
            Kind::EnvFile => "Write .env",
            Kind::Node => "Node.js and PM2",
            Kind::Install => "Install dependencies",
            Kind::Build => "Build",
            Kind::Start => "Start with PM2",
            Kind::Restart => "Restart with PM2",
            Kind::Health => "Health check",
            Kind::Proxy => "nginx reverse proxy",
            Kind::Ssl => "HTTPS certificate",
        }
    }
    fn root(self) -> bool {
        matches!(self, Kind::InstallGit | Kind::Proxy | Kind::Ssl)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Status {
    Pending,
    Running,
    Done,
    Warn,
    Skipped,
    Failed,
}

struct Step {
    kind: Kind,
    status: Status,
    started: Option<Instant>,
    secs: Option<f32>,
    first_line: usize,
    note: Option<String>,
}

struct Run {
    plan: Plan,
    redeploy: bool,
    port: u16,
    steps: Vec<Step>,
    cur: Option<usize>,
    lines: Vec<(SharedString, bool)>,
    partial: String,
    step_out: String,
    stream: Option<StreamHandle>,
    finished: Option<bool>,
    started: Instant,
    ended: Option<Instant>,
    sudo: bool,
    _task: Option<Task<()>>,
}

pub struct DeploymentsView {
    ctx: Ctx,
    history: Vec<Record>,
    run: Option<Run>,
    log: ListState,
    _tick: Task<()>,
}

fn history_file(ctx: &Ctx) -> String {
    format!("deploys-{}", ctx.server.id)
}

fn mask_url(url: &str) -> String {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(https?://)[^@/\s]+@").unwrap());
    RE.replace(url, "${1}•••@").into_owned()
}

impl DeploymentsView {
    pub fn new(ctx: Ctx, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let history = serde_json::from_value(crate::store::load_json(&history_file(&ctx))).unwrap_or_default();
        let log = ListState::new(0, ListAlignment::Top, px(400.));
        log.set_follow_mode(FollowMode::Tail);
        // Re-render once a second while a run is going, for the elapsed timers.
        let tick = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let alive = this
                    .update(cx, |v, cx| {
                        if v.run.as_ref().is_some_and(|r| r.finished.is_none()) && is_visible(&v.ctx, Section::Deployments, cx) {
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        });
        DeploymentsView { ctx, history, run: None, log, _tick: tick }
    }

    fn save_history(&self) {
        crate::store::save_json(&history_file(&self.ctx), &serde_json::to_value(&self.history).unwrap_or_default());
    }

    fn open_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.run.as_ref().is_some_and(|r| r.finished.is_none()) {
            overlay::err(cx, "A deployment is already running on this server.");
            return;
        }
        let weak = cx.entity().downgrade();
        let taken: Vec<String> = self.history.iter().map(|r| r.plan.slug()).collect();
        let form = cx.new(|cx| DeployForm::new(taken, Rc::new(move |plan, _, cx: &mut App| {
            overlay::close_modal(cx);
            let _ = weak.update(cx, |v, cx| v.start(plan, false, cx));
        }), window, cx));
        overlay::open_modal(cx, form.into());
    }

    fn start(&mut self, plan: Plan, redeploy: bool, cx: &mut Context<Self>) {
        let mut kinds = if redeploy {
            vec![Kind::Pull, Kind::EnvFile, Kind::Node, Kind::Install, Kind::Build, Kind::Restart, Kind::Health]
        } else {
            vec![Kind::Check, Kind::Clone, Kind::EnvFile, Kind::Node, Kind::Install, Kind::Build, Kind::Start, Kind::Health]
        };
        if !plan.domain.is_empty() && !redeploy {
            kinds.push(Kind::Proxy);
            if !plan.ssl_email.is_empty() {
                kinds.push(Kind::Ssl);
            }
        }
        let needs_root = kinds.iter().any(|k| k.root());
        let port = plan.port;
        self.run = Some(Run {
            plan,
            redeploy,
            port,
            steps: kinds.into_iter().map(|kind| Step { kind, status: Status::Pending, started: None, secs: None, first_line: 0, note: None }).collect(),
            cur: None,
            lines: vec![],
            partial: String::new(),
            step_out: String::new(),
            stream: None,
            finished: None,
            started: Instant::now(),
            ended: None,
            sudo: false,
            _task: None,
        });
        self.log.reset(0);
        self.log.set_follow_mode(FollowMode::Tail);
        cx.notify();
        if needs_root {
            self.say("Checking sudo for the root steps (git, nginx, certbot)…", false);
            let s = self.ctx.session.clone();
            ensure_sudo(cx, &s, |v: &mut Self, ok, cx| {
                if let Some(r) = v.run.as_mut() {
                    r.sudo = ok;
                }
                if !ok {
                    v.say("No sudo on this server: root steps will be skipped. The app still runs on its port.", true);
                }
                v.next(cx);
            });
        } else {
            self.next(cx);
        }
    }

    fn say(&mut self, text: &str, warn: bool) {
        if let Some(r) = self.run.as_mut() {
            let before = r.lines.len();
            r.lines.push((format!("▸ {text}").into(), warn));
            self.log.splice(before..before, 1);
        }
    }

    fn script(&self, kind: Kind) -> String {
        let r = self.run.as_ref().unwrap();
        let p = &r.plan;
        let dir = p.dir();
        let name = sh_quote(&p.slug());
        let port = r.port;
        let cd = format!("cd \"{dir}\" || exit 1");
        match kind {
            Kind::Check => format!(
                "command -v git >/dev/null 2>&1 && git --version || echo RIGS_NEED_GIT\n\
                 if [ -e \"{dir}\" ]; then echo \"The folder {shown} already exists on the server. Pick another name or environment.\"; exit 3; fi\n\
                 p={port}; while (ss -ltnH 2>/dev/null || netstat -ltn 2>/dev/null) | awk '{{print $4}}' | grep -qE \"[:.]$p$\"; do p=$((p+1)); done\n\
                 [ \"$p\" != \"{port}\" ] && echo \"Port {port} is in use; using $p.\"\n\
                 echo RIGS_PORT=$p\n\
                 df -h \"$HOME\" | tail -1 | awk '{{print \"Free space in home: \" $4}}'",
                shown = p.shown_dir()
            ),
            Kind::InstallGit => "export DEBIAN_FRONTEND=noninteractive; if command -v apt-get >/dev/null; then apt-get install -y git; elif command -v dnf >/dev/null; then dnf install -y git; elif command -v yum >/dev/null; then yum install -y git; else echo 'No supported package manager found.'; exit 1; fi".into(),
            Kind::Clone => format!(
                "mkdir -p \"$HOME/apps\" && GIT_TERMINAL_PROMPT=0 GIT_SSH_COMMAND='ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new' git clone --progress --depth 1 {branch} {url} \"{dir}\" 2>&1",
                branch = if p.branch.is_empty() { String::new() } else { format!("--branch {}", sh_quote(&p.branch)) },
                url = sh_quote(&p.repo)
            ),
            Kind::Pull => format!("{cd}; GIT_TERMINAL_PROMPT=0 GIT_SSH_COMMAND='ssh -o BatchMode=yes' git pull --ff-only 2>&1 && git log -1 --format='Now at %h · %s (%an, %ar)'"),
            Kind::EnvFile => {
                let mut lines: Vec<String> = p.envs.iter().filter(|(k, _)| !k.trim().is_empty()).map(|(k, v)| format!("{}={}", k.trim(), v)).collect();
                if !p.envs.iter().any(|(k, _)| k.trim() == "PORT") && !p.app_type.serves_folder() {
                    lines.push(format!("PORT={port}"));
                }
                if lines.is_empty() {
                    return format!("{cd}; echo 'No variables to write.'");
                }
                let body = lines.iter().map(|l| sh_quote(l)).collect::<Vec<_>>().join(" ");
                format!("{cd}; umask 077; printf '%s\\n' {body} > .env && echo \"Wrote {} variables to .env\"", lines.len())
            }
            Kind::Node => {
                let want = sh_quote(&p.node);
                format!(
                    "{ENV}\nwant={want}\n\
                     if [ \"$want\" = installed ] && command -v node >/dev/null 2>&1; then echo \"Using installed Node.js $(node -v)\"; else\n\
                       if ! command -v nvm >/dev/null 2>&1; then echo 'Installing nvm…'; curl -fsSL https://raw.githubusercontent.com/nvm-sh/nvm/HEAD/install.sh | bash >/dev/null 2>&1; . \"$NVM_DIR/nvm.sh\" || exit 1; fi\n\
                       v=$want; [ \"$v\" = installed ] || [ \"$v\" = lts ] && v=--lts\n\
                       nvm install $v 2>&1 | tail -3 && nvm use $v >/dev/null && echo \"Node.js $(node -v)\" || exit 1\n\
                     fi\n\
                     command -v pm2 >/dev/null 2>&1 || {{ echo 'Installing PM2…'; npm install -g pm2 2>&1 | tail -2; }}\n\
                     pm2 -v >/dev/null && echo \"PM2 $(pm2 -v)\""
                )
            }
            Kind::Install => {
                if p.install.trim().is_empty() {
                    return "echo 'No install command.'".into();
                }
                format!("{ENV}; {cd}; {} 2>&1", p.install)
            }
            Kind::Build => {
                if p.build.trim().is_empty() {
                    return "echo 'No build command.'".into();
                }
                format!("{ENV}; {cd}; {} 2>&1", p.build)
            }
            Kind::Start | Kind::Restart => {
                let launch = if p.app_type.serves_folder() {
                    format!("pm2 serve {} {port} --spa --name {name}", sh_quote(&format!("{dir}/{}", p.start.trim_start_matches("./"))).replace("'$HOME", "\"$HOME\"'"))
                } else {
                    format!("PORT={port} pm2 start {} --name {name} --cwd \"{dir}\" --time", sh_quote(&p.start))
                };
                if kind == Kind::Restart {
                    format!("{ENV}; {cd}; if pm2 describe {name} >/dev/null 2>&1; then pm2 restart {name} --update-env; else {launch}; fi && pm2 save >/dev/null && echo 'Saved the PM2 list.'")
                } else {
                    format!("{ENV}; {cd}; pm2 delete {name} >/dev/null 2>&1; {launch} && pm2 save >/dev/null && echo 'Saved the PM2 list.'")
                }
            }
            Kind::Health => format!(
                "for i in 1 2 3 4 5 6 7 8 9 10; do c=$(curl -s -o /dev/null -m 3 -w '%{{http_code}}' http://127.0.0.1:{port}/ 2>/dev/null); [ \"$c\" != 000 ] && [ -n \"$c\" ] && break; sleep 2; done\n\
                 echo \"http://127.0.0.1:{port}/ answered HTTP $c\"\n\
                 case \"$c\" in 2*|3*|401|403|404) exit 0;; 000|'') echo 'Nothing is answering on the port yet. Check the logs in PM2.'; echo RIGS_NOTICE=no_answer; exit 0;; *) echo RIGS_NOTICE=http_error; exit 0;; esac"
            ),
            Kind::Proxy => {
                let conf = format!(
                    "# Written by Rigs for {name_plain}\nserver {{\n    listen 80;\n    server_name {domain};\n    client_max_body_size 50m;\n    location / {{\n        proxy_pass http://127.0.0.1:{port};\n        proxy_http_version 1.1;\n        proxy_set_header Upgrade $http_upgrade;\n        proxy_set_header Connection \"upgrade\";\n        proxy_set_header Host $host;\n        proxy_set_header X-Real-IP $remote_addr;\n        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;\n        proxy_set_header X-Forwarded-Proto $scheme;\n        proxy_read_timeout 300s;\n    }}\n}}\n",
                    name_plain = p.slug(),
                    domain = p.domain
                );
                let file = format!("/etc/nginx/conf.d/rigs_{}.conf", p.slug());
                format!(
                    "export DEBIAN_FRONTEND=noninteractive\n\
                     if ! command -v nginx >/dev/null 2>&1; then echo 'Installing nginx…'; (apt-get install -y nginx || dnf install -y nginx || yum install -y nginx) 2>&1 | tail -3; systemctl enable --now nginx; fi\n\
                     f={file}\n\
                     if [ -e \"$f\" ]; then cp \"$f\" \"$f.rigs-bak\"; fi\n\
                     printf '%s' {conf} > \"$f\"\n\
                     if nginx -t 2>&1; then systemctl reload nginx && echo \"nginx now sends {domain} to port {port}\"; else echo 'nginx rejected the config; putting the old one back.'; if [ -e \"$f.rigs-bak\" ]; then mv \"$f.rigs-bak\" \"$f\"; else rm -f \"$f\"; fi; exit 1; fi",
                    file = sh_quote(&file),
                    conf = sh_quote(&conf),
                    domain = p.domain
                )
            }
            Kind::Ssl => format!(
                "export DEBIAN_FRONTEND=noninteractive\n\
                 if ! command -v certbot >/dev/null 2>&1; then echo 'Installing certbot…'; (apt-get install -y certbot python3-certbot-nginx || dnf install -y certbot python3-certbot-nginx) 2>&1 | tail -3; fi\n\
                 certbot --nginx -d {d} --non-interactive --agree-tos -m {m} --redirect 2>&1 || {{ echo 'The certificate was not issued. Point the domain at this server (DNS A record) and open port 80, then deploy again.'; echo RIGS_NOTICE=ssl_not_issued; exit 0; }}",
                d = sh_quote(&p.domain),
                m = sh_quote(&p.ssl_email)
            ),
        }
    }

    /// Starts the next pending step, or finishes the run.
    fn next(&mut self, cx: &mut Context<Self>) {
        let Some(r) = self.run.as_mut() else { return };
        let Some(i) = r.steps.iter().position(|s| s.status == Status::Pending) else {
            r.finished = Some(true);
            r.ended = Some(Instant::now());
            r.cur = None;
            let rec = Record { plan: r.plan.clone(), at: crate::store::now(), ok: true, port: r.port };
            let name = r.plan.name.clone();
            let redeploy = r.redeploy;
            self.record(rec);
            overlay::ok(cx, format!("{} {name}", if redeploy { "Redeployed" } else { "Deployed" }));
            cx.notify();
            return;
        };
        let kind = r.steps[i].kind;
        if kind.root() && !r.sudo && self.ctx.server.user != "root" {
            r.steps[i].status = Status::Skipped;
            r.steps[i].note = Some("Needs sudo".into());
            return self.next(cx);
        }
        let script = self.script(kind);
        let r = self.run.as_mut().unwrap();
        r.cur = Some(i);
        r.step_out.clear();
        r.steps[i].status = Status::Running;
        r.steps[i].started = Some(Instant::now());
        r.steps[i].first_line = r.lines.len();
        let before = r.lines.len();
        r.lines.push((format!("── {} ──", kind.title()).into(), false));
        self.log.splice(before..before, 1);
        let full = format!("( {script}\n) 2>&1; echo \"__RIGS_RC=$?\"");
        let (tx, rx) = async_channel::unbounded::<String>();
        let handle = self.ctx.session.stream(&full, kind.root() && self.ctx.server.user != "root", move |c| tx.send_blocking(c.to_owned()).is_ok());
        let r = self.run.as_mut().unwrap();
        match handle {
            Ok(h) => r.stream = Some(h),
            Err(e) => {
                self.fail(i, &format!("{e:#}"), cx);
                return;
            }
        }
        r._task = Some(cx.spawn(async move |this, cx| {
            while let Ok(mut chunk) = rx.recv().await {
                while let Ok(more) = rx.try_recv() {
                    chunk.push_str(&more);
                }
                if this.update(cx, |v, cx| v.ingest(&chunk, cx)).is_err() {
                    return;
                }
            }
            let _ = this.update(cx, |v, cx| v.step_ended(i, cx));
        }));
        cx.notify();
    }

    fn ingest(&mut self, text: &str, cx: &mut Context<Self>) {
        let Some(r) = self.run.as_mut() else { return };
        // git and npm draw progress with \r; keep only the last state of a line.
        let clean = super::logs::strip_ansi(text);
        r.step_out.push_str(&clean);
        r.partial.push_str(&clean);
        let mut parts: Vec<String> = r.partial.split('\n').map(|s| s.rsplit('\r').find(|x| !x.is_empty()).unwrap_or("").to_owned()).collect();
        r.partial = parts.pop().unwrap_or_default();
        let before = r.lines.len();
        for l in parts {
            if l.starts_with("__RIGS_RC=") || l.starts_with("RIGS_") {
                continue;
            }
            let warn = Regex::new(r"(?i)\b(err!|error|fatal|failed|denied)\b").map(|re| re.is_match(&l)).unwrap_or(false);
            r.lines.push((l.into(), warn));
        }
        let added = r.lines.len() - before;
        if added > 0 {
            self.log.splice(before..before, added);
        }
        cx.notify();
    }

    fn step_ended(&mut self, i: usize, cx: &mut Context<Self>) {
        let Some(r) = self.run.as_mut() else { return };
        if r.cur != Some(i) || r.finished.is_some() {
            return;
        }
        r.stream = None;
        let out = std::mem::take(&mut r.step_out);
        static RC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"__RIGS_RC=(\d+)").unwrap());
        let rc: Option<i32> = RC.captures_iter(&out).last().and_then(|c| c[1].parse().ok());
        let step = &mut r.steps[i];
        step.secs = step.started.map(|s| s.elapsed().as_secs_f32());
        match rc {
            Some(0) => {
                step.status = if out.contains("RIGS_NOTICE=") { Status::Warn } else { Status::Done };
                if out.contains("RIGS_NOTICE=ssl_not_issued") {
                    step.note = Some("Certificate not issued".into());
                } else if out.contains("RIGS_NOTICE=no_answer") {
                    step.note = Some("No answer yet".into());
                }
                let kind = step.kind;
                if kind == Kind::Check {
                    if let Some(p) = out.lines().find_map(|l| l.trim().strip_prefix("RIGS_PORT=")).and_then(|p| p.parse().ok()) {
                        r.port = p;
                    }
                    if out.contains("RIGS_NEED_GIT") {
                        r.steps.insert(i + 1, Step { kind: Kind::InstallGit, status: Status::Pending, started: None, secs: None, first_line: 0, note: None });
                    }
                }
                self.next(cx);
            }
            other => {
                let msg = if out.contains("Permission denied (publickey)") || out.contains("Could not read from remote repository") {
                    "The server can't read this repository. For SSH URLs, add the server's public key as a deploy key; for private HTTPS repos, put a token in the URL (https://TOKEN@github.com/owner/repo).".to_owned()
                } else if out.contains("terminal prompts disabled") || out.contains("could not read Username") {
                    "The repository needs credentials. Use an HTTPS URL with a token (https://TOKEN@github.com/owner/repo), or an SSH URL with a deploy key.".to_owned()
                } else {
                    match other {
                        Some(c) => format!("Step failed (exit code {c})."),
                        None => "The connection ended before the step finished.".to_owned(),
                    }
                };
                self.fail(i, &msg, cx);
            }
        }
    }

    fn fail(&mut self, i: usize, msg: &str, cx: &mut Context<Self>) {
        let Some(r) = self.run.as_mut() else { return };
        r.steps[i].status = Status::Failed;
        r.steps[i].secs = r.steps[i].started.map(|s| s.elapsed().as_secs_f32());
        r.finished = Some(false);
        r.ended = Some(Instant::now());
        r.stream = None;
        let rec = Record { plan: r.plan.clone(), at: crate::store::now(), ok: false, port: r.port };
        let first = !r.redeploy;
        self.say(msg, true);
        // A failed first deploy still leaves a folder; keep it in history so it can be retried or cleaned.
        if first || self.history.iter().any(|h| h.plan.slug() == rec.plan.slug()) {
            self.record(rec);
        }
        cx.notify();
    }

    fn record(&mut self, rec: Record) {
        self.history.retain(|h| h.plan.slug() != rec.plan.slug());
        self.history.insert(0, rec);
        self.save_history();
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(i) = self.run.as_ref().and_then(|r| r.cur) {
            if let Some(r) = self.run.as_mut() {
                r.stream = None;
                r._task = None;
            }
            self.fail(i, "Cancelled. The step was stopped on the server.", cx);
        }
    }

    fn retry(&mut self, cx: &mut Context<Self>) {
        let Some(r) = self.run.as_mut() else { return };
        let Some(i) = r.steps.iter().position(|s| s.status == Status::Failed) else { return };
        // A failed clone may have left a partial folder; the Check step would refuse it.
        for s in r.steps.iter_mut().skip(i) {
            s.status = Status::Pending;
            s.secs = None;
            s.note = None;
        }
        r.finished = None;
        r.ended = None;
        let kind = r.steps[i].kind;
        if kind == Kind::Clone {
            let dir = r.plan.dir();
            let s = self.ctx.session.clone();
            crate::remote::run(cx, move || s.exec(&format!("rm -rf \"{dir}\"")), |v: &mut Self, _, cx| v.next(cx)).detach();
        } else {
            self.next(cx);
        }
        cx.notify();
    }

    fn redeploy(&mut self, rec: Record, cx: &mut Context<Self>) {
        if self.run.as_ref().is_some_and(|r| r.finished.is_none()) {
            overlay::err(cx, "A deployment is already running on this server.");
            return;
        }
        let mut plan = rec.plan.clone();
        plan.port = rec.port;
        let weak = cx.entity().downgrade();
        overlay::confirm(
            cx,
            format!("Redeploy {}?", plan.name),
            format!("Pulls the latest code into {}, installs, builds and restarts the PM2 process {}. Traffic drops briefly during the restart.", plan.shown_dir(), plan.slug()),
            None,
            "Redeploy",
            false,
            move |_, cx| {
                let p = plan.clone();
                let _ = weak.update(cx, |v, cx| v.start(p, true, cx));
            },
        );
    }

    fn forget(&mut self, slug: String, cx: &mut Context<Self>) {
        self.history.retain(|h| h.plan.slug() != slug);
        self.save_history();
        cx.notify();
    }

    // ---- render ----

    fn render_hero(&self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let step = |icon: &'static str, title: &'static str, body: &'static str| {
            v_flex()
                .flex_1()
                .flex_basis(px(0.))
                .min_w_0()
                .p(px(16.))
                .gap(px(8.))
                .rounded(px(10.))
                .border_1()
                .border_color(t.subtle_border)
                .bg(t.card)
                .child(div().size(px(30.)).rounded(px(8.)).bg(alpha(t.accent, 0.12)).flex().items_center().justify_center().child(ui::icon(icon, 15., t.accent)))
                .child(div().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).child(title))
                .child(div().text_size(px(12.)).line_height(px(17.)).text_color(t.muted).child(body))
        };
        v_flex()
            .items_center()
            .gap(px(18.))
            .py(px(36.))
            .child(div().size(px(56.)).rounded(px(14.)).bg(alpha(t.accent, 0.12)).flex().items_center().justify_center().child(ui::icon("rocket", 26., t.accent)))
            .child(div().text_size(px(18.)).font_weight(FontWeight::SEMIBOLD).child("Deploy an app from Git"))
            .child(div().max_w(px(520.)).text_center().text_size(px(13.)).line_height(px(19.)).text_color(t.muted).child("Paste a repository and Rigs clones it, installs and builds it, runs it under PM2, and can put it behind nginx on your domain with HTTPS."))
            .child(
                h_flex()
                    .w_full()
                    .max_w(px(760.))
                    .gap(px(12.))
                    .items_stretch()
                    .child(step("git-branch", "Connect a repo", "Any Git URL. Public repos need nothing; private ones use a token in the URL or a deploy key."))
                    .child(step("hammer", "Build it", "Pick the app type and Rigs fills in the install, build and start commands."))
                    .child(step("globe", "Put it online", "Runs under PM2 on a free port; add a domain for nginx and a Let's Encrypt certificate.")),
            )
            .child(ui::primary("hero-deploy", "Deploy new app").icon("rocket").on_click(cx.listener(|v, _, window, cx| v.open_form(window, cx))).render(t))
            .into_any_element()
    }

    fn render_run(&self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let r = self.run.as_ref().unwrap();
        let elapsed = r.ended.unwrap_or_else(Instant::now).duration_since(r.started).as_secs();
        let (pill, tone) = match r.finished {
            None => ("Deploying", Tone::Accent),
            Some(true) if r.steps.iter().any(|s| s.status == Status::Warn) => ("Deployed with warnings", Tone::Warn),
            Some(true) => ("Deployed", Tone::Success),
            Some(false) => ("Failed", Tone::Danger),
        };
        let steps = v_flex().w(px(250.)).flex_none().gap(px(2.)).children(r.steps.iter().enumerate().map(|(i, s)| {
            let (icon, color): (AnyElement, Hsla) = match s.status {
                Status::Pending => (div().size(px(14.)).rounded_full().border_1().border_color(t.border).into_any_element(), t.dim),
                Status::Running => (ui::spinner(SharedString::from(format!("st-{i}")), 14., t.accent).into_any_element(), t.foreground),
                Status::Done => (ui::icon("circle-check", 14., t.success).into_any_element(), t.foreground),
                Status::Warn => (ui::icon("triangle-alert", 14., t.warn).into_any_element(), t.foreground),
                Status::Skipped => (ui::icon("circle-minus", 14., t.dim).into_any_element(), t.dim),
                Status::Failed => (ui::icon("circle-x", 14., t.danger).into_any_element(), t.danger),
            };
            let live = s.status == Status::Running;
            let secs = if live { s.started.map(|x| x.elapsed().as_secs_f32()) } else { s.secs };
            let first = s.first_line;
            let hover = t.row_hover;
            h_flex()
                .id(SharedString::from(format!("step-{i}")))
                .px(px(10.))
                .py(px(7.))
                .gap(px(10.))
                .items_center()
                .rounded(px(6.))
                .when(live, |d| d.bg(alpha(t.accent, 0.08)))
                .when(s.status != Status::Pending, |d| d.cursor_pointer().hover(move |st| st.bg(hover)))
                .on_click(cx.listener(move |v, _, _, cx| {
                    v.log.scroll_to_reveal_item(first);
                    v.log.set_follow_mode(FollowMode::Normal);
                    cx.notify();
                }))
                .child(div().size(px(16.)).flex().items_center().justify_center().child(icon))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().text_size(px(12.5)).text_color(color).child(s.kind.title()))
                        .when_some(s.note.clone(), |d, n| d.child(div().text_size(px(11.)).text_color(t.warn).child(n))),
                )
                .when_some(secs, |d, x| d.child(div().text_size(px(11.)).font_family(MONO).text_color(t.dim).child(if x < 60. { format!("{x:.1}s") } else { format!("{}m {:02}s", x as u64 / 60, x as u64 % 60) })))
        }));
        let this = cx.entity().downgrade();
        let tt = t.clone();
        let log = list(self.log.clone(), move |ix, _, cx| {
            let Some(v) = this.upgrade() else { return div().into_any_element() };
            let v = v.read(cx);
            let Some((text, warn)) = v.run.as_ref().and_then(|r| r.lines.get(ix)).cloned() else { return div().into_any_element() };
            let header = text.starts_with("── ");
            let note = text.starts_with("▸ ");
            div()
                .px(px(12.))
                .when(header, |d| d.pt(px(8.)).pb(px(2.)))
                .font_family(MONO)
                .text_size(px(12.))
                .line_height(px(18.))
                .text_color(if header { tt.accent } else if note { if warn { tt.warn } else { tt.muted } } else if warn { tt.danger } else { tt.terminal_foreground })
                .when(header, |d| d.font_weight(FontWeight::SEMIBOLD))
                .child(text)
                .into_any_element()
        })
        .flex_1()
        .py(px(8.));
        let p = &r.plan;
        let url = if !p.domain.is_empty() { format!("{}://{}", if p.ssl_email.is_empty() { "http" } else { "https" }, p.domain) } else { format!("port {}", r.port) };
        let mut actions: Vec<AnyElement> = vec![];
        match r.finished {
            None => actions.push(ui::button("cancel", "Cancel").icon("square").on_click(cx.listener(|v, _, _, cx| v.cancel(cx))).render(t).into_any_element()),
            Some(false) => {
                actions.push(ui::button("close-run", "Close").on_click(cx.listener(|v, _, _, cx| {
                    v.run = None;
                    cx.notify();
                })).render(t).into_any_element());
                actions.push(ui::primary("retry", "Retry from failed step").icon("rotate-ccw").on_click(cx.listener(|v, _, _, cx| v.retry(cx))).render(t).into_any_element());
            }
            Some(true) => {
                actions.push(ui::button("to-pm2", "Open PM2").icon("activity").on_click(cx.listener(|v, _, window, cx| {
                    let _ = v.ctx.workspace.update(cx, |w, cx| w.select(Section::Pm2, window, cx));
                })).render(t).into_any_element());
                actions.push(ui::primary("done-run", "Done").on_click(cx.listener(|v, _, _, cx| {
                    v.run = None;
                    cx.notify();
                })).render(t).into_any_element());
            }
        }
        v_flex()
            .gap(px(14.))
            .child(
                h_flex()
                    .gap(px(12.))
                    .items_center()
                    .child(div().size(px(36.)).rounded(px(9.)).bg(alpha(t.accent, 0.12)).flex().items_center().justify_center().child(ui::icon("rocket", 17., t.accent)))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(h_flex().gap(px(8.)).items_center().child(div().text_size(px(16.)).font_weight(FontWeight::SEMIBOLD).child(p.name.clone())).child(ui::pill(t, pill, tone)))
                            .child(div().truncate().text_size(px(11.5)).font_family(MONO).text_color(t.dim).child(format!("{}{} → {} · {} · {}", mask_url(&p.repo), if p.branch.is_empty() { String::new() } else { format!("@{}", p.branch) }, p.shown_dir(), url, ui::duration(elapsed)))),
                    )
                    .children(actions),
            )
            .child(
                h_flex()
                    .h(px(460.))
                    .gap(px(12.))
                    .items_stretch()
                    .child(v_flex().p(px(6.)).rounded(px(10.)).border_1().border_color(t.subtle_border).bg(t.card).child(steps))
                    .child(v_flex().flex_1().min_w_0().rounded(px(10.)).border_1().border_color(t.border).bg(t.background).child(log)),
            )
            .into_any_element()
    }

    fn render_history(&self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.run.as_ref().is_some_and(|r| r.finished.is_none());
        let rows: Vec<AnyElement> = self
            .history
            .iter()
            .map(|h| {
                let p = &h.plan;
                let slug = p.slug();
                let rec = h.clone();
                let env_tone = match p.env.as_str() {
                    "production" => Tone::Danger,
                    "staging" => Tone::Warn,
                    _ => Tone::Muted,
                };
                let open_url = (!p.domain.is_empty()).then(|| format!("{}://{}", if p.ssl_email.is_empty() { "http" } else { "https" }, p.domain));
                h_flex()
                    .px(px(14.))
                    .py(px(10.))
                    .gap(px(12.))
                    .items_center()
                    .child(ui::dot(if h.ok { t.success } else { t.danger }, 8.))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(2.))
                            .child(h_flex().gap(px(8.)).items_center().child(div().text_size(px(13.)).font_weight(FontWeight::MEDIUM).child(p.name.clone())).child(ui::pill(t, p.env.clone(), env_tone)).child(div().text_size(px(11.)).text_color(t.dim).child(p.app_type.label())))
                            .child(div().truncate().text_size(px(11.5)).font_family(MONO).text_color(t.dim).child(format!("{}{} · {} · port {}", mask_url(&p.repo), if p.branch.is_empty() { String::new() } else { format!("@{}", p.branch) }, p.shown_dir(), h.port))),
                    )
                    .child(div().text_size(px(11.5)).text_color(t.muted).child(format!("{} {}", if h.ok { "deployed" } else { "failed" }, ui::ago(h.at))))
                    .when_some(open_url, |d, u| {
                        d.child(ui::icon_button(t, SharedString::from(format!("open-{slug}")), "external-link", &u.clone(), move |_, _, cx| cx.open_url(&u)))
                    })
                    .child(ui::button(SharedString::from(format!("re-{slug}")), "Redeploy").icon("rotate-ccw").small().disabled(busy).on_click(cx.listener(move |v, _, _, cx| v.redeploy(rec.clone(), cx))).render(t))
                    .child({
                        let s2 = slug.clone();
                        ui::icon_button(t, SharedString::from(format!("rm-{slug}")), "x", "Remove from this list (nothing changes on the server)", |_, _, _| {}).on_click(cx.listener(move |v, _, _, cx| v.forget(s2.clone(), cx)))
                    })
                    .into_any_element()
            })
            .collect();
        v_flex()
            .gap(px(8.))
            .child(div().text_size(px(12.)).font_weight(FontWeight::MEDIUM).text_color(t.muted).child("Deployed from this Mac"))
            .child(ui::card(t, rows))
            .into_any_element()
    }
}

impl Drop for DeploymentsView {
    fn drop(&mut self) {
        if let Some(r) = self.run.as_mut() {
            r.stream.take();
        }
    }
}

impl Render for DeploymentsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let busy = self.run.as_ref().is_some_and(|r| r.finished.is_none());
        let header = ui::page_header(
            &t,
            "Deployments",
            Some("Deploy a Git repository to this server, then redeploy it with one click.".into()),
            vec![ui::primary("new-deploy", "Deploy new app").icon("rocket").disabled(busy).on_click(cx.listener(|v, _, window, cx| v.open_form(window, cx))).render(&t).into_any_element()],
        );
        let mut col = v_flex().gap(px(18.)).child(header);
        if self.run.is_some() {
            col = col.child(self.render_run(&t, cx));
        }
        if self.history.is_empty() && self.run.is_none() {
            col = col.child(self.render_hero(&t, cx));
        } else if !self.history.is_empty() {
            col = col.child(self.render_history(&t, cx));
        }
        super::page("deployments").child(col)
    }
}

// ---- form ----

type Submit = Rc<dyn Fn(Plan, &mut Window, &mut App)>;

struct DeployForm {
    taken: Vec<String>,
    submit: Submit,
    name: Entity<InputState>,
    env: String,
    repo: Entity<InputState>,
    branch: Entity<InputState>,
    app_type: AppType,
    node: String,
    install: Entity<InputState>,
    build: Entity<InputState>,
    start: Entity<InputState>,
    port: Entity<InputState>,
    envs: Vec<(Entity<InputState>, Entity<InputState>)>,
    domain: Entity<InputState>,
    ssl: bool,
    email: Entity<InputState>,
    error: Option<String>,
    name_touched: bool,
    _subs: Vec<Subscription>,
}

impl DeployForm {
    fn new(taken: Vec<String>, submit: Submit, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (i, b, s) = AppType::Node.defaults();
        let name = ui::input(window, cx, "my-app", "");
        let repo = ui::input(window, cx, "https://github.com/owner/repo", "");
        let mut subs = vec![];
        subs.push(cx.subscribe(&name, |f: &mut Self, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                f.name_touched = true;
                f.error = None;
                cx.notify();
            }
        }));
        subs.push(cx.subscribe_in(&repo, window, |f: &mut Self, input, ev: &InputEvent, window, cx| {
            if matches!(ev, InputEvent::Change) {
                f.error = None;
                // Fill the name from the repo until the user types their own.
                let url = ui::value(input, cx);
                if !f.name_touched || ui::value(&f.name, cx).is_empty() {
                    if let Some(n) = repo_name(&url) {
                        f.name.update(cx, |s, cx| s.set_value(n, window, cx));
                        f.name_touched = false;
                    }
                }
                cx.notify();
            }
        }));
        repo.update(cx, |s, cx| s.focus(window, cx));
        DeployForm {
            taken,
            submit,
            name,
            env: "production".into(),
            repo,
            branch: ui::input(window, cx, "default branch", ""),
            app_type: AppType::Node,
            node: "installed".into(),
            install: ui::input(window, cx, "npm install", i),
            build: ui::input(window, cx, "npm run build", b),
            start: ui::input(window, cx, "npm start", s),
            port: ui::input(window, cx, "3000", "3000"),
            envs: vec![],
            domain: ui::input(window, cx, "app.example.com (optional)", ""),
            ssl: true,
            email: ui::input(window, cx, "you@example.com", ""),
            error: None,
            name_touched: false,
            _subs: subs,
        }
    }

    fn set_type(&mut self, ty: AppType, window: &mut Window, cx: &mut Context<Self>) {
        self.app_type = ty;
        let (i, b, s) = ty.defaults();
        self.install.update(cx, |x, cx| x.set_value(i, window, cx));
        self.build.update(cx, |x, cx| x.set_value(b, window, cx));
        self.start.update(cx, |x, cx| x.set_value(s, window, cx));
        cx.notify();
    }

    fn plan(&self, cx: &App) -> Result<Plan, String> {
        static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9 ._-]{2,80}$").unwrap());
        static DOMAIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([a-zA-Z0-9-]+\.)+[a-zA-Z]{2,}$").unwrap());
        static KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").unwrap());
        let v = |e: &Entity<InputState>| ui::value(e, cx).trim().to_owned();
        let repo = v(&self.repo);
        if repo_name(&repo).is_none() {
            return Err("Repository: enter a Git URL like https://github.com/owner/repo or git@github.com:owner/repo.git".into());
        }
        let name = v(&self.name);
        if !NAME.is_match(&name) || name.trim().is_empty() {
            return Err("Name: 2–80 letters, numbers, spaces, dots, hyphens or underscores.".into());
        }
        let port: u16 = v(&self.port).parse().ok().filter(|p| *p >= 1024).ok_or("Port: a number from 1024 to 65535.")?;
        let domain = v(&self.domain).trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/').to_owned();
        if !domain.is_empty() && !DOMAIN.is_match(&domain) {
            return Err("Domain: enter a hostname like app.example.com.".into());
        }
        let email = v(&self.email);
        if !domain.is_empty() && self.ssl && !email.contains('@') {
            return Err("HTTPS: Let's Encrypt needs an email address for expiry notices.".into());
        }
        let mut envs = vec![];
        for (k, val) in &self.envs {
            let (k, val) = (v(k), ui::value(val, cx));
            if k.is_empty() {
                continue;
            }
            if !KEY.is_match(&k) {
                return Err(format!("Environment variable {k:?}: use letters, numbers and underscores."));
            }
            envs.push((k, val));
        }
        let start = v(&self.start);
        if start.is_empty() {
            return Err(if self.app_type.serves_folder() { "Folder to serve can't be empty (use . for the repo root)." } else { "Start command can't be empty." }.into());
        }
        let plan = Plan {
            name,
            env: self.env.clone(),
            repo,
            branch: v(&self.branch),
            app_type: self.app_type,
            node: self.node.clone(),
            install: v(&self.install),
            build: v(&self.build),
            start,
            port,
            envs,
            domain: domain.clone(),
            ssl_email: if self.ssl && !domain.is_empty() { email } else { String::new() },
        };
        if self.taken.contains(&plan.slug()) {
            return Err(format!("{} was already deployed from here. Redeploy it from the list, or pick another name.", plan.shown_dir()));
        }
        Ok(plan)
    }
}

fn repo_name(url: &str) -> Option<String> {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:git@[\w.-]+:/?|ssh://git@[\w.-]+(?::\d+)?/|https?://(?:[^@/\s]+@)?[\w.-]+(?::\d+)?/|[\w-]+\.[\w.-]+/)[\w.~-]+/([\w.~-]+?)(?:\.git)?/?$").unwrap()
    });
    RE.captures(url.trim()).map(|c| c[1].to_owned()).filter(|n| n != "." && n != "..")
}

impl Render for DeployForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let preview = self.plan(cx).ok().map(|p| format!("Deploys to {} · PM2 name {}", p.shown_dir(), p.slug()));
        let weak = cx.entity().downgrade();
        let env_seg = ui::segmented(&t, "f-env", &[("development".to_string(), "Development"), ("staging".to_string(), "Staging"), ("production".to_string(), "Production")], &self.env, {
            let w = weak.clone();
            move |v, _, cx| {
                let _ = w.update(cx, |f, cx| {
                    f.env = v;
                    cx.notify();
                });
            }
        });
        let type_seg = ui::segmented(&t, "f-type", &[(AppType::Node, "Node.js"), (AppType::React, "React / Vite"), (AppType::Next, "Next.js"), (AppType::Static, "Static folder")], &self.app_type, {
            let w = weak.clone();
            move |v, window, cx| {
                let _ = w.update(cx, |f, cx| f.set_type(v, window, cx));
            }
        });
        let node_dd = ui::dropdown(&t, "f-node", None, vec![("installed".to_string(), "Use what's installed".to_string()), ("lts".into(), "Latest LTS".into()), ("22".into(), "Node 22".into()), ("20".into(), "Node 20".into()), ("18".into(), "Node 18".into())], &self.node, {
            let w = weak.clone();
            move |v, _, cx| {
                let _ = w.update(cx, |f, cx| {
                    f.node = v;
                    cx.notify();
                });
            }
        });
        let folder = self.app_type.serves_folder();
        let has_domain = !ui::value(&self.domain, cx).trim().is_empty();
        let section = |title: &str| div().pt(px(6.)).text_size(px(11.)).font_weight(FontWeight::SEMIBOLD).text_color(t.dim).child(title.to_uppercase());
        let env_rows = v_flex().gap(px(6.)).children(self.envs.iter().enumerate().map(|(i, (k, v))| {
            h_flex()
                .gap(px(6.))
                .child(div().w(px(200.)).child(ui::mono_field(&t, SharedString::from(format!("ek-{i}")), k)))
                .child(div().flex_1().child(ui::mono_field(&t, SharedString::from(format!("ev-{i}")), v)))
                .child(ui::icon_button(&t, SharedString::from(format!("erm-{i}")), "x", "Remove", |_, _, _| {}).on_click(cx.listener(move |f, _, _, cx| {
                    f.envs.remove(i);
                    cx.notify();
                })))
        }));
        let body = v_flex()
            .id("deploy-form")
            .max_h(px(window.viewport_size().height.as_f32() * 0.7))
            .overflow_y_scroll()
            .gap(px(12.))
            .pr(px(4.))
            .child(section("Source"))
            .child(ui::field(&t, "Repository URL", true, ui::mono_field(&t, "f-repo", &self.repo)))
            .child(div().text_size(px(11.5)).text_color(t.dim).line_height(px(16.)).child("Public repos clone as-is. For a private repo, use https://TOKEN@github.com/owner/repo, or an SSH URL with the server's key added as a deploy key."))
            .child(h_flex().gap(px(10.)).child(div().flex_1().child(ui::field(&t, "Name", true, ui::text_field(&t, "f-name", &self.name)))).child(div().w(px(200.)).child(ui::field(&t, "Branch", false, ui::mono_field(&t, "f-branch", &self.branch)))))
            .child(ui::field(&t, "Environment", false, env_seg))
            .child(section("Build and run"))
            .child(ui::field(&t, "App type", false, type_seg))
            .child(h_flex().gap(px(10.)).child(div().flex_1().child(ui::field(&t, "Install command", false, ui::mono_field(&t, "f-install", &self.install)))).child(div().flex_1().child(ui::field(&t, "Build command", false, ui::mono_field(&t, "f-build", &self.build)))))
            .child(
                h_flex()
                    .gap(px(10.))
                    .child(div().flex_1().child(ui::field(&t, if folder { "Folder to serve" } else { "Start command" }, true, ui::mono_field(&t, "f-start", &self.start))))
                    .child(div().w(px(110.)).child(ui::field(&t, "Port", true, ui::mono_field(&t, "f-port", &self.port))))
                    .child(div().w(px(170.)).child(ui::field(&t, "Node.js", false, node_dd))),
            )
            .child(div().text_size(px(11.5)).text_color(t.dim).child(if folder { "Built files are served by PM2's static server. If the port is taken, the next free one is used." } else { "PORT is passed to the app. If it's taken, the next free port is used." }))
            .child(h_flex().items_center().child(section("Environment variables")).child(div().flex_1()).child(ui::button("f-addenv", "Add variable").icon("plus").small().on_click(cx.listener(|f, _, window, cx| {
                let k = ui::input(window, cx, "KEY", "");
                let v = ui::input(window, cx, "value", "");
                k.update(cx, |s, cx| s.focus(window, cx));
                f.envs.push((k, v));
                cx.notify();
            })).render(&t)))
            .child(if self.envs.is_empty() { div().text_size(px(11.5)).text_color(t.dim).child("Written to .env in the app folder (readable only by your user).").into_any_element() } else { env_rows.into_any_element() })
            .child(section("Domain"))
            .child(ui::field(&t, "Domain", false, ui::mono_field(&t, "f-domain", &self.domain)))
            .when(has_domain, |d| {
                d.child(
                    h_flex()
                        .gap(px(10.))
                        .items_center()
                        .child(ui::toggle(&t, "f-ssl", self.ssl, |_, _, _| {}).on_click(cx.listener(|f, _, _, cx| {
                            f.ssl = !f.ssl;
                            cx.notify();
                        })))
                        .child(div().text_size(px(12.5)).child("HTTPS with Let's Encrypt"))
                        .when(self.ssl, |d| d.child(div().flex_1().child(ui::text_field(&t, "f-email", &self.email)))),
                )
                .child(div().text_size(px(11.5)).text_color(t.dim).child("Needs sudo. Rigs writes an nginx site for the domain and checks it with nginx -t before reloading. Point the domain's DNS at this server first."))
            });
        let footer = vec![
            div().flex_1().text_size(px(11.5)).when(self.error.is_none(), |d| d.font_family(MONO)).text_color(if self.error.is_some() { t.danger } else { t.dim }).child(self.error.clone().or(preview).unwrap_or_default()).into_any_element(),
            ui::button("f-cancel", "Cancel").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element(),
            ui::primary("f-go", "Deploy").icon("rocket").on_click(cx.listener(|f, _, window, cx| match f.plan(cx) {
                Ok(p) => (f.submit.clone())(p, window, cx),
                Err(e) => {
                    f.error = Some(e);
                    cx.notify();
                }
            })).render(&t).into_any_element(),
        ];
        overlay::frame(&t, "Deploy new app", 720., body, footer)
    }
}

#[cfg(test)]
mod tests {
    use super::repo_name;

    #[test]
    fn repo_names() {
        assert_eq!(repo_name("https://github.com/o/my-app").as_deref(), Some("my-app"));
        assert_eq!(repo_name("https://tok@github.com/o/my-app.git").as_deref(), Some("my-app"));
        assert_eq!(repo_name("git@github.com:o/r.git").as_deref(), Some("r"));
        assert_eq!(repo_name("github.com/o/r").as_deref(), Some("r"));
        assert_eq!(repo_name("not a url"), None);
    }
}
