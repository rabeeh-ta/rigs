//! Backup (CtrlOps "Backup"): folder and database backups to S3-compatible
//! storage through rclone on the server, scheduled with the login user's
//! crontab. Job definitions live on the server
//! (`~/.local/share/rigs/backups/jobs/<id>/job.json`); destination keys live
//! in the Mac's Keychain and, on the server, only in 0600 files.
//!
//! Spec: docs/spec/files-deploy-backup-ssh-alerts.md §3.

#[path = "backup_dialogs.rs"]
mod dialogs;
#[path = "backup_model.rs"]
pub(crate) mod model;
#[path = "backup_sh.rs"]
mod sh;

use super::{Ctx, is_visible, sudo_exec};
use crate::overlay;
use crate::theme::{MONO, Theme, alpha};
use crate::ui::{self, Tone};
use crate::workspace::Section;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::{h_flex, v_flex};
use model::*;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

const READ_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_LOG: usize = 2 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FKind {
    Backup,
    Restore,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FState {
    Running,
    Done,
    Failed,
    Cancelled,
    Lost,
}

/// A detached run or restore on the server that Rigs follows (§3.7.6).
pub struct Follow {
    pub remote: String,
    pub kind: FKind,
    pub job_id: String,
    pub name: String,
    pub detail: String,
    pub log: Vec<u8>,
    pub offset: u64,
    pub state: FState,
    pub exit: Option<i32>,
    pub fails: u32,
    pub polling: bool,
    pub started: i64,
    pub cancel_busy: bool,
    pub message: Option<String>,
}

impl Follow {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.log).into_owned()
    }
    pub fn progress(&self) -> Progress {
        parse_progress(&self.text())
    }
    /// Backups can be cancelled until the manifest step; restores until they extract into the source.
    pub fn cancelable(&self) -> bool {
        if self.state != FState::Running {
            return false;
        }
        let p = self.progress();
        match self.kind {
            FKind::Backup => !p.steps.iter().any(|s| s == "manifest" || s == "prune" || s == "done"),
            FKind::Restore => !p.steps.iter().any(|s| s == "done"),
        }
    }
}

#[derive(Default)]
struct Details {
    runs: Option<Result<Vec<RunRec>, String>>,
    points: Option<Result<Vec<RPoint>, String>>,
    loading_runs: bool,
    loading_points: bool,
    at: i64,
    all_points: bool,
}

pub struct BackupView {
    ctx: Ctx,
    read: Option<Read>,
    error: Option<String>,
    reading: bool,
    last_read: i64,
    was_visible: bool,
    expanded: HashSet<String>,
    details: HashMap<String, Details>,
    follows: HashMap<String, Follow>,
    busy: HashMap<String, &'static str>,
    cron_busy: bool,
    action_error: Option<(String, String)>,
    _poll: Task<()>,
    _follow: Task<()>,
}

// ---- local index of in-flight runs (re-attached after a restart) ----

fn index_path(ctx: &Ctx) -> std::path::PathBuf {
    crate::store::dir().join(format!("backup-{}.json", ctx.server.id))
}

fn save_index(ctx: &Ctx, follows: &HashMap<String, Follow>) {
    let list: Vec<serde_json::Value> = follows
        .iter()
        .filter(|(_, f)| f.state == FState::Running)
        .map(|(k, f)| {
            serde_json::json!({"key": k, "remote": f.remote, "kind": if f.kind == FKind::Backup { "backup" } else { "restore" }, "jobId": f.job_id, "name": f.name, "detail": f.detail, "started": f.started})
        })
        .collect();
    let v = serde_json::json!({ "follows": list });
    let path = index_path(ctx);
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, serde_json::to_string_pretty(&v).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn load_index(ctx: &Ctx) -> Vec<(String, Follow)> {
    let Ok(text) = std::fs::read_to_string(index_path(ctx)) else { return vec![] };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { return vec![] };
    let re = regex::Regex::new("^[0-9a-f]{32}$").unwrap();
    v["follows"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|f| {
            let s = |k: &str| f[k].as_str().unwrap_or("").to_owned();
            let remote = s("remote");
            if !re.is_match(&remote) {
                return None;
            }
            Some((
                s("key"),
                Follow {
                    remote,
                    kind: if s("kind") == "restore" { FKind::Restore } else { FKind::Backup },
                    job_id: s("jobId"),
                    name: s("name"),
                    detail: s("detail"),
                    log: vec![],
                    offset: 0,
                    state: FState::Running,
                    exit: None,
                    fails: 0,
                    polling: false,
                    started: f["started"].as_i64().unwrap_or(0),
                    cancel_busy: false,
                    message: None,
                },
            ))
        })
        .collect()
}

/// Keychain record for one job: `backup-<job id>` / `secret`.
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Secrets {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub db_password: String,
}

pub fn load_secrets(job_id: &str) -> Option<Secrets> {
    crate::keychain::get(&format!("backup-{job_id}"), "secret").and_then(|s| serde_json::from_str(&s).ok())
}

pub fn store_secrets(job_id: &str, s: &Secrets) -> anyhow::Result<()> {
    crate::keychain::set(&format!("backup-{job_id}"), "secret", &serde_json::to_string(s)?)
}

/// Parses a `BK=save|delete|config …` result line.
pub fn save_result(out: &anyhow::Result<crate::ssh::Output>) -> Result<String, String> {
    match out {
        Ok(o) => match o.stdout.lines().map(|l| l.trim_end_matches('\r')).find(|l| l.starts_with("BK=save ") || l.starts_with("BK=delete ") || l.starts_with("BK=config ")) {
            Some(l) if kv(l, "ok") == Some("1") => Ok(l.to_owned()),
            Some(l) => Err(kind_text(kv(l, "fail").unwrap_or("other")).to_owned()),
            None => Err(if o.stderr.trim().is_empty() { format!("The server gave no answer (exit {}).", o.code) } else { tail_lines(&o.stderr, 4) }),
        },
        Err(e) => Err(format!("{e:#}")),
    }
}

impl BackupView {
    pub fn new(ctx: Ctx, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let poll = crate::remote::every(cx, 3, |v: &mut Self, cx| {
            let visible = is_visible(&v.ctx, Section::Backup, cx);
            let came_back = visible && !v.was_visible;
            v.was_visible = visible;
            if !visible {
                return;
            }
            let running = v.read.as_ref().is_some_and(|r| r.rows.iter().any(|row| row.current.is_some())) || v.follows.values().any(|f| f.state == FState::Running);
            if came_back || (running && crate::store::now() - v.last_read >= 30) {
                v.refresh(cx);
            }
        });
        let follow = crate::remote::every(cx, 2, |v: &mut Self, cx| {
            let keys: Vec<String> = v.follows.iter().filter(|(_, f)| f.state == FState::Running && !f.polling).map(|(k, _)| k.clone()).collect();
            for k in keys {
                v.poll_follow(k, cx);
            }
        });
        let mut v = BackupView {
            ctx,
            read: None,
            error: None,
            reading: false,
            last_read: 0,
            was_visible: true,
            expanded: HashSet::new(),
            details: HashMap::new(),
            follows: HashMap::new(),
            busy: HashMap::new(),
            cron_busy: false,
            action_error: None,
            _poll: poll,
            _follow: follow,
        };
        for (k, f) in load_index(&v.ctx) {
            v.follows.insert(k, f);
        }
        v.refresh(cx);
        v
    }

    fn session(&self) -> std::sync::Arc<crate::ssh::Session> {
        self.ctx.session.clone()
    }

    pub fn tz(&self) -> String {
        self.read.as_ref().map(|r| r.tz.clone()).filter(|t| !t.is_empty()).unwrap_or_else(|| self.ctx.info.tz.clone())
    }

    pub fn server_now(&self) -> i64 {
        match &self.read {
            Some(r) => r.now + (crate::store::now() - r.read_at),
            None => crate::store::now() + self.ctx.info.clock_skew,
        }
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.reading {
            return;
        }
        self.reading = true;
        cx.notify();
        let s = self.session();
        let script = sh::read_script();
        crate::remote::run(cx, move || sh::run(&s, &script, &[], READ_TIMEOUT), |v: &mut Self, out, _| {
            v.reading = false;
            v.last_read = crate::store::now();
            match out {
                Ok(o) => match parse_read(&o.stdout) {
                    Ok(r) => {
                        v.read = Some(r);
                        v.error = None;
                    }
                    Err(e) => v.error = Some(if o.stderr.trim().is_empty() { e } else { format!("{e}\n{}", tail_lines(&o.stderr, 4)) }),
                },
                Err(e) => v.error = Some(format!("{e:#}")),
            }
        })
        .detach();
    }

    fn job(&self, id: &str) -> Option<Job> {
        self.read.as_ref()?.rows.iter().find(|r| r.job.id == id).map(|r| r.job.clone())
    }

    fn is_running(&self, id: &str) -> bool {
        self.follows.get(&format!("bk:{id}")).is_some_and(|f| f.state == FState::Running)
            || self.follows.get(&format!("rs:{id}")).is_some_and(|f| f.state == FState::Running)
            || self.read.as_ref().is_some_and(|r| r.rows.iter().any(|row| row.job.id == id && row.current.is_some()))
    }

    // ---- details: runs + restore points (§3.7.8, §3.7.9) ----

    fn toggle_expand(&mut self, id: String, cx: &mut Context<Self>) {
        if !self.expanded.remove(&id) {
            self.expanded.insert(id.clone());
            let stale = self.details.get(&id).is_none_or(|d| crate::store::now() - d.at > 30 || d.runs.is_none());
            if stale {
                self.load_details(&id, cx);
            }
        }
        cx.notify();
    }

    fn load_details(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(job) = self.job(id) else { return };
        let d = self.details.entry(id.to_owned()).or_default();
        if d.loading_runs || d.loading_points {
            return;
        }
        d.loading_runs = true;
        d.loading_points = true;
        d.at = crate::store::now();
        let (s1, s2) = (self.session(), self.session());
        let runs = sh::runs_script(&job.id);
        let id1 = job.id.clone();
        crate::remote::run(cx, move || sh::run(&s1, &runs, &[], READ_TIMEOUT), move |v: &mut Self, out, _| {
            let d = v.details.entry(id1).or_default();
            d.loading_runs = false;
            d.runs = Some(match out {
                Ok(o) if o.stdout.contains("BK=end") => {
                    let mut list: Vec<RunRec> = o.stdout.lines().filter_map(|l| l.strip_prefix("BK=run data=")).filter_map(|b| serde_json::from_str::<RunRec>(b64d(b).trim()).ok()).filter(|r| !r.run_id.is_empty()).collect();
                    list.sort_by(|a, b| b.run_id.cmp(&a.run_id));
                    Ok(list)
                }
                Ok(o) => Err(tail_lines(&o.stderr, 4)),
                Err(e) => Err(format!("{e:#}")),
            });
        })
        .detach();
        let points = sh::points_script(&job.id, &job.destination.id, &job.rdir());
        let id2 = job.id.clone();
        crate::remote::run(cx, move || sh::run(&s2, &points, &[], Duration::from_secs(60)), move |v: &mut Self, out, _| {
            let job = v.job(&id2).unwrap_or_else(|| job.clone());
            let d = v.details.entry(id2).or_default();
            d.loading_points = false;
            d.points = Some(match out {
                Ok(o) => parse_points(&o.stdout, &job).map_err(|e| if o.stderr.trim().is_empty() { e } else { format!("{e}\n{}", tail_lines(&o.stderr, 3)) }),
                Err(e) => Err(format!("{e:#}")),
            });
        })
        .detach();
    }

    fn invalidate(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(d) = self.details.get_mut(id) {
            d.at = 0;
        }
        if self.expanded.contains(id) {
            self.load_details(id, cx);
        }
    }

    // ---- run now / restore: detached job runner (§3.7.5, §3.7.6) ----

    pub fn run_now(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(job) = self.job(&id) else { return };
        let key = format!("bk:{id}");
        if self.follows.get(&key).is_some_and(|f| f.state == FState::Running) {
            self.open_follow(key, window, cx);
            return;
        }
        self.busy.insert(id.clone(), "run");
        cx.notify();
        let script = sh::launch_script(&format!("bk-{id}"), "backup", &sh::run_now_body(&id));
        let s = self.session();
        crate::remote::run(cx, move || sh::run(&s, &script, &[], Duration::from_secs(30)), move |v: &mut Self, out, cx| {
            v.busy.remove(&id);
            v.on_launch(key, FKind::Backup, &job, String::new(), out, cx);
        })
        .detach();
    }

    pub fn launch_restore(&mut self, job: Job, body: String, detail: String, cx: &mut Context<Self>) {
        let key = format!("rs:{}", job.id);
        let script = sh::launch_script(&format!("rs-{}", job.id), "restore", &body);
        let s = self.session();
        self.busy.insert(job.id.clone(), "restore");
        cx.notify();
        crate::remote::run(cx, move || sh::run(&s, &script, &[], Duration::from_secs(30)), move |v: &mut Self, out, cx| {
            v.busy.remove(&job.id);
            v.on_launch(key, FKind::Restore, &job, detail, out, cx);
        })
        .detach();
    }

    fn on_launch(&mut self, key: String, kind: FKind, job: &Job, detail: String, out: anyhow::Result<crate::ssh::Output>, cx: &mut Context<Self>) {
        let what = if kind == FKind::Backup { "backup" } else { "restore" };
        let o = match out {
            Ok(o) => o,
            Err(e) => return overlay::err(cx, format!("Could not start the {what}: {e:#}")),
        };
        let Some(line) = bk_line(&o.stdout, "JOB=") else {
            return overlay::err(cx, format!("Could not start the {what}: {}", if o.stderr.trim().is_empty() { "no answer".into() } else { tail_lines(&o.stderr, 3) }));
        };
        let remote = kv(line, "jobId").unwrap_or("").to_owned();
        if line.starts_with("JOB=running") {
            let held_kind = o.stdout.lines().find_map(|l| l.strip_prefix("kind=")).unwrap_or("").trim().to_owned();
            if held_kind != what || remote.len() != 32 {
                return overlay::toast(cx, Tone::Warn, format!("A {held_kind} of {} runs now.", job.name));
            }
        } else if !line.starts_with("JOB=started") || remote.len() != 32 {
            let reason = kv(line, "reason").unwrap_or("other");
            return overlay::err(cx, format!("Could not start the {what}: {}", kind_text(reason)));
        }
        self.follows.insert(
            key.clone(),
            Follow {
                remote,
                kind,
                job_id: job.id.clone(),
                name: job.name.clone(),
                detail,
                log: vec![],
                offset: 0,
                state: FState::Running,
                exit: None,
                fails: 0,
                polling: false,
                started: crate::store::now(),
                cancel_busy: false,
                message: None,
            },
        );
        save_index(&self.ctx, &self.follows);
        self.poll_follow(key.clone(), cx);
        if let Some(window) = cx.active_window() {
            let weak = cx.entity().downgrade();
            cx.defer(move |cx| {
                let _ = window.update(cx, |_, window, cx| {
                    let _ = weak.update(cx, |v, cx| v.open_follow(key, window, cx));
                });
            });
        }
    }

    pub fn open_follow(&mut self, key: String, window: &mut Window, cx: &mut Context<Self>) {
        let parent = cx.entity();
        let d = cx.new(|cx| dialogs::RunDialog::new(parent, key, window, cx));
        overlay::open_modal(cx, d.into());
    }

    fn poll_follow(&mut self, key: String, cx: &mut Context<Self>) {
        let Some(f) = self.follows.get_mut(&key) else { return };
        if f.polling || f.state != FState::Running {
            return;
        }
        f.polling = true;
        let script = sh::follow_script(&f.remote, f.offset);
        let s = self.session();
        crate::remote::run(cx, move || sh::run(&s, &script, &[], Duration::from_secs(20)), move |v: &mut Self, out, cx| v.on_follow(key, out, cx)).detach();
    }

    fn on_follow(&mut self, key: String, out: anyhow::Result<crate::ssh::Output>, cx: &mut Context<Self>) {
        let Some(f) = self.follows.get_mut(&key) else { return };
        f.polling = false;
        let o = match out {
            Ok(o) if o.stdout.contains("FOLLOW=") => o,
            _ => {
                f.fails += 1;
                if f.fails >= 5 {
                    f.state = FState::Lost;
                    f.message = Some("Rigs lost track of this run. It may still run on the server.".into());
                    self.end_follow(key, cx);
                }
                return;
            }
        };
        f.fails = 0;
        let status = bk_line(&o.stdout, "FOLLOW=").unwrap_or("FOLLOW=gone");
        if status != "FOLLOW=ok" {
            f.state = FState::Lost;
            f.message = Some(if status == "FOLLOW=denied" { "Rigs cannot read the log of this run.".into() } else { "The run's folder is gone from the server.".into() });
            self.end_follow(key, cx);
            return;
        }
        let done: Option<i32> = bk_line(&o.stdout, "DONE=").and_then(|l| l.trim_start_matches("DONE=").trim().parse().ok());
        let alive = bk_line(&o.stdout, "ALIVE=").map(|l| l.trim_start_matches("ALIVE=").trim().to_owned());
        let chunk = bk_line(&o.stdout, "chunk=").map(|l| l.trim_start_matches("chunk=")).unwrap_or("");
        let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, chunk.trim()).unwrap_or_default();
        let full = bytes.len() >= 65536;
        f.offset += bytes.len() as u64;
        f.log.extend_from_slice(&bytes);
        if f.log.len() > MAX_LOG {
            let cut = f.log.len() - MAX_LOG;
            f.log.drain(..cut);
        }
        if full {
            self.poll_follow(key, cx);
            return;
        }
        if let Some(rc) = done {
            f.exit = Some(rc);
            let p = f.progress();
            f.state = match &p.result {
                Some((_, st, _, _)) if st == "cancelled" => FState::Cancelled,
                None if rc == 143 || rc == 130 => FState::Cancelled,
                Some((_, st, _, _)) if ["success", "partial", "skipped"].contains(&st.as_str()) => FState::Done,
                None if rc == 0 => FState::Done,
                _ => FState::Failed,
            };
            self.end_follow(key, cx);
        } else if alive.as_deref() == Some("no") {
            f.state = FState::Failed;
            f.message = Some("The run stopped without a result.".into());
            self.end_follow(key, cx);
        }
    }

    fn end_follow(&mut self, key: String, cx: &mut Context<Self>) {
        save_index(&self.ctx, &self.follows);
        let Some(f) = self.follows.get(&key) else { return };
        let p = f.progress();
        let (name, kind, job_id) = (f.name.clone(), f.kind, f.job_id.clone());
        let status = p.result.as_ref().map(|r| r.1.clone()).unwrap_or_default();
        let cause = p.result.as_ref().and_then(|r| r.3.clone()).map(|k| kind_text(&k).to_owned());
        match (kind, f.state) {
            (FKind::Backup, FState::Done) if status == "partial" => overlay::toast(cx, Tone::Warn, format!("Backup “{name}”: done with a problem.")),
            (FKind::Backup, FState::Done) if status == "skipped" => overlay::toast(cx, Tone::Warn, format!("Backup “{name}” was skipped: another run holds the lock.")),
            (FKind::Backup, FState::Done) => overlay::ok(cx, format!("Backup “{name}” completed.")),
            (FKind::Restore, FState::Done) => overlay::ok(cx, format!("Restored “{name}”{}.", if f.detail.is_empty() { String::new() } else { format!(" to {}", f.detail) })),
            (_, FState::Cancelled) => overlay::toast(cx, Tone::Muted, format!("{} of “{name}” cancelled.", if kind == FKind::Backup { "Backup" } else { "Restore" })),
            (_, FState::Lost) => overlay::toast(cx, Tone::Warn, f.message.clone().unwrap_or_default()),
            _ => overlay::err(cx, format!("{}: the {} failed. {}", name, if kind == FKind::Backup { "backup" } else { "restore" }, cause.or(f.message.clone()).unwrap_or_default())),
        }
        self.refresh(cx);
        self.invalidate(&job_id, cx);
    }

    pub fn cancel_follow(&mut self, key: String, cx: &mut Context<Self>) {
        let Some(f) = self.follows.get_mut(&key) else { return };
        if f.cancel_busy {
            return;
        }
        f.cancel_busy = true;
        let script = match f.kind {
            FKind::Backup => sh::cancel_backup_script(&f.job_id),
            FKind::Restore => sh::cancel_runner_script(&f.remote, &format!("rs-{}", f.job_id)),
        };
        let s = self.session();
        crate::remote::run(cx, move || sh::run(&s, &script, &[], Duration::from_secs(20)), move |v: &mut Self, out, cx| {
            if let Some(f) = v.follows.get_mut(&key) {
                f.cancel_busy = false;
            }
            let state = out.as_ref().ok().and_then(|o| o.stdout.lines().find_map(|l| l.strip_prefix("BK=cancel state=").or_else(|| l.strip_prefix("CANCEL=")).map(|s| s.trim().to_owned()))).unwrap_or_else(|| "error".into());
            match state.as_str() {
                "sent" | "done" | "gone" => {}
                "refused" => overlay::toast(cx, Tone::Warn, "Too late to cancel: the upload is complete."),
                _ => overlay::err(cx, "Rigs could not cancel the run."),
            }
            v.poll_follow(key, cx);
        })
        .detach();
    }

    // ---- job actions ----

    pub fn create_job(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_editor(None, window, cx);
    }

    fn open_editor(&mut self, job: Option<Job>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(read) = self.read.clone() else { return };
        let (ctx, parent, tz, now) = (self.ctx.clone(), cx.entity().downgrade(), self.tz(), self.server_now());
        let d = cx.new(|cx| dialogs::JobEditor::new(ctx, parent, job, &read, tz, now, window, cx));
        overlay::open_modal(cx, d.into());
    }

    fn toggle_enabled(&mut self, id: String, on: bool, cx: &mut Context<Self>) {
        let Some(job) = self.job(&id) else { return };
        if self.read.as_ref().is_some_and(|r| r.cron_state == "missing") && on {
            overlay::toast(cx, Tone::Warn, "Cron is not on this server, so the job cannot run on a schedule.");
        }
        self.busy.insert(id.clone(), "toggle");
        cx.notify();
        let script = sh::toggle_script(&id, on, &job.rev);
        let s = self.session();
        crate::remote::run(cx, move || sh::run(&s, &script, &[], Duration::from_secs(90)), move |v: &mut Self, out, cx| {
            v.busy.remove(&id);
            match save_result(&out) {
                Ok(_) => overlay::ok(cx, if on { format!("“{}” runs on its schedule again.", job.name) } else { format!("“{}” is off. It runs only when you start it.", job.name) }),
                Err(e) => overlay::err(cx, format!("Could not change “{}”: {e}", job.name)),
            }
            v.refresh(cx);
        })
        .detach();
    }

    fn repair(&mut self, id: String, cx: &mut Context<Self>) {
        self.busy.insert(id.clone(), "repair");
        cx.notify();
        let script = sh::repair_script(&id);
        let s = self.session();
        crate::remote::run(cx, move || sh::run(&s, &script, &[], Duration::from_secs(90)), move |v: &mut Self, out, cx| {
            v.busy.remove(&id);
            match save_result(&out) {
                Ok(_) => overlay::ok(cx, "The schedule is back in the crontab."),
                Err(e) => overlay::err(cx, format!("Could not repair the schedule: {e}")),
            }
            v.refresh(cx);
        })
        .detach();
    }

    fn remove_orphan(&mut self, line: String, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        overlay::confirm(
            cx,
            "Remove this schedule?",
            "The crontab has a backup schedule, but its job is not on the server. Removing the line changes nothing else.",
            Some(line.clone()),
            "Remove",
            true,
            move |_, cx| {
                let line = line.clone();
                let _ = weak.update(cx, |v, cx| {
                    let script = sh::orphan_script(&line);
                    let s = v.session();
                    crate::remote::run(cx, move || sh::run(&s, &script, &[], Duration::from_secs(90)), |v: &mut Self, out, cx| {
                        match save_result(&out) {
                            Ok(_) => overlay::ok(cx, "Removed the schedule from the crontab."),
                            Err(e) => overlay::err(cx, format!("Could not remove the line: {e}")),
                        }
                        v.refresh(cx);
                    })
                    .detach();
                });
            },
        );
    }

    fn delete_job(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(job) = self.job(&id) else { return };
        let points = self.details.get(&id).and_then(|d| d.points.as_ref()).and_then(|p| p.as_ref().ok()).map(|p| p.iter().filter(|p| p.has_manifest).count());
        let (ctx, parent) = (self.ctx.clone(), cx.entity().downgrade());
        let d = cx.new(|cx| dialogs::DeleteDialog::new(ctx, parent, job, points, window, cx));
        overlay::open_modal(cx, d.into());
    }

    pub fn after_delete(&mut self, id: &str, cx: &mut Context<Self>) {
        crate::keychain::delete(&format!("backup-{id}"), "secret");
        self.details.remove(id);
        self.expanded.remove(id);
        self.refresh(cx);
    }

    pub fn after_save(&mut self, id: &str, cx: &mut Context<Self>) {
        self.refresh(cx);
        self.invalidate(id, cx);
    }

    fn delete_point(&mut self, job: Job, point: RPoint, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        overlay::confirm(
            cx,
            "Delete this backup?",
            format!("Deletes the archive and its manifest from {}. It cannot be restored afterwards.", job.destination.bucket),
            Some(point.file.clone()),
            "Delete",
            true,
            move |_, cx| {
                let (job, point) = (job.clone(), point.clone());
                let _ = weak.update(cx, |v, cx| {
                    let script = sh::delete_point_script(&job.id, &job.destination.id, &job.rdir(), &point.file);
                    let s = v.session();
                    let id = job.id.clone();
                    crate::remote::run(cx, move || sh::run(&s, &script, &[], Duration::from_secs(60)), move |v: &mut Self, out, cx| {
                        match save_result(&out) {
                            Ok(_) => overlay::ok(cx, "Backup deleted."),
                            Err(e) => overlay::err(cx, format!("Could not delete the backup: {e}")),
                        }
                        v.invalidate(&id, cx);
                    })
                    .detach();
                });
            },
        );
    }

    fn restore(&mut self, job: Job, point: RPoint, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_running(&job.id) {
            overlay::toast(cx, Tone::Warn, format!("A backup or restore of “{}” runs now.", job.name));
            return;
        }
        let home = self.read.as_ref().map(|r| r.home.clone()).unwrap_or_default();
        let (ctx, parent) = (self.ctx.clone(), cx.entity().downgrade());
        let d = cx.new(|cx| dialogs::RestoreDialog::new(ctx, parent, job, point, home, window, cx));
        overlay::open_modal(cx, d.into());
    }

    fn show_log(&mut self, job: Job, run: RunRec, window: &mut Window, cx: &mut Context<Self>) {
        let (ctx, tz) = (self.ctx.clone(), self.tz());
        let d = cx.new(|cx| dialogs::LogDialog::new(ctx, job, run, tz, window, cx));
        overlay::open_modal(cx, d.into());
    }

    fn install_rclone(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(r) = self.read.as_ref().map(|r| r.rclone.clone()) else { return };
        let (ctx, parent) = (self.ctx.clone(), cx.entity().downgrade());
        let d = cx.new(|cx| dialogs::InstallDialog::new(ctx, parent, r, window, cx));
        overlay::open_modal(cx, d.into());
    }

    fn cron_action(&mut self, install: bool, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        let (title, body, label) = if install {
            ("Install cron?", "Installs the cron package with the server's package manager and starts the service. Runs with sudo.", "Install cron")
        } else {
            ("Start cron?", "Starts the cron service and enables it at boot. Runs with sudo.", "Start cron")
        };
        overlay::confirm(cx, title, body, None, label, false, move |_, cx| {
            let _ = weak.update(cx, |v, cx| {
                v.cron_busy = true;
                cx.notify();
                let s = v.session();
                sudo_exec(cx, &s, sh::cron_script(install), move |v: &mut Self, out, cx| {
                    v.cron_busy = false;
                    match out {
                        Ok(o) if o.stdout.contains("OK") => overlay::ok(cx, if install { "Cron is installed and running." } else { "Cron is running." }),
                        Ok(o) => overlay::err(cx, format!("Rigs could not change the cron service. {}", tail_lines(&format!("{}\n{}", o.stdout, o.stderr), 4))),
                        Err(e) => overlay::err(cx, format!("{e:#}")),
                    }
                    v.refresh(cx);
                });
            });
        });
    }

    // ---- view ----

    fn health(&self, row: &Row, now: i64) -> (&'static str, String) {
        let job = &row.job;
        let last = row.last.as_ref();
        let eff = last.map(|l| l.effective()).unwrap_or_default();
        let finished = last.and_then(|l| l.finished_at.as_deref().and_then(iso_secs));
        let success_at = last.and_then(|l| l.last_success_at.as_deref().and_then(iso_secs));
        if !job.enabled {
            return ("off", "Off. Runs only when you start it.".into());
        }
        if ["failed", "partial", "interrupted"].contains(&eff.as_str()) {
            return ("failed", format!("The last backup failed {}.", finished.map(|f| ago(now - f)).unwrap_or_default()));
        }
        let since = success_at.or_else(|| iso_secs(&job.created_at));
        if let (Some(late), Some(since)) = (job.late_after.filter(|l| *l > 0), since) {
            if now - since > late {
                return ("late", format!("No good backup since {}. It is late.", ago(now - since)));
            }
        }
        if let Some(s) = success_at {
            return ("ok", format!("Last backup {}.", ago(now - s)));
        }
        ("never", "No backup yet.".into())
    }

    fn render_row(&self, row: &Row, t: &Theme, read: &Read, tzz: &jiff::tz::TimeZone, now: i64, cx: &mut Context<Self>) -> AnyElement {
        let job = &row.job;
        let id = job.id.clone();
        let expanded = self.expanded.contains(&id);
        let running = self.is_running(&id);
        let busy = self.busy.get(&id).copied();
        let (dot_state, dot_text) = self.health(row, now);
        let dot_color = match dot_state {
            "ok" => t.success,
            "failed" => t.danger,
            "late" => t.warn,
            "off" => t.idle,
            _ => t.dim,
        };
        let sched_missing = job.enabled && read.cron_state != "missing" && !read.scheduled.contains(&id);
        let p = provider(&job.destination.provider);
        let last = row.last.as_ref();
        let status_text: AnyElement = if running {
            h_flex().gap(px(6.)).items_center().child(ui::spinner(SharedString::from(format!("run-{id}")), 12., t.accent)).child(div().text_size(px(12.5)).text_color(t.accent).child("Runs now")).into_any_element()
        } else {
            match last {
                Some(l) => h_flex().gap(px(6.)).items_center().child(ui::dot(dot_color, 7.)).child(ui::pill(t, outcome(&l.status), outcome_tone(&l.status))).into_any_element(),
                None => h_flex().gap(px(6.)).items_center().child(ui::dot(dot_color, 7.)).child(div().text_size(px(12.)).text_color(t.muted).child("No runs yet")).into_any_element(),
            }
        };
        let next = if !job.enabled {
            "Manual".to_owned()
        } else {
            match parse_cron(&job.schedule.cron).ok().and_then(|c| c.next_after(now, tzz)) {
                Some(n) => format!("Next {} ({})", fmt_server_time(n, tzz), self.tz()),
                None => "No next run".into(),
            }
        };
        let hover = t.row_hover;
        let id_x = id.clone();
        let mut actions = h_flex().w(px(156.)).gap(px(2.)).items_center().justify_end();
        let id_t = id.clone();
        actions = actions.child(div().pr(px(6.)).child(ui::toggle(t, SharedString::from(format!("en-{id}")), job.enabled, cx.listener(move |v, _, _, cx| {
            if v.busy.contains_key(&id_t) {
                return;
            }
            let on = !v.job(&id_t).is_some_and(|j| j.enabled);
            v.toggle_enabled(id_t.clone(), on, cx);
        }))));
        if running {
            let key = if self.follows.get(&format!("rs:{id}")).is_some_and(|f| f.state == FState::Running) { format!("rs:{id}") } else { format!("bk:{id}") };
            let has_follow = self.follows.contains_key(&key);
            actions = actions.child(if has_follow {
                ui::icon_button(t, SharedString::from(format!("view-{id}")), "square-terminal", "Show live output", cx.listener(move |v, _, window, cx| v.open_follow(key.clone(), window, cx))).into_any_element()
            } else {
                ui::icon_button(t, SharedString::from(format!("view-{id}")), "loader-circle", "A scheduled run is in progress", |_, _, _| {}).opacity(0.5).into_any_element()
            });
        } else {
            let id_r = id.clone();
            actions = actions.child(if busy == Some("run") {
                div().size(px(26.)).flex().items_center().justify_center().child(ui::spinner(SharedString::from(format!("rs-{id}")), 13., t.dim)).into_any_element()
            } else {
                ui::icon_button(t, SharedString::from(format!("run-{id}")), "play", "Run backup now", cx.listener(move |v, _, window, cx| v.run_now(id_r.clone(), window, cx))).into_any_element()
            });
        }
        let lock_tip = format!("A backup or restore of {} runs now.", job.name);
        let id_e = id.clone();
        let id_d = id.clone();
        actions = actions
            .child(if running {
                ui::icon_button(t, SharedString::from(format!("edit-{id}")), "pencil", &lock_tip, |_, _, _| {}).opacity(0.4).into_any_element()
            } else {
                ui::icon_button(t, SharedString::from(format!("edit-{id}")), "pencil", "Edit", cx.listener(move |v, _, window, cx| {
                    let job = v.job(&id_e);
                    v.open_editor(job, window, cx)
                }))
                .into_any_element()
            })
            .child(if running {
                ui::icon_button(t, SharedString::from(format!("del-{id}")), "trash-2", &lock_tip, |_, _, _| {}).opacity(0.4).into_any_element()
            } else {
                ui::icon_button(t, SharedString::from(format!("del-{id}")), "trash-2", "Delete", cx.listener(move |v, _, window, cx| v.delete_job(id_d.clone(), window, cx))).into_any_element()
            });

        let main = h_flex()
            .id(SharedString::from(format!("row-{id}")))
            .px(px(14.))
            .py(px(9.))
            .gap(px(12.))
            .items_center()
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .on_click(cx.listener(move |v, _, _, cx| v.toggle_expand(id_x.clone(), cx)))
            .child(ui::icon(if expanded { "chevron-down" } else { "chevron-right" }, 13., t.dim))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.))
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .child(ui::icon(if job.is_db() { "database" } else { "folder" }, 13., t.muted))
                            .child(div().truncate().text_size(px(13.)).font_weight(FontWeight::MEDIUM).text_color(t.foreground).child(job.name.clone()))
                            .when(job.is_db(), |d| d.child(ui::pill(t, engine_label(job.source.engine.as_deref().unwrap_or("")), Tone::Accent)))
                            .when(!read.confs.contains(&job.destination.id), |d| d.child(ui::pill(t, "Keys missing", Tone::Danger)))
                            .when(sched_missing, |d| d.child(ui::pill(t, "Schedule missing", Tone::Warn))),
                    )
                    .child(div().truncate().text_size(px(11.5)).font_family(MONO).text_color(t.dim).child(format!("{} → S3", job.source_label()))),
            )
            .child(
                v_flex()
                    .w(px(190.))
                    .gap(px(2.))
                    .child(div().truncate().text_size(px(12.5)).text_color(t.foreground).child(p.label))
                    .child(div().truncate().text_size(px(11.5)).font_family(MONO).text_color(t.dim).child(rdir(&job.destination.bucket, &job.destination.path, "", ""))),
            )
            .child(v_flex().w(px(210.)).gap(px(3.)).child(status_text).child(div().truncate().text_size(px(11.5)).text_color(t.dim).child(if running { next.clone() } else { format!("{dot_text} {next}") })))
            .child(
                v_flex()
                    .w(px(120.))
                    .gap(px(2.))
                    .child(div().text_size(px(12.)).text_color(t.foreground).child(last.and_then(|l| iso_secs(&l.started_at)).map(|s| ago(now - s)).unwrap_or_else(|| "—".into())))
                    .child(div().text_size(px(11.5)).text_color(t.dim).child(match last {
                        Some(l) => [l.bytes.map(ui::bytes), l.duration_sec.map(fmt_dur)].into_iter().flatten().collect::<Vec<_>>().join(" · "),
                        None => String::new(),
                    })),
            )
            .child(actions);
        let mut col = v_flex().w_full().child(main);
        if expanded {
            col = col.child(self.render_details(row, t, read, tzz, now, sched_missing, cx));
        }
        col.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_details(&self, row: &Row, t: &Theme, read: &Read, tzz: &jiff::tz::TimeZone, _now: i64, sched_missing: bool, cx: &mut Context<Self>) -> AnyElement {
        let job = row.job.clone();
        let id = job.id.clone();
        let d = self.details.get(&id);
        let mut body = v_flex().px(px(14.)).pb(px(14.)).pt(px(2.)).pl(px(39.)).gap(px(12.));
        // Notices
        if sched_missing {
            let id_r = id.clone();
            body = body.child(ui::notice(
                t,
                Tone::Warn,
                "triangle-alert",
                "The schedule of this backup is not in the crontab.",
                Some(ui::button(SharedString::from(format!("repair-{id}")), "Repair").small().loading(self.busy.get(&id) == Some(&"repair")).on_click(cx.listener(move |v, _, _, cx| v.repair(id_r.clone(), cx))).render(t).into_any_element()),
            ));
        }
        if !read.confs.contains(&job.destination.id) {
            body = body.child(ui::notice(t, Tone::Danger, "key-round", "The destination keys are not on the server. Edit the job and enter the access key and secret again.", None));
        }
        if !job.destination.can_delete {
            body = body.child(ui::notice(t, Tone::Muted, "info", "Old backups stay: these keys cannot delete files.", None));
        }
        if let Some(l) = row.last.as_ref() {
            if l.warnings.iter().any(|w| w == "files_changed") {
                body = body.child(ui::notice(t, Tone::Muted, "info", "Some files changed during the last backup. The archive has the version tar read.", None));
            }
            if l.warnings.iter().any(|w| w == "future_archives") {
                body = body.child(ui::notice(t, Tone::Warn, "clock", "Some backups have a time in the future, so Rigs does not remove them. Check the server's clock.", None));
            }
            if l.warnings.iter().any(|w| w == "copied_live") {
                body = body.child(ui::notice(t, Tone::Warn, "database", "sqlite3 is not on the server, so the database file was copied as it is. Install sqlite3 for consistent copies.", None));
            }
            if ["failed", "partial", "interrupted"].contains(&l.status.as_str()) {
                let cause = l.error_kind.as_deref().map(|k| explain(k, l.reason.as_deref())).unwrap_or_else(|| outcome(&l.status).into());
                let (job_l, run_l) = (job.clone(), l.clone());
                body = body.child(ui::notice(
                    t,
                    if l.status == "failed" { Tone::Danger } else { Tone::Warn },
                    "circle-alert",
                    format!("Last run {}: {}{}", outcome(&l.status).to_lowercase(), cause, l.step.is_empty().then(String::new).unwrap_or_else(|| format!(" (step: {})", step_label(&l.step)))),
                    Some(ui::button(SharedString::from(format!("lastlog-{id}")), "Show log").small().on_click(cx.listener(move |v, _, window, cx| v.show_log(job_l.clone(), run_l.clone(), window, cx))).render(t).into_any_element()),
                ));
            }
        }
        // Summary line
        body = body.child(
            h_flex()
                .gap(px(16.))
                .flex_wrap()
                .text_size(px(12.))
                .text_color(t.muted)
                .child(format!("Schedule: {}", if job.enabled { describe_cron(&job.schedule.cron) } else { "Manual".into() }))
                .child(format!("Keep last {}", job.keep_last))
                .child(div().font_family(MONO).child(format!("s3://{}", job.rdir()))),
        );
        // Runs
        let runs_el: AnyElement = match d.and_then(|d| d.runs.as_ref()) {
            None => v_flex().gap(px(6.)).child(ui::skeleton(t, relative(1.).into(), 28.)).child(ui::skeleton(t, relative(1.).into(), 28.)).into_any_element(),
            Some(Err(e)) => ui::notice(t, Tone::Danger, "circle-alert", format!("Could not read the runs. {e}"), None).into_any_element(),
            Some(Ok(runs)) if runs.is_empty() => div().text_size(px(12.)).text_color(t.dim).child("No runs yet.").into_any_element(),
            Some(Ok(runs)) => {
                let mut rows = vec![];
                for (i, r) in runs.iter().take(20).enumerate() {
                    let started = iso_secs(&r.started_at);
                    let (job_l, run_l) = (job.clone(), r.clone());
                    let hover = t.row_hover;
                    rows.push(
                        h_flex()
                            .id(SharedString::from(format!("run-{id}-{i}")))
                            .px(px(12.))
                            .py(px(6.))
                            .gap(px(12.))
                            .items_center()
                            .hover(move |s| s.bg(hover))
                            .child(div().w(px(150.)).text_size(px(12.)).text_color(t.foreground).child(started.map(|s| fmt_server_time(s, tzz)).unwrap_or_default()))
                            .child(div().w(px(150.)).flex().child(ui::pill(t, outcome(&r.status), outcome_tone(&r.status))))
                            .child(div().w(px(80.)).text_size(px(12.)).font_family(MONO).text_color(t.muted).child(r.bytes.map(ui::bytes).unwrap_or_else(|| "—".into())))
                            .child(div().w(px(70.)).text_size(px(12.)).text_color(t.muted).child(r.duration_sec.map(fmt_dur).unwrap_or_else(|| "—".into())))
                            .child(div().w(px(60.)).text_size(px(11.5)).text_color(t.dim).child(r.trigger.clone()))
                            .child(div().flex_1().min_w_0().truncate().text_size(px(11.5)).text_color(t.dim).child(r.error_kind.as_deref().map(|k| explain(k, r.reason.as_deref())).unwrap_or_default()))
                            .child(ui::icon_button(t, SharedString::from(format!("log-{id}-{i}")), "scroll-text", "Show the log", cx.listener(move |v, _, window, cx| v.show_log(job_l.clone(), run_l.clone(), window, cx))))
                            .into_any_element(),
                    );
                }
                ui::card(t, rows).into_any_element()
            }
        };
        body = body.child(v_flex().child(ui::heading(t, "Runs", Some("Last 20, newest first".into()))).child(runs_el));
        // Restore points
        let points_el: AnyElement = match d.and_then(|d| d.points.as_ref()) {
            None => v_flex().gap(px(6.)).child(ui::skeleton(t, relative(1.).into(), 28.)).child(ui::skeleton(t, relative(1.).into(), 28.)).into_any_element(),
            Some(Err(e)) => ui::notice(t, Tone::Danger, "circle-alert", format!("Rigs could not read the restore points. {e}"), None).into_any_element(),
            Some(Ok(points)) if points.is_empty() => {
                let id_r = id.clone();
                h_flex()
                    .gap(px(10.))
                    .items_center()
                    .child(div().text_size(px(12.)).text_color(t.dim).child(format!("No backups of {} in the bucket yet.", job.name)))
                    .child(ui::button(SharedString::from(format!("start-{id}")), "Start backup").small().icon("play").on_click(cx.listener(move |v, _, window, cx| v.run_now(id_r.clone(), window, cx))).render(t))
                    .into_any_element()
            }
            Some(Ok(points)) => {
                let all = d.is_some_and(|d| d.all_points);
                let mut rows = vec![];
                for (i, p) in points.iter().enumerate().take(if all { usize::MAX } else { 10 }) {
                    let (state, tone) = if p.uploading {
                        ("Upload runs now", Tone::Accent)
                    } else if !p.has_manifest {
                        ("Not complete", Tone::Warn)
                    } else {
                        ("Ready", Tone::Success)
                    };
                    let (job_r, p_r) = (job.clone(), p.clone());
                    let (job_d, p_d) = (job.clone(), p.clone());
                    let hover = t.row_hover;
                    let restore_ok = p.can_restore() && !self.is_running(&id);
                    rows.push(
                        h_flex()
                            .id(SharedString::from(format!("pt-{id}-{i}")))
                            .px(px(12.))
                            .py(px(6.))
                            .gap(px(12.))
                            .items_center()
                            .hover(move |s| s.bg(hover))
                            .child(div().w(px(150.)).text_size(px(12.)).text_color(t.foreground).child(fmt_server_time(p.time, tzz)))
                            .child(div().w(px(80.)).text_size(px(12.)).font_family(MONO).text_color(t.muted).child(ui::bytes(p.size)))
                            .child(div().w(px(120.)).flex().child(ui::pill(t, state, tone)))
                            .child(div().flex_1().min_w_0().truncate().text_size(px(11.5)).font_family(MONO).text_color(t.dim).child(p.file.clone()))
                            .child(ui::button(SharedString::from(format!("restore-{id}-{i}")), "Restore…").small().icon("archive-restore").disabled(!restore_ok).tooltip(if p.can_restore() { "Restore this backup to a folder" } else { "Not complete. Rigs cannot restore it." }).on_click(cx.listener(move |v, _, window, cx| v.restore(job_r.clone(), p_r.clone(), window, cx))).render(t))
                            .child(if job.destination.can_delete && !p.uploading {
                                ui::icon_button(t, SharedString::from(format!("pdel-{id}-{i}")), "trash-2", "Delete this backup", cx.listener(move |v, _, _, cx| v.delete_point(job_d.clone(), p_d.clone(), cx))).into_any_element()
                            } else {
                                ui::icon_button(t, SharedString::from(format!("pdel-{id}-{i}")), "trash-2", "The keys cannot delete files.", |_, _, _| {}).opacity(0.4).into_any_element()
                            })
                            .into_any_element(),
                    );
                }
                if points.len() > 10 {
                    let id_a = id.clone();
                    rows.push(
                        div()
                            .id(SharedString::from(format!("pall-{id}")))
                            .px(px(12.))
                            .py(px(7.))
                            .cursor_pointer()
                            .text_size(px(12.))
                            .text_color(t.accent)
                            .on_click(cx.listener(move |v, _, _, cx| {
                                let d = v.details.entry(id_a.clone()).or_default();
                                d.all_points = !d.all_points;
                                cx.notify();
                            }))
                            .child(if all { "Show fewer".to_owned() } else { format!("Show all {}", points.len()) })
                            .into_any_element(),
                    );
                }
                ui::card(t, rows).into_any_element()
            }
        };
        let id_ref = id.clone();
        let loading = d.is_some_and(|d| d.loading_points || d.loading_runs);
        body = body.child(
            v_flex()
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .child(ui::heading(t, "Restore points", Some(format!("In {}", job.destination.bucket).into())))
                        .child(ui::icon_button(t, SharedString::from(format!("dref-{id}")), if loading { "loader-circle" } else { "refresh-cw" }, "Reload runs and restore points", cx.listener(move |v, _, _, cx| v.invalidate(&id_ref, cx)))),
                )
                .child(points_el),
        );
        div().w_full().bg(alpha(t.control, 0.35)).border_t_1().border_color(t.subtle_border).child(body).into_any_element()
    }
}

impl Render for BackupView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let Some(read) = self.read.clone() else {
            if let Some(e) = &self.error {
                return super::page("backup")
                    .child(ui::empty_state(&t, "triangle-alert", "Couldn't read the backups", e.clone(), vec![ui::button("retry", "Try again").icon("refresh-cw").loading(self.reading).on_click(cx.listener(|v, _, _, cx| v.refresh(cx))).render(&t).into_any_element()]))
                    .into_any_element();
            }
            return super::page("backup")
                .child(
                    v_flex()
                        .gap(px(14.))
                        .child(ui::skeleton(&t, px(260.).into(), 26.))
                        .child(h_flex().gap(px(12.)).children((0..4).map(|_| ui::skeleton(&t, relative(1.).into(), 64.).flex_1())))
                        .child(ui::skeleton(&t, relative(1.).into(), 220.)),
                )
                .into_any_element();
        };
        let now = self.server_now();
        let tz_name = self.tz();
        let tzz = tz_of(&tz_name);

        // Stats (§3.9.3)
        let mut running = 0;
        let mut ok = 0;
        let mut failed = 0;
        for row in &read.rows {
            if self.is_running(&row.job.id) {
                running += 1;
                continue;
            }
            let eff = row.last.as_ref().map(|l| l.effective()).unwrap_or_default();
            if eff == "success" {
                ok += 1;
            } else if ["failed", "partial", "interrupted"].contains(&eff.as_str()) {
                failed += 1;
            }
        }
        let stats = h_flex()
            .gap(px(12.))
            .flex_wrap()
            .child(ui::stat(&t, read.rows.len().to_string(), "Jobs", "on this server", t.foreground, "archive"))
            .child(ui::stat(&t, running.to_string(), "Running", "uploading now", t.accent, "loader-circle"))
            .child(ui::stat(&t, ok.to_string(), "Healthy", "last run OK", t.success, "circle-check"))
            .child(ui::stat(&t, failed.to_string(), "Failed", "need a look", if failed > 0 { t.danger } else { t.dim }, "circle-alert"));

        // Notices
        let mut notices: Vec<AnyElement> = vec![];
        if let Some(e) = &self.error {
            notices.push(ui::notice(&t, Tone::Warn, "wifi-off", format!("The last refresh failed: {e}"), Some(ui::button("retry2", "Retry").small().on_click(cx.listener(|v, _, _, cx| v.refresh(cx))).render(&t).into_any_element())).into_any_element());
        }
        if let Some((title, detail)) = &self.action_error {
            notices.push(
                v_flex()
                    .gap(px(6.))
                    .child(ui::notice(&t, Tone::Danger, "circle-alert", title.clone(), Some(ui::icon_button(&t, "dismiss-err", "x", "Dismiss", cx.listener(|v, _, _, cx| {
                        v.action_error = None;
                        cx.notify();
                    })).into_any_element())))
                    .child(ui::code_block(&t, "err-detail", detail.clone()))
                    .into_any_element(),
            );
        }
        if !read.rclone.ok() {
            let text = if read.rclone.present {
                format!("This server has rclone {}. Rigs needs rclone {} or later.", read.rclone.version.clone().unwrap_or_else(|| "?".into()), sh::RCLONE_MIN)
            } else {
                "rclone is not on this server. Backups upload with rclone, so install it first.".into()
            };
            notices.push(ui::notice(&t, Tone::Warn, "package", text, Some(ui::primary("install-rclone", "Install rclone").small().icon("download").on_click(cx.listener(|v, _, window, cx| v.install_rclone(window, cx))).render(&t).into_any_element())).into_any_element());
        }
        match read.cron_state.as_str() {
            "missing" => notices.push(ui::notice(&t, Tone::Warn, "clock", "Cron is not on this server, so backups cannot run on a schedule.", Some(ui::primary("install-cron", "Install cron").small().loading(self.cron_busy).on_click(cx.listener(|v, _, _, cx| v.cron_action(true, cx))).render(&t).into_any_element())).into_any_element()),
            "stopped" => notices.push(ui::notice(&t, Tone::Warn, "clock", "Cron does not run on this server, so scheduled backups do not start.", Some(ui::primary("start-cron", "Start cron").small().loading(self.cron_busy).on_click(cx.listener(|v, _, _, cx| v.cron_action(false, cx))).render(&t).into_any_element())).into_any_element()),
            _ => {}
        }
        if read.uid == "0" {
            notices.push(ui::notice(&t, Tone::Muted, "info", "You are logged in as root, so jobs live in /var/lib/rigs/backups and run from root's crontab.", None).into_any_element());
        }

        // Jobs table
        let jobs_el: AnyElement = if read.rows.is_empty() && read.orphans.is_empty() {
            ui::card(
                &t,
                vec![ui::empty_state(
                    &t,
                    "archive",
                    "No backup jobs yet",
                    "Create a job to back up a folder or a database of this server to S3-compatible storage.",
                    vec![ui::primary("create-empty", "Create job").icon("plus").on_click(cx.listener(|v, _, window, cx| v.create_job(window, cx))).render(&t).into_any_element()],
                )
                .into_any_element()],
            )
            .into_any_element()
        } else {
            let header = h_flex()
                .px(px(14.))
                .py(px(8.))
                .gap(px(12.))
                .child(div().w(px(13.)))
                .child(div().flex_1().child(ui::th(&t, "JOB")))
                .child(div().w(px(190.)).child(ui::th(&t, "DESTINATION")))
                .child(div().w(px(210.)).child(ui::th(&t, "STATUS")))
                .child(div().w(px(120.)).child(ui::th(&t, "LAST RUN")))
                .child(div().w(px(156.)).flex().justify_end().child(ui::th(&t, "ON · ACTIONS")))
                .into_any_element();
            let mut rows = vec![header];
            for row in &read.rows {
                rows.push(self.render_row(row, &t, &read, &tzz, now, cx));
            }
            for (i, (oid, line)) in read.orphans.iter().enumerate() {
                let line_c = line.clone();
                rows.push(
                    h_flex()
                        .px(px(14.))
                        .py(px(9.))
                        .gap(px(12.))
                        .items_center()
                        .child(ui::icon("triangle-alert", 13., t.warn))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(h_flex().gap(px(6.)).child(div().text_size(px(13.)).font_weight(FontWeight::MEDIUM).child(format!("Job {oid}"))).child(ui::pill(&t, "Orphan schedule", Tone::Warn)))
                                .child(div().truncate().text_size(px(11.5)).font_family(MONO).text_color(t.dim).child(line.clone())),
                        )
                        .child(ui::button(SharedString::from(format!("orphan-{i}")), "Remove").small().kind(ui::Kind::Danger).tooltip("The crontab has a backup schedule, but the backup is not on the server.").on_click(cx.listener(move |v, _, _, cx| v.remove_orphan(line_c.clone(), cx))).render(&t))
                        .into_any_element(),
                );
            }
            ui::card(&t, rows).into_any_element()
        };

        let subtitle = format!("Folders and databases to S3-compatible storage. rclone uploads from the server; cron runs the schedule. Times are server time ({tz_name}).");
        super::page("backup")
            .child(
                v_flex()
                    .gap(px(16.))
                    .child(ui::page_header(
                        &t,
                        "Backups",
                        Some(subtitle.into()),
                        vec![
                            ui::button("refresh", "Refresh").icon("refresh-cw").loading(self.reading).on_click(cx.listener(|v, _, _, cx| {
                                v.refresh(cx);
                                let ids: Vec<String> = v.expanded.iter().cloned().collect();
                                for id in ids {
                                    v.invalidate(&id, cx);
                                }
                            }))
                            .render(&t)
                            .into_any_element(),
                            ui::primary("create", "Create job").icon("plus").on_click(cx.listener(|v, _, window, cx| v.create_job(window, cx))).render(&t).into_any_element(),
                        ],
                    ))
                    .children(notices)
                    .child(stats)
                    .child(v_flex().child(ui::heading(&t, "Jobs", Some(format!("{} on this server", read.rows.len()).into()))).child(jobs_el))
                    .child(ui::caption(&t, "Each run streams a tar.gz of the source straight to the bucket with its SHA-256 in a manifest, then keeps the newest N. Database jobs dump to a temp folder on the server first (pg_dump, mysqldump, or sqlite3 .backup), then upload the same way.")),
            )
            .into_any_element()
    }
}
