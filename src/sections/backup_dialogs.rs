//! Backup modals: create/edit job, live run output, restore, delete,
//! install rclone and the log of a past run.

use super::model::*;
use super::{BackupView, FKind, FState, Secrets, load_secrets, save_result, sh, store_secrets};
use crate::overlay;
use crate::sections::Ctx;
use crate::theme::{MONO, Theme};
use crate::ui::{self, Tone};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::input::{InputEvent, InputState};
use gpui_base::{h_flex, v_flex};
use std::collections::HashMap;
use std::time::Duration;

fn err_text(t: &Theme, e: Option<&String>) -> impl IntoElement {
    div().when_some(e.cloned(), |d, e| d.text_size(px(11.5)).text_color(t.danger).child(e))
}

fn input_field(t: &Theme, label: &str, required: bool, id: &str, state: &Entity<InputState>, mono: bool, err: Option<&String>, hint: Option<&str>) -> Div {
    let f = if mono { ui::mono_field(t, SharedString::from(id.to_owned()), state) } else { ui::text_field(t, SharedString::from(id.to_owned()), state) };
    ui::field(
        t,
        label,
        required,
        v_flex().gap(px(4.)).child(f).child(err_text(t, err)).when_some(hint.filter(|_| err.is_none()).map(|h| h.to_owned()), |d, h| d.child(div().text_size(px(11.)).text_color(t.dim).child(h))),
    )
    .flex_1()
    .min_w(px(0.))
}

fn chips<V: Clone + PartialEq + 'static>(t: &Theme, id: &str, options: &[(V, &str)], current: &V, enabled: bool, select: impl Fn(V, &mut Window, &mut App) + 'static) -> Div {
    let select = std::rc::Rc::new(select);
    h_flex().flex_wrap().gap(px(6.)).children(options.iter().map(|(value, label)| {
        let selected = value == current;
        let v = value.clone();
        let select = select.clone();
        let hover = t.control_hover;
        div()
            .id(SharedString::from(format!("{id}-{label}")))
            .px(px(10.))
            .h(px(26.))
            .flex()
            .items_center()
            .rounded(px(6.))
            .border_1()
            .text_size(px(12.))
            .font_weight(FontWeight::MEDIUM)
            .border_color(if selected { t.accent } else { t.border })
            .bg(if selected { crate::theme::alpha(t.accent, 0.12) } else { t.control })
            .text_color(if selected { t.foreground } else { t.muted })
            .when(!enabled, |d| d.opacity(0.5))
            .when(enabled, |d| d.cursor_pointer().hover(move |s| s.bg(hover)).on_click(move |_, w, cx| select(v.clone(), w, cx)))
            .child(label.to_string())
    }))
}

fn section(t: &Theme, title: &str, body: impl IntoElement) -> Div {
    v_flex().gap(px(10.)).child(div().text_size(px(11.)).font_weight(FontWeight::SEMIBOLD).text_color(t.dim).child(title.to_uppercase())).child(body)
}

fn scroll_body(id: &str, max_h: f32, body: impl IntoElement) -> Stateful<Div> {
    div().id(SharedString::from(id.to_owned())).max_h(px(max_h)).overflow_y_scroll().pr(px(4.)).child(body)
}

// ======================= Create / edit job =======================

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sched {
    Manual,
    Hourly,
    Daily,
    Weekly,
    Monthly,
    Custom,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Testing,
    Saving,
}

pub struct JobEditor {
    ctx: Ctx,
    parent: WeakEntity<BackupView>,
    editing: Option<Job>,
    names: Vec<String>,
    tz: String,
    now: i64,
    cron_state: String,
    rclone_ok: bool,
    has_conf: bool,
    stored: Option<Secrets>,
    src_db: bool,
    engine: &'static str,
    name: Entity<InputState>,
    path: Entity<InputState>,
    db_name: Entity<InputState>,
    db_host: Entity<InputState>,
    db_port: Entity<InputState>,
    db_user: Entity<InputState>,
    db_pass: Entity<InputState>,
    db_file: Entity<InputState>,
    provider: &'static str,
    bucket: Entity<InputState>,
    folder: Entity<InputState>,
    region: Entity<InputState>,
    endpoint: Entity<InputState>,
    access: Entity<InputState>,
    secret: Entity<InputState>,
    sched: Sched,
    weekday: u32,
    time: Entity<InputState>,
    minute: Entity<InputState>,
    dom: Entity<InputState>,
    custom: Entity<InputState>,
    keep: Entity<InputState>,
    errors: HashMap<&'static str, String>,
    phase: Phase,
    test: Option<Result<bool, String>>,
    failure: Option<String>,
    _subs: Vec<Subscription>,
}

struct Built {
    job: Job,
    base_rev: String,
    conf: Option<String>,
    keys: Option<(String, String)>,
    db_pass: Option<String>,
    db_secret: u8,
}

fn sched_from(job: &Job) -> (Sched, String, String, String, u32) {
    // (kind, HH:MM, minute, day of month, weekday)
    let f: Vec<&str> = job.schedule.cron.split_whitespace().collect();
    let num = |s: &str| s.parse::<u32>().ok();
    let mut out = (Sched::Custom, "03:00".to_owned(), "0".to_owned(), "1".to_owned(), 0u32);
    if f.len() == 5 {
        let hm = match (num(f[0]), num(f[1])) {
            (Some(m), Some(h)) if m < 60 && h < 24 => Some(format!("{h:02}:{m:02}")),
            _ => None,
        };
        match (f[2], f[3], f[4]) {
            ("*", "*", "*") if f[1] == "*" && num(f[0]).is_some() => out = (Sched::Hourly, out.1, f[0].into(), out.3, 0),
            ("*", "*", "*") if hm.is_some() => out = (Sched::Daily, hm.unwrap(), out.2, out.3, 0),
            ("*", "*", w) if hm.is_some() && num(w).is_some_and(|w| w <= 7) => out = (Sched::Weekly, hm.unwrap(), out.2, out.3, num(w).unwrap() % 7),
            (d, "*", "*") if hm.is_some() && num(d).is_some_and(|d| (1..=31).contains(&d)) => out = (Sched::Monthly, hm.unwrap(), out.2, d.into(), 0),
            _ => {}
        }
    }
    if !job.enabled {
        out.0 = Sched::Manual;
    }
    out
}

impl JobEditor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(ctx: Ctx, parent: WeakEntity<BackupView>, editing: Option<Job>, read: &Read, tz: String, now: i64, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let j = editing.clone().unwrap_or_default();
        let stored = editing.as_ref().and_then(|j| load_secrets(&j.id));
        let s = &j.source;
        let (sched, hm, minute, dom, weekday) = if editing.is_some() { sched_from(&j) } else { (Sched::Daily, "03:00".into(), "0".into(), "1".into(), 0) };
        let prov = if editing.is_some() { provider(&j.destination.provider).key } else { "aws" };
        let mk = |window: &mut Window, cx: &mut Context<Self>, ph: &str, v: &str| ui::input(window, cx, ph, v);
        let name = mk(window, cx, "my-backup-job", &j.name);
        let path = mk(window, cx, "/var/www/site", if s.kind == "files" { s.path.as_deref().unwrap_or("") } else { "" });
        let db_name = mk(window, cx, "app_production", s.database.as_deref().unwrap_or(""));
        let db_host = mk(window, cx, "localhost (empty: local socket)", s.host.as_deref().unwrap_or(""));
        let db_port = mk(window, cx, "default", s.port.as_deref().unwrap_or(""));
        let db_user = mk(window, cx, "postgres", s.user.as_deref().unwrap_or(""));
        let db_pass = ui::masked_input(window, cx, if stored.as_ref().is_some_and(|s| !s.db_password.is_empty()) { "Stored in Keychain (leave empty to keep)" } else { "Empty: peer auth or ~/.pgpass / ~/.my.cnf" });
        let db_file = mk(window, cx, "/var/lib/app/data.sqlite", if s.engine.as_deref() == Some("sqlite") { s.path.as_deref().unwrap_or("") } else { "" });
        let bucket = mk(window, cx, "my-backups", &j.destination.bucket);
        let folder = mk(window, cx, "backups (optional)", &j.destination.path);
        let region = mk(window, cx, provider(prov).default_region, j.destination.region.as_deref().unwrap_or(""));
        let endpoint = mk(window, cx, provider(prov).endpoint_hint, j.destination.endpoint.as_deref().unwrap_or(""));
        let access = mk(window, cx, "AKIA…", stored.as_ref().map(|s| s.access_key_id.as_str()).unwrap_or(""));
        let secret = ui::masked_input(window, cx, if stored.is_some() { "Stored in Keychain (leave empty to keep)" } else if editing.is_some() { "Leave empty to keep the keys on the server" } else { "Secret access key" });
        let time = mk(window, cx, "03:00", &hm);
        let minute = mk(window, cx, "0", &minute);
        let dom = mk(window, cx, "1", &dom);
        let custom = mk(window, cx, "0 3 * * *", if editing.is_some() { &j.schedule.cron } else { "0 3 * * *" });
        let keep = mk(window, cx, "7", &if editing.is_some() { j.keep_last.to_string() } else { "7".into() });
        let mut subs = vec![];
        for e in [&time, &minute, &dom, &custom, &name] {
            subs.push(cx.subscribe(e, |_: &mut Self, _, _: &InputEvent, cx| cx.notify()));
        }
        let names = read.rows.iter().filter(|r| Some(&r.job.id) != editing.as_ref().map(|e| &e.id)).map(|r| r.job.name.to_lowercase()).collect();
        let engine = match s.engine.as_deref() {
            Some("mysql") => "mysql",
            Some("sqlite") => "sqlite",
            _ => "postgres",
        };
        name.update(cx, |s, cx| s.focus(window, cx));
        JobEditor {
            has_conf: editing.as_ref().is_some_and(|j| read.confs.contains(&j.destination.id)),
            src_db: s.kind == "db",
            ctx,
            parent,
            names,
            tz,
            now,
            cron_state: read.cron_state.clone(),
            rclone_ok: read.rclone.ok(),
            stored,
            engine,
            editing,
            name,
            path,
            db_name,
            db_host,
            db_port,
            db_user,
            db_pass,
            db_file,
            provider: prov,
            bucket,
            folder,
            region,
            endpoint,
            access,
            secret,
            sched,
            weekday,
            time,
            minute,
            dom,
            custom,
            keep,
            errors: HashMap::new(),
            phase: Phase::Idle,
            test: None,
            failure: None,
            _subs: subs,
        }
    }

    fn val(&self, e: &Entity<InputState>, cx: &App) -> String {
        ui::value(e, cx).trim().to_owned()
    }

    /// The schedule as (preset, cron, enabled).
    fn schedule(&self, cx: &App) -> Result<(String, String, bool), String> {
        let hm = || -> Result<(u32, u32), String> {
            let t = self.val(&self.time, cx);
            let (h, m) = t.split_once(':').ok_or("Use HH:MM, for example 03:00.")?;
            let (h, m) = (h.trim().parse::<u32>().map_err(|_| "Use HH:MM, for example 03:00.")?, m.trim().parse::<u32>().map_err(|_| "Use HH:MM, for example 03:00.")?);
            if h > 23 || m > 59 {
                return Err("Use HH:MM, for example 03:00.".into());
            }
            Ok((h, m))
        };
        match self.sched {
            Sched::Manual => Ok(("day".into(), "0 3 * * *".into(), false)),
            Sched::Hourly => {
                let m = self.val(&self.minute, cx).parse::<u32>().ok().filter(|m| *m < 60).ok_or("Use a minute from 0 to 59.")?;
                Ok(("hour".into(), format!("{m} * * * *"), true))
            }
            Sched::Daily => hm().map(|(h, m)| ("day".into(), format!("{m} {h} * * *"), true)),
            Sched::Weekly => hm().map(|(h, m)| ("week".into(), format!("{m} {h} * * {}", self.weekday), true)),
            Sched::Monthly => {
                let (h, m) = hm()?;
                let d = self.val(&self.dom, cx).parse::<u32>().ok().filter(|d| (1..=31).contains(d)).ok_or("Use a day from 1 to 31.")?;
                Ok(("month".into(), format!("{m} {h} {d} * *"), true))
            }
            Sched::Custom => {
                let c = self.val(&self.custom, cx).split_whitespace().collect::<Vec<_>>().join(" ");
                parse_cron(&c)?;
                Ok(("custom".into(), c, true))
            }
        }
    }

    fn build(&mut self, cx: &App) -> Option<Built> {
        self.errors.clear();
        let v = |e: &Entity<InputState>| ui::value(e, cx).trim().to_owned();
        let mut errors: HashMap<&'static str, String> = HashMap::new();
        let name = v(&self.name);
        if name.is_empty() {
            errors.insert("name", "Enter a job name.".into());
        } else if name.chars().count() > 80 || name.chars().any(|c| c.is_control()) {
            errors.insert("name", "Use 1 to 80 characters.".into());
        } else if self.names.contains(&name.to_lowercase()) {
            errors.insert("name", "Another job has this name.".into());
        }
        // Source
        let source = if !self.src_db {
            let p = normalize_path(&v(&self.path));
            if let Some(e) = check_source_path(&p) {
                errors.insert("path", e);
            }
            Source { kind: "files".into(), name: None, path: Some(p), ..Default::default() }
        } else if self.engine == "sqlite" {
            let p = normalize_path(&v(&self.db_file));
            if !p.starts_with('/') || p.chars().any(|c| c.is_control()) || p.contains('\'') {
                errors.insert("db_file", "Use the absolute path of the database file.".into());
            }
            Source { kind: "db".into(), name: None, path: Some(p), engine: Some("sqlite".into()), ..Default::default() }
        } else {
            let (db, host, port, user) = (v(&self.db_name), v(&self.db_host), v(&self.db_port), v(&self.db_user));
            if let Some(e) = check_db_ident(&db, "database name", true) {
                errors.insert("db_name", e);
            }
            if let Some(e) = check_db_ident(&host, "host", false) {
                errors.insert("db_host", e);
            }
            if !port.is_empty() && port.parse::<u16>().is_err() {
                errors.insert("db_port", "Use a port number.".into());
            }
            if let Some(e) = check_db_ident(&user, "user", false) {
                errors.insert("db_user", e);
            }
            let opt = |s: String| (!s.is_empty()).then_some(s);
            Source { kind: "db".into(), name: None, path: None, engine: Some(self.engine.into()), database: Some(db), host: opt(host), port: opt(port), user: opt(user) }
        };
        // Destination
        let p = provider(self.provider);
        let (bucket, folder, region, endpoint) = (v(&self.bucket), v(&self.folder).trim_matches('/').to_owned(), v(&self.region), normalize_endpoint(&v(&self.endpoint)));
        if let Some(e) = check_bucket(&bucket) {
            errors.insert("bucket", e.into());
        }
        if let Some(e) = check_folder(&folder) {
            errors.insert("folder", e.into());
        }
        if let Some(e) = check_region(&region) {
            errors.insert("region", e.into());
        }
        if let Some(e) = check_endpoint(p, &endpoint) {
            errors.insert("endpoint", e.into());
        }
        let (access, secret) = (v(&self.access), ui::value(&self.secret, cx));
        // Schedule + retention
        let sched = self.schedule(cx);
        if let Err(e) = &sched {
            errors.insert("schedule", e.clone());
        }
        let keep = v(&self.keep).parse::<u32>().ok().filter(|k| (1..=1000).contains(k));
        if keep.is_none() {
            errors.insert("keep", "Use a whole number from 1 to 1000.".into());
        }
        let editing = self.editing.clone();
        let id = editing.as_ref().map(|j| j.id.clone()).unwrap_or_else(|| hex(16));
        let region_v = if region.is_empty() { p.default_region.to_owned() } else { region };
        let mut dest = Dest {
            id: editing.as_ref().map(|j| j.destination.id.clone()).filter(|d| !d.is_empty()).unwrap_or_else(|| id.clone()),
            name: bucket.clone(),
            kind: "s3".into(),
            provider: p.key.into(),
            bucket,
            path: folder,
            region: Some(region_v),
            endpoint: (!endpoint.is_empty()).then_some(endpoint),
            can_delete: editing.as_ref().is_none_or(|j| j.destination.can_delete),
            iam: false,
            bwlimit: None,
        };
        let dest_changed = editing.as_ref().is_none_or(|j| {
            let o = &j.destination;
            (o.provider.as_str(), o.bucket.as_str(), o.path.as_str(), o.region.as_deref(), o.endpoint.as_deref()) != (dest.provider.as_str(), dest.bucket.as_str(), dest.path.as_str(), dest.region.as_deref(), dest.endpoint.as_deref())
        });
        let typed = !secret.is_empty();
        let keys: Option<(String, String)> = if typed {
            if let Some(e) = check_key(&access) {
                errors.insert("access", e.into());
            }
            if secret.chars().any(|c| c.is_control()) {
                errors.insert("secret", "The key has control characters.".into());
            }
            Some((access.clone(), secret.clone()))
        } else {
            self.stored.as_ref().filter(|s| !s.secret_access_key.is_empty() && (s.access_key_id == access || access.is_empty())).map(|s| (s.access_key_id.clone(), s.secret_access_key.clone()))
        };
        let access_changed = self.stored.as_ref().is_some_and(|s| !access.is_empty() && s.access_key_id != access) && !typed;
        if access_changed {
            errors.insert("secret", "Enter the secret for this access key.".into());
        }
        let need_conf = editing.is_none() || dest_changed || typed || !self.has_conf;
        if need_conf && keys.is_none() && !errors.contains_key("secret") {
            if access.is_empty() {
                errors.insert("access", "Enter the access key ID.".into());
            }
            errors.insert("secret", if editing.is_some() && !self.has_conf { "The server lost the keys. Enter them again.".into() } else { "Enter the secret access key.".into() });
        }
        if !errors.is_empty() {
            self.errors = errors;
            return None;
        }
        let (preset, cron, enabled) = sched.ok()?;
        let tzz = tz_of(&self.tz);
        let late = parse_cron(&cron).ok().and_then(|c| c.late_after(self.now, &tzz));
        if !need_conf {
            // keep can_delete from the job
        } else {
            dest.can_delete = true;
        }
        let mut job = editing.clone().unwrap_or_default();
        let is_new = editing.is_none();
        job.schema = 1;
        job.id = id.clone();
        job.rev = hex(8);
        job.kind = if self.src_db { "db".into() } else { "files".into() };
        job.run_as = "login".into();
        job.name = name.clone();
        job.source = source;
        if is_new || job.archive_base.is_empty() {
            let fallback = if self.src_db { "db" } else { "files" };
            job.archive_base = slug(&name, fallback);
            job.folder = format!("{}/{}-{}", if self.src_db { "_db" } else { "_files" }, job.archive_base, &id[..8]);
        }
        if !job.has_server_folder() {
            job.server_folder = sh::SF_PLACEHOLDER.into();
        }
        job.destination = dest;
        job.schedule = Schedule { preset, cron };
        job.late_after = if enabled { late } else { None };
        job.prefix = String::new();
        job.keep_last = keep?;
        job.enabled = enabled;
        job.timeout_sec = 43200;
        job.surface = "backup_tab".into();
        if job.created_at.is_empty() {
            job.created_at = now_iso();
        }
        job.updated_at = now_iso();
        job.app_version = env!("CARGO_PKG_VERSION").into();
        let conf = if need_conf { keys.as_ref().map(|(a, s)| rclone_conf(&hex(8), &job.destination, a, s)) } else { None };
        let db_typed = ui::value(&self.db_pass, cx);
        let (db_pass, db_secret) = if !self.src_db || self.engine == "sqlite" {
            (None, if editing.as_ref().is_some_and(|e| e.is_db()) { 2 } else { 0 })
        } else if !db_typed.is_empty() {
            (Some(db_typed), 1)
        } else if is_new {
            (None, 0)
        } else {
            (None, 0)
        };
        Some(Built { job, base_rev: editing.map(|e| e.rev).unwrap_or_default(), conf, keys, db_pass, db_secret })
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if self.phase != Phase::Idle {
            return;
        }
        self.failure = None;
        let Some(b) = self.build(cx) else {
            cx.notify();
            return;
        };
        if let Some(conf) = b.conf.clone() {
            self.phase = Phase::Testing;
            self.test = None;
            cx.notify();
            let s = self.ctx.session.clone();
            let script = sh::test_script(&rdir(&b.job.destination.bucket, &b.job.destination.path, "", ""));
            crate::remote::run(cx, move || sh::run(&s, &script, &[("S1", &conf)], Duration::from_secs(45)), move |d: &mut Self, out, cx| {
                let res = parse_test(&out);
                d.test = Some(res.clone());
                match res {
                    Ok(can_delete) => {
                        let mut b = b;
                        b.job.destination.can_delete = can_delete;
                        d.save(b, cx);
                    }
                    Err(_) => d.phase = Phase::Idle,
                }
            })
            .detach();
        } else {
            self.save(b, cx);
        }
    }

    fn test_only(&mut self, cx: &mut Context<Self>) {
        if self.phase != Phase::Idle {
            return;
        }
        let Some(b) = self.build(cx) else {
            cx.notify();
            return;
        };
        let conf = match (&b.conf, &b.keys) {
            (Some(c), _) => c.clone(),
            (None, Some((a, s))) => rclone_conf(&hex(8), &b.job.destination, a, s),
            (None, None) => {
                self.test = Some(Err("Enter the access key and secret to test (the keys on the server are not on this Mac).".into()));
                cx.notify();
                return;
            }
        };
        self.phase = Phase::Testing;
        self.test = None;
        cx.notify();
        let s = self.ctx.session.clone();
        let script = sh::test_script(&rdir(&b.job.destination.bucket, &b.job.destination.path, "", ""));
        crate::remote::run(cx, move || sh::run(&s, &script, &[("S1", &conf)], Duration::from_secs(45)), |d: &mut Self, out, _| {
            d.phase = Phase::Idle;
            d.test = Some(parse_test(&out));
        })
        .detach();
    }

    fn save(&mut self, b: Built, cx: &mut Context<Self>) {
        self.phase = Phase::Saving;
        cx.notify();
        let job_json = serde_json::to_string(&b.job).unwrap_or_default() + "\n";
        let run_sh = sh::run_sh(&b.job.run_vars());
        let sf = if b.job.has_server_folder() { b.job.server_folder.clone() } else { String::new() };
        let script = sh::save_script(&sh::SaveArgs {
            id: &b.job.id,
            rev: &b.job.rev,
            base_rev: &b.base_rev,
            cron: &b.job.schedule.cron,
            enabled: b.job.enabled,
            dest_id: &b.job.destination.id,
            server_folder: &sf,
            with_conf: b.conf.is_some(),
            db_secret: b.db_secret,
            job_json: &job_json,
            run_sh: &run_sh,
        });
        let s = self.ctx.session.clone();
        let (conf, dbp) = (b.conf.clone().unwrap_or_default(), b.db_pass.clone().unwrap_or_default());
        let (with_conf, with_db) = (b.conf.is_some(), b.db_secret == 1);
        crate::remote::run(
            cx,
            move || {
                let mut secrets: Vec<(&str, &str)> = vec![];
                if with_conf {
                    secrets.push(("S1", &conf));
                }
                if with_db {
                    secrets.push(("S2", &dbp));
                }
                sh::run(&s, &script, &secrets, Duration::from_secs(90))
            },
            move |d: &mut Self, out, cx| {
                d.phase = Phase::Idle;
                match save_result(&out) {
                    Ok(line) => {
                        let mut sec = d.stored.clone().unwrap_or_default();
                        if let Some((a, s)) = &b.keys {
                            sec.access_key_id = a.clone();
                            sec.secret_access_key = s.clone();
                        }
                        if let Some(p) = &b.db_pass {
                            sec.db_password = p.clone();
                        }
                        if b.db_secret == 2 {
                            sec.db_password.clear();
                        }
                        if let Err(e) = store_secrets(&b.job.id, &sec) {
                            overlay::toast(cx, Tone::Warn, format!("Saved, but the Keychain refused the keys: {e}"));
                        }
                        let cron = kv(&line, "cron").unwrap_or("");
                        let new = d.editing.is_none();
                        overlay::ok(cx, if new { format!("Backup job “{}” created.", b.job.name) } else { format!("Backup job “{}” updated.", b.job.name) });
                        if cron == "missing" && b.job.enabled {
                            overlay::toast(cx, Tone::Warn, "Cron is not on this server, so the job is saved but not scheduled.");
                        }
                        let id = b.job.id.clone();
                        let _ = d.parent.update(cx, |v, cx| v.after_save(&id, cx));
                        overlay::close_modal(cx);
                    }
                    Err(e) => d.failure = Some(format!("The job was not saved. {e}")),
                }
            },
        )
        .detach();
    }

    fn set_provider(&mut self, key: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        let old = provider(self.provider);
        self.provider = key;
        let p = provider(key);
        let r = ui::value(&self.region, cx);
        if r.trim().is_empty() || r.trim() == old.default_region {
            self.region.update(cx, |s, cx| s.set_value(p.default_region, window, cx));
        }
        self.endpoint.update(cx, |s, cx| s.set_placeholder(p.endpoint_hint, window, cx));
        self.region.update(cx, |s, cx| s.set_placeholder(p.default_region, window, cx));
        cx.notify();
    }
}

fn parse_test(out: &anyhow::Result<crate::ssh::Output>) -> Result<bool, String> {
    match out {
        Ok(o) => match bk_line(&o.stdout, "BK=test ") {
            Some(l) if kv(l, "ok") == Some("1") => Ok(kv(l, "canDelete") == Some("1")),
            Some(l) => {
                let kind = kv(l, "kind").unwrap_or("other");
                let text = match kind {
                    "destination_auth" => "The keys are not correct.".to_owned(),
                    "bucket_missing" => "The bucket does not exist.".into(),
                    "no_write" => "The keys cannot write files to the bucket.".into(),
                    "endpoint_unreachable" => "The server cannot connect to the endpoint.".into(),
                    "timeout" => "The test did not end in 20 seconds.".into(),
                    "rclone_missing" if kv(l, "reason") == Some("old_version") => format!("rclone on this server is older than {}.", sh::RCLONE_MIN),
                    "rclone_missing" => "rclone is not on this server. Install it first.".into(),
                    _ => "Could not reach the destination.".into(),
                };
                let detail = tail_lines(&o.stderr, 2);
                Err(if detail.is_empty() { text } else { format!("{text}\n{detail}") })
            }
            None => Err(if o.stderr.trim().is_empty() { "The test gave no answer.".into() } else { tail_lines(&o.stderr, 3) }),
        },
        Err(e) => Err(format!("{e:#}")),
    }
}

impl Render for JobEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let e = |k: &str| self.errors.get(k);
        let editing = self.editing.is_some();
        let weak = cx.entity().downgrade();

        // ---- Source ----
        let w1 = weak.clone();
        let src_kind = chips(&t, "srckind", &[(false, "Folder"), (true, "Database dump")], &self.src_db, !editing, move |v, _, cx| {
            let _ = w1.update(cx, |d, cx| {
                d.src_db = v;
                cx.notify();
            });
        });
        let mut source = v_flex().gap(px(10.)).child(h_flex().gap(px(12.)).child(input_field(&t, "Job name", true, "f-name", &self.name, false, e("name"), None))).child(
            v_flex().gap(px(6.)).child(div().text_size(px(12.)).font_weight(FontWeight::MEDIUM).child("Source")).child(src_kind).when(editing, |d| d.child(div().text_size(px(11.)).text_color(t.dim).child("The source type is fixed once a job exists."))),
        );
        if !self.src_db {
            source = source.child(input_field(&t, "Folder on the server", true, "f-path", &self.path, true, e("path"), Some("The folder is archived as one tar.gz. The login user must be able to read it.")));
        } else {
            let w2 = weak.clone();
            source = source.child(chips(&t, "engine", &[("postgres", "PostgreSQL"), ("mysql", "MySQL / MariaDB"), ("sqlite", "SQLite")], &self.engine, true, move |v, _, cx| {
                let _ = w2.update(cx, |d, cx| {
                    d.engine = v;
                    cx.notify();
                });
            }));
            if self.engine == "sqlite" {
                source = source.child(input_field(&t, "Database file", true, "f-dbfile", &self.db_file, true, e("db_file"), Some("Copied with sqlite3 .backup (a consistent copy) when sqlite3 is installed.")));
            } else {
                source = source
                    .child(h_flex().gap(px(12.)).child(input_field(&t, "Database name", true, "f-dbname", &self.db_name, true, e("db_name"), None)).child(input_field(&t, "User", false, "f-dbuser", &self.db_user, true, e("db_user"), None)))
                    .child(h_flex().gap(px(12.)).child(input_field(&t, "Host", false, "f-dbhost", &self.db_host, true, e("db_host"), None)).child(input_field(&t, "Port", false, "f-dbport", &self.db_port, true, e("db_port"), None)))
                    .child(input_field(&t, "Password", false, "f-dbpass", &self.db_pass, false, e("db_pass"), Some("Kept in your Keychain, and on the server only in a 0600 file next to the job.")))
                    .child(ui::notice(
                        &t,
                        Tone::Muted,
                        "database",
                        if self.engine == "postgres" { "Runs pg_dump as the login user from cron. A plain-SQL dump lands in a temp folder, is archived and uploaded, then deleted." } else { "Runs mysqldump (or mariadb-dump) with --single-transaction as the login user from cron. The dump is archived, uploaded, then deleted." },
                        None,
                    ));
            }
        }

        // ---- Destination ----
        let w3 = weak.clone();
        let prov_opts: Vec<(&'static str, &str)> = PROVIDERS.iter().map(|p| (p.key, p.label)).collect();
        let prov = chips(&t, "prov", &prov_opts, &self.provider, true, move |v, window, cx| {
            let _ = w3.update(cx, |d, cx| d.set_provider(v, window, cx));
        });
        let p = provider(self.provider);
        let test_line: AnyElement = match (&self.test, self.phase) {
            (_, Phase::Testing) => h_flex().gap(px(6.)).items_center().child(ui::spinner("t-spin", 12., t.muted)).child(div().text_size(px(12.)).text_color(t.muted).child("Testing the destination from the server…")).into_any_element(),
            (Some(Ok(true)), _) => h_flex().gap(px(6.)).items_center().child(ui::icon("circle-check", 13., t.success)).child(div().text_size(px(12.)).text_color(t.success).child("Connection OK. The keys can write and delete.")).into_any_element(),
            (Some(Ok(false)), _) => h_flex().gap(px(6.)).items_center().child(ui::icon("triangle-alert", 13., t.warn)).child(div().text_size(px(12.)).text_color(t.warn).child("Connection OK, but the keys cannot delete files. Old backups will stay.")).into_any_element(),
            (Some(Err(m)), _) => h_flex().gap(px(6.)).items_start().child(ui::icon("circle-x", 13., t.danger)).child(div().text_size(px(12.)).text_color(t.danger).child(m.clone())).into_any_element(),
            _ => div().into_any_element(),
        };
        let dest = v_flex()
            .gap(px(10.))
            .child(prov)
            .child(h_flex().gap(px(12.)).child(input_field(&t, "Bucket", true, "f-bucket", &self.bucket, true, e("bucket"), None)).child(input_field(&t, "Folder in the bucket", false, "f-folder", &self.folder, true, e("folder"), None)))
            .child(
                h_flex()
                    .gap(px(12.))
                    .child(input_field(&t, "Region", false, "f-region", &self.region, true, e("region"), None))
                    .child(input_field(&t, "Endpoint", p.template.is_none(), "f-endpoint", &self.endpoint, true, e("endpoint"), Some(if p.template.is_some() { "Optional. Built from the region when empty." } else { "Required for this provider." }))),
            )
            .child(h_flex().gap(px(12.)).child(input_field(&t, "Access key ID", true, "f-access", &self.access, true, e("access"), None)).child(input_field(&t, "Secret access key", true, "f-secret", &self.secret, false, e("secret"), None)))
            .child(
                h_flex()
                    .gap(px(10.))
                    .items_center()
                    .child(ui::button("test-dest", "Test connection").small().icon("plug-zap").loading(self.phase == Phase::Testing).disabled(self.phase != Phase::Idle || !self.rclone_ok).tooltip(if self.rclone_ok { "Lists, writes and deletes a test file from the server" } else { "Install rclone on the server first" }).on_click(cx.listener(|d, _, _, cx| d.test_only(cx))).render(&t))
                    .child(div().flex_1().min_w_0().child(test_line)),
            )
            .child(div().text_size(px(11.)).text_color(t.dim).child("Keys are kept in your Mac's Keychain. On the server they are written only to an rclone config file with mode 0600."));

        // ---- Schedule ----
        let w4 = weak.clone();
        let sched_chips = chips(
            &t,
            "sched",
            &[(Sched::Manual, "Manual"), (Sched::Hourly, "Hourly"), (Sched::Daily, "Daily"), (Sched::Weekly, "Weekly"), (Sched::Monthly, "Monthly"), (Sched::Custom, "Custom cron")],
            &self.sched,
            true,
            move |v, _, cx| {
                let _ = w4.update(cx, |d, cx| {
                    d.sched = v;
                    cx.notify();
                });
            },
        );
        let mut sched = v_flex().gap(px(10.)).child(sched_chips);
        match self.sched {
            Sched::Manual => sched = sched.child(div().text_size(px(12.)).text_color(t.muted).child("No crontab line. The job runs only when you press Run.")),
            Sched::Hourly => sched = sched.child(h_flex().w(px(200.)).child(input_field(&t, "At minute", true, "f-minute", &self.minute, true, None, None))),
            Sched::Daily => sched = sched.child(h_flex().w(px(200.)).child(input_field(&t, "Time (server)", true, "f-time", &self.time, true, None, None))),
            Sched::Weekly => {
                let w5 = weak.clone();
                let days: Vec<(u32, &str)> = (0..7).map(|i| (i, &WEEKDAYS[i as usize][..3])).collect();
                sched = sched.child(h_flex().gap(px(12.)).items_end().child(div().w(px(160.)).child(input_field(&t, "Time (server)", true, "f-time", &self.time, true, None, None))).child(chips(&t, "wd", &days, &self.weekday, true, move |v, _, cx| {
                    let _ = w5.update(cx, |d, cx| {
                        d.weekday = v;
                        cx.notify();
                    });
                })));
            }
            Sched::Monthly => sched = sched.child(h_flex().gap(px(12.)).child(div().w(px(160.)).child(input_field(&t, "Day of month", true, "f-dom", &self.dom, true, None, None))).child(div().w(px(160.)).child(input_field(&t, "Time (server)", true, "f-time", &self.time, true, None, None)))),
            Sched::Custom => {
                sched = sched.child(input_field(&t, "Cron expression", true, "f-cron", &self.custom, true, None, Some("minute hour day-of-month month day-of-week, e.g. 0 2 * * * (daily 02:00), 0 9 * * 1 (Mondays 09:00), 0 0 1 * * (monthly)")));
            }
        }
        let summary: AnyElement = match self.schedule(cx) {
            Err(e) => ui::notice(&t, Tone::Danger, "circle-x", e, None).into_any_element(),
            Ok((_, _, false)) => div().into_any_element(),
            Ok((_, cron, true)) => {
                let tzz = tz_of(&self.tz);
                let next = parse_cron(&cron).ok().and_then(|c| c.next_after(self.now, &tzz));
                let mut notes = vec![];
                if cron == "* * * * *" {
                    notes.push("A backup every minute uses a lot of disk I/O and bandwidth.".to_owned());
                }
                if let Some(d) = cron.split_whitespace().nth(2).and_then(|d| d.parse::<u32>().ok()).filter(|d| *d >= 29) {
                    notes.push(format!("Months with fewer than {d} days have no run."));
                }
                if next.is_none() {
                    notes.push("This schedule never runs.".into());
                }
                let text = format!(
                    "{} · cron {} · next run {}{}",
                    describe_cron(&cron),
                    cron,
                    next.map(|n| format!("{} ({}, server time)", fmt_server_time(n, &tzz), self.tz)).unwrap_or_else(|| "never".into()),
                    if notes.is_empty() { String::new() } else { format!(". {}", notes.join(" ")) }
                );
                ui::notice(&t, if notes.is_empty() { Tone::Success } else { Tone::Warn }, "calendar", text, None).into_any_element()
            }
        };
        sched = sched.child(summary);
        if self.cron_state == "missing" && self.sched != Sched::Manual {
            sched = sched.child(ui::notice(&t, Tone::Warn, "clock", "Cron is not on this server. The job is saved, but it cannot run on a schedule until cron is installed.", None));
        }

        let retention = h_flex()
            .gap(px(10.))
            .items_center()
            .child(div().w(px(90.)).child(ui::mono_field(&t, "f-keep", &self.keep)))
            .child(div().text_size(px(12.5)).text_color(t.muted).child("newest backups kept in the bucket; older ones are deleted after each successful run."))
            .into_any_element();
        let retention = v_flex().gap(px(4.)).child(retention).child(err_text(&t, e("keep")));

        let body = v_flex()
            .gap(px(18.))
            .when(!self.rclone_ok, |d| d.child(ui::notice(&t, Tone::Warn, "package", "rclone is not on this server yet. You can save the job, but runs fail until rclone is installed.", None)))
            .when_some(self.failure.clone(), |d, f| d.child(ui::notice(&t, Tone::Danger, "circle-alert", f, None)))
            .child(section(&t, "Source", source))
            .child(section(&t, "Destination (S3-compatible)", dest))
            .child(section(&t, "Schedule", sched))
            .child(section(&t, "Retention", retention));
        let busy = self.phase != Phase::Idle;
        overlay::frame(
            &t,
            if editing { "Edit backup job" } else { "Create backup job" },
            700.,
            scroll_body("editor-body", 560., body),
            vec![
                ui::button("ed-cancel", "Cancel").disabled(busy).on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element(),
                ui::primary("ed-save", if editing { "Save" } else { "Create" })
                    .loading(busy)
                    .on_click(cx.listener(|d, _, _, cx| d.submit(cx)))
                    .render(&t)
                    .into_any_element(),
            ],
        )
    }
}

// ======================= Live run / restore output =======================

pub struct RunDialog {
    parent: Entity<BackupView>,
    key: String,
    scroll: ScrollHandle,
    last_len: usize,
    _obs: Subscription,
}

impl RunDialog {
    pub fn new(parent: Entity<BackupView>, key: String, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let obs = cx.observe(&parent, |_, _, cx| cx.notify());
        RunDialog { parent, key, scroll: ScrollHandle::new(), last_len: 0, _obs: obs }
    }
}

impl Render for RunDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let (name, kind, state, text, progress, cancelable, cancel_busy, message, started, detail) = {
            let v = self.parent.read(cx);
            let Some(f) = v.follows.get(&self.key) else {
                return overlay::frame(&t, "Run", 520., div().text_size(px(12.5)).text_color(t.muted).child("This run is no longer followed."), vec![ui::button("rd-close", "Close").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element()]);
            };
            (f.name.clone(), f.kind, f.state, f.text(), f.progress(), f.cancelable(), f.cancel_busy, f.message.clone(), f.started, f.detail.clone())
        };
        if text.len() != self.last_len {
            self.last_len = text.len();
            self.scroll.scroll_to_bottom();
        }
        let expected: &[&str] = match kind {
            FKind::Backup => &["precheck", "archive", "verify", "manifest", "prune", "done"],
            FKind::Restore => &["precheck", "download", "checksum", "extract", "done"],
        };
        let seen = &progress.steps;
        let current = seen.last().cloned();
        let failed_step = progress.result.as_ref().filter(|r| r.1 != "success" && r.1 != "partial").map(|r| r.2.clone());
        let steps = h_flex().gap(px(14.)).flex_wrap().children(expected.iter().enumerate().map(|(i, s)| {
            let done = seen.iter().any(|x| x == s) && current.as_deref() != Some(*s) || (state == FState::Done && seen.iter().any(|x| x == s));
            let active = state == FState::Running && current.as_deref() == Some(*s);
            let bad = failed_step.as_deref() == Some(*s) && state != FState::Done;
            let color = if bad {
                t.danger
            } else if done {
                t.success
            } else if active {
                t.accent
            } else {
                t.dim
            };
            let icon: AnyElement = if active {
                ui::spinner(SharedString::from(format!("st-{i}")), 12., t.accent).into_any_element()
            } else {
                ui::icon(if bad { "circle-x" } else if done { "circle-check" } else { "circle" }, 12., color).into_any_element()
            };
            h_flex().gap(px(5.)).items_center().child(icon).child(div().text_size(px(12.)).text_color(if done || active { t.foreground } else { t.dim }).child(step_label(s)))
        }));
        let (tone, icon, banner) = match state {
            FState::Running => {
                let mins = (crate::store::now() - started) / 60;
                (Tone::Accent, "loader-circle", if mins >= 30 { format!("Still running after {mins} minutes. It continues on the server if you close this.") } else { "Runs on the server. You can close this window; Rigs keeps following it.".into() })
            }
            FState::Done => {
                let st = progress.result.as_ref().map(|r| r.1.clone()).unwrap_or_default();
                if st == "partial" {
                    (Tone::Warn, "triangle-alert", "Done with a problem. See the log.".to_owned())
                } else if st == "skipped" {
                    (Tone::Warn, "triangle-alert", "Skipped: another run of this job holds the lock.".to_owned())
                } else if kind == FKind::Restore {
                    (Tone::Success, "circle-check", format!("Restored “{name}” to {detail}."))
                } else {
                    (Tone::Success, "circle-check", "Backup complete.".to_owned())
                }
            }
            FState::Cancelled => (Tone::Muted, "circle-stop", "Cancelled.".to_owned()),
            FState::Lost => (Tone::Warn, "wifi-off", message.unwrap_or_else(|| "Rigs lost track of this run.".into())),
            FState::Failed => {
                let cause = progress.result.as_ref().and_then(|r| r.3.clone()).map(|k| kind_text(&k).to_owned()).or(message).unwrap_or_else(|| "See the log.".into());
                (Tone::Danger, "circle-x", format!("Failed. {cause}"))
            }
        };
        let log = div()
            .id("live-log")
            .track_scroll(&self.scroll)
            .h(px(320.))
            .overflow_y_scroll()
            .p(px(10.))
            .rounded(px(6.))
            .bg(t.rail)
            .border_1()
            .border_color(t.subtle_border)
            .font_family(MONO)
            .text_size(px(11.5))
            .line_height(px(17.))
            .text_color(t.foreground)
            .children(text.lines().filter(|l| !l.starts_with("BKRESULT ")).map(|l| {
                let c = if l.starts_with("==> STEP") { t.accent } else if l.starts_with("Failed:") { t.danger } else { t.foreground };
                div().text_color(c).child(if l.is_empty() { " ".to_owned() } else { l.to_owned() })
            }))
            .when(text.is_empty(), |d| d.child(div().text_color(t.dim).child("Waiting for output…")));
        let body = v_flex().gap(px(12.)).child(ui::notice(&t, tone, icon, banner, None)).child(steps).child(log);
        let key = self.key.clone();
        let parent = self.parent.clone();
        let mut footer = vec![];
        if cancelable {
            footer.push(
                ui::button("rd-cancel", if kind == FKind::Backup { "Cancel backup" } else { "Cancel restore" })
                    .kind(ui::Kind::Danger)
                    .loading(cancel_busy)
                    .on_click(move |_, _, cx| {
                        let key = key.clone();
                        parent.update(cx, |v, cx| v.cancel_follow(key, cx));
                    })
                    .render(&t)
                    .into_any_element(),
            );
        }
        footer.push(ui::primary("rd-close", if state == FState::Running { "Hide" } else { "Close" }).on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element());
        overlay::frame(&t, format!("{} “{}”", if kind == FKind::Backup { "Backup" } else { "Restore" }, name), 720., body, footer)
    }
}

// ======================= Restore =======================

#[derive(Clone)]
struct Pre {
    bytes: f64,
    free: Option<f64>,
    exists: bool,
    sha: String,
}

pub struct RestoreDialog {
    ctx: Ctx,
    parent: WeakEntity<BackupView>,
    job: Job,
    point: RPoint,
    mode: &'static str,
    target: Entity<InputState>,
    confirm: Entity<InputState>,
    checking: bool,
    pre: Option<Result<Pre, String>>,
    launching: bool,
    error: Option<String>,
    _subs: Vec<Subscription>,
}

impl RestoreDialog {
    pub fn new(ctx: Ctx, parent: WeakEntity<BackupView>, job: Job, point: RPoint, home: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let stamp = jiff::Timestamp::from_second(point.time).map(|t| t.strftime("%Y%m%d-%H%M").to_string()).unwrap_or_default();
        let default = if job.is_db() {
            let h = if home.is_empty() { "/tmp".to_owned() } else { home.trim_end_matches('/').to_owned() };
            format!("{h}/rigs-restore/{}-{stamp}", job.archive_base)
        } else {
            format!("{}-restored-{stamp}", job.source.path.clone().unwrap_or_default())
        };
        let target = ui::input(window, cx, "/path/to/new/folder", &default);
        let confirm = ui::input(window, cx, &job.name, "");
        let subs = vec![cx.subscribe(&confirm, |_: &mut Self, _, _: &InputEvent, cx| cx.notify()), cx.subscribe(&target, |d: &mut Self, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                d.error = None;
                cx.notify();
            }
        })];
        let mut d = RestoreDialog { ctx, parent, job, point, mode: "newFolder", target, confirm, checking: false, pre: None, launching: false, error: None, _subs: subs };
        d.precheck(false, cx);
        d
    }

    fn target_path(&self, cx: &App) -> String {
        match self.mode {
            "sourceFolder" => self.job.source.path.clone().unwrap_or_default(),
            _ => normalize_path(&ui::value(&self.target, cx)),
        }
    }

    fn precheck(&mut self, then_launch: bool, cx: &mut Context<Self>) {
        let target = self.target_path(cx);
        let probe = if target.starts_with('/') { target.clone() } else { "/tmp/rigs-restore-check".into() };
        self.checking = true;
        cx.notify();
        let script = sh::precheck_script(&self.job.destination.id, &self.job.rdir(), &self.point.file, &probe, self.mode);
        let s = self.ctx.session.clone();
        crate::remote::run(cx, move || sh::run(&s, &script, &[], Duration::from_secs(90)), move |d: &mut Self, out, cx| {
            d.checking = false;
            let res = match out {
                Ok(o) => match bk_line(&o.stdout, "BK=precheck ") {
                    Some(l) if kv(l, "ok") == Some("1") => {
                        let man: serde_json::Value = bk_line(&o.stdout, "BK=manifest data=").map(|m| serde_json::from_str(b64d(m.trim_start_matches("BK=manifest data=")).trim()).unwrap_or_default()).unwrap_or_default();
                        let sha = man["sha256"].as_str().unwrap_or("").to_owned();
                        let bytes = man["bytes"].as_f64().or_else(|| kv(l, "bytes").and_then(|b| b.parse().ok())).unwrap_or(0.);
                        let free = kv(l, "free").and_then(|f| f.parse::<f64>().ok()).filter(|f| *f >= 0.).map(|f| f * 1024.);
                        if sha.len() != 64 { Err(kind_text("manifest_missing").to_owned()) } else { Ok(Pre { bytes, free, exists: kv(l, "targetExists") == Some("1"), sha }) }
                    }
                    Some(l) => Err(kind_text(kv(l, "reason").unwrap_or("other")).to_owned()),
                    None => Err(if o.stderr.trim().is_empty() { "Rigs could not read the backup.".into() } else { tail_lines(&o.stderr, 3) }),
                },
                Err(e) => Err(format!("{e:#}")),
            };
            d.pre = Some(res);
            if then_launch {
                d.launch(cx);
            }
        })
        .detach();
    }

    fn refusal(&self, cx: &App) -> Option<String> {
        let target = self.target_path(cx);
        if !target.starts_with('/') || target.chars().any(|c| c.is_control()) || target.split('/').any(|s| s == "..") {
            return Some("Use an absolute path.".into());
        }
        if refused(&target, self.mode == "sourceFolder") {
            return Some(format!("Rigs cannot restore to {target}."));
        }
        match &self.pre {
            Some(Ok(p)) => {
                if self.mode == "newFolder" && p.exists {
                    return Some("A folder with this name exists. Pick a new folder.".into());
                }
                let need = p.bytes + 1024. * 1024. * 1024.;
                if p.free.is_some_and(|f| f < need) {
                    return Some(format!("There is not enough free disk space. Rigs needs {}. The server has {}.", ui::bytes(need), ui::bytes(p.free.unwrap_or(0.))));
                }
                None
            }
            Some(Err(e)) => Some(e.clone()),
            None => None,
        }
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        if self.checking || self.launching {
            return;
        }
        if self.mode == "sourceFolder" && ui::value(&self.confirm, cx).trim().to_lowercase() != self.job.name.trim().to_lowercase() {
            self.error = Some(format!("Type {} to restore over the source folder.", self.job.name));
            cx.notify();
            return;
        }
        self.launching = true;
        self.precheck(true, cx);
    }

    fn launch(&mut self, cx: &mut Context<Self>) {
        if let Some(r) = self.refusal(cx) {
            self.launching = false;
            self.error = Some(r);
            cx.notify();
            return;
        }
        let Some(Ok(pre)) = self.pre.clone() else {
            self.launching = false;
            return;
        };
        let target = self.target_path(cx);
        let body = sh::restore_body(self.mode, &target, &self.point.file, &pre.sha, &self.job.destination.id, &self.job.rdir(), &format!("rs-{}", self.job.id));
        let job = self.job.clone();
        let _ = self.parent.update(cx, |v, cx| v.launch_restore(job, body, target, cx));
        overlay::close_modal(cx);
    }
}

impl Render for RestoreDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let weak = cx.entity().downgrade();
        let tzz = self.parent.upgrade().map(|p| tz_of(&p.read(cx).tz())).unwrap_or(jiff::tz::TimeZone::UTC);
        let mut modes: Vec<(&'static str, &str)> = vec![("newFolder", "Restore to a new folder")];
        if !self.job.is_db() {
            modes.push(("sourceFolder", "Restore over the source folder"));
        }
        let mode_chips = chips(&t, "rmode", &modes, &self.mode, !self.launching, move |v, _, cx| {
            let _ = weak.update(cx, |d, cx| {
                d.mode = v;
                d.error = None;
                d.pre = None;
                d.precheck(false, cx);
            });
        });
        let mut body = v_flex()
            .gap(px(12.))
            .child(div().text_size(px(12.5)).text_color(t.muted).child(format!("Backup of {} · {} · {}", fmt_server_time(self.point.time, &tzz), ui::bytes(self.point.size), self.job.source_label())))
            .child(mode_chips);
        if self.mode == "newFolder" {
            body = body.child(input_field(&t, "New folder", true, "r-target", &self.target, true, None, Some("Must not exist yet. Rigs creates it and extracts the backup into it.")));
            if self.job.is_db() {
                body = body.child(ui::notice(&t, Tone::Muted, "database", "This puts the dump file in the folder. Rigs does not import it: load it with psql, mysql or sqlite3 when you are ready.", None));
            }
        } else {
            body = body
                .child(ui::notice(&t, Tone::Warn, "triangle-alert", format!("Rigs replaces the files in {} that have the same name as in the backup. Other files stay. This cannot be undone.", self.job.source.path.clone().unwrap_or_default()), None))
                .child(input_field(&t, &format!("Type {} to restore", self.job.name), true, "r-confirm", &self.confirm, false, None, None));
        }
        let status: AnyElement = if self.checking {
            h_flex().gap(px(6.)).items_center().child(ui::spinner("pc-spin", 12., t.muted)).child(div().text_size(px(12.)).text_color(t.muted).child("Rigs reads the backup…")).into_any_element()
        } else if let Some(Ok(p)) = &self.pre {
            div().text_size(px(12.)).text_color(t.muted).child(format!("Manifest OK · {} to download · {} free on the server · SHA-256 checked before extracting", ui::bytes(p.bytes), p.free.map(ui::bytes).unwrap_or_else(|| "unknown".into()))).into_any_element()
        } else {
            div().into_any_element()
        };
        body = body.child(status);
        if let Some(e) = self.error.clone().or_else(|| match &self.pre {
            Some(Err(e)) => Some(e.clone()),
            _ => None,
        }) {
            body = body.child(ui::notice(&t, Tone::Danger, "circle-alert", e, None));
        }
        let danger = self.mode == "sourceFolder";
        overlay::frame(
            &t,
            format!("Restore “{}”", self.job.name),
            560.,
            body,
            vec![
                ui::button("r-cancel", "Cancel").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element(),
                ui::button("r-go", "Restore")
                    .kind(if danger { ui::Kind::Confirm } else { ui::Kind::Primary })
                    .icon("archive-restore")
                    .loading(self.launching)
                    .disabled(self.checking)
                    .on_click(cx.listener(|d, _, _, cx| d.start(cx)))
                    .render(&t)
                    .into_any_element(),
            ],
        )
    }
}

// ======================= Delete job =======================

pub struct DeleteDialog {
    ctx: Ctx,
    parent: WeakEntity<BackupView>,
    job: Job,
    points: Option<usize>,
    also: bool,
    confirm: Entity<InputState>,
    working: bool,
    error: Option<String>,
    _sub: Subscription,
}

impl DeleteDialog {
    pub fn new(ctx: Ctx, parent: WeakEntity<BackupView>, job: Job, points: Option<usize>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let confirm = ui::input(window, cx, &job.name, "");
        let sub = cx.subscribe(&confirm, |_: &mut Self, _, _: &InputEvent, cx| cx.notify());
        if points.is_none() {
            let script = sh::points_script(&job.id, &job.destination.id, &job.rdir());
            let s = ctx.session.clone();
            let j = job.clone();
            crate::remote::run(cx, move || sh::run(&s, &script, &[], Duration::from_secs(60)), move |d: &mut Self, out, _| {
                d.points = out.ok().and_then(|o| parse_points(&o.stdout, &j).ok()).map(|p| p.iter().filter(|p| p.has_manifest).count());
            })
            .detach();
        }
        DeleteDialog { ctx, parent, job, points, also: false, confirm, working: false, error: None, _sub: sub }
    }

    fn delete(&mut self, cx: &mut Context<Self>) {
        if self.working {
            return;
        }
        if self.also && ui::value(&self.confirm, cx).trim().to_lowercase() != self.job.name.trim().to_lowercase() {
            self.error = Some(format!("Type {} to delete the backups too.", self.job.name));
            cx.notify();
            return;
        }
        self.working = true;
        self.error = None;
        cx.notify();
        let j = &self.job;
        let script = sh::delete_script(&j.id, self.also, &j.destination.id, &j.rdir(), &j.archive_base);
        let s = self.ctx.session.clone();
        let (id, name) = (j.id.clone(), j.name.clone());
        crate::remote::run(cx, move || sh::run(&s, &script, &[], Duration::from_secs(600)), move |d: &mut Self, out, cx| {
            d.working = false;
            match save_result(&out) {
                Ok(line) => {
                    let failed: i64 = kv(&line, "failed").and_then(|v| v.parse().ok()).unwrap_or(0);
                    let deleted: i64 = kv(&line, "deleted").and_then(|v| v.parse().ok()).unwrap_or(0);
                    overlay::ok(cx, if d.also { format!("Deleted “{name}” and {deleted} backups.") } else { format!("Deleted “{name}”. Its backups stay in the bucket.") });
                    if failed > 0 {
                        overlay::toast(cx, Tone::Warn, format!("{failed} backups were not deleted."));
                    } else if failed < 0 {
                        overlay::toast(cx, Tone::Warn, "The backups in the bucket were not deleted: the keys or rclone are missing on the server.");
                    }
                    let _ = d.parent.update(cx, |v, cx| v.after_delete(&id, cx));
                    overlay::close_modal(cx);
                }
                Err(e) if e == kind_text("busy") => d.error = Some(format!("A backup or a restore of {name} runs now. Try again when it ends.")),
                Err(e) => d.error = Some(e),
            }
        })
        .detach();
    }
}

impl Render for DeleteDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let can = self.job.destination.can_delete;
        let n = self.points.map(|n| n.to_string()).unwrap_or_else(|| "…".into());
        let body = v_flex()
            .gap(px(12.))
            .child(div().text_size(px(12.5)).line_height(px(18.)).text_color(t.muted).child("Removes the job's crontab line, its scripts, run history and the keys on the server. The keys in your Keychain are removed too."))
            .child(ui::code(&t, format!("{} → s3://{}", self.job.source_label(), self.job.rdir())))
            .child(
                h_flex()
                    .id("del-also")
                    .gap(px(8.))
                    .items_center()
                    .when(can, |d| {
                        d.cursor_pointer().on_click(cx.listener(|d, _, _, cx| {
                            d.also = !d.also;
                            cx.notify();
                        }))
                    })
                    .when(!can, |d| d.opacity(0.5))
                    .child(ui::icon(if self.also { "square-check" } else { "square" }, 14., if self.also { t.danger } else { t.dim }))
                    .child(div().text_size(px(12.5)).child(if can { format!("Also delete the {n} backups in {}", self.job.destination.bucket) } else { "The keys cannot delete files, so the backups stay.".into() })),
            )
            .when(self.also, |d| d.child(input_field(&t, &format!("Type {} to delete the backups", self.job.name), true, "del-confirm", &self.confirm, false, None, None)))
            .when_some(self.error.clone(), |d, e| d.child(ui::notice(&t, Tone::Danger, "circle-alert", e, None)));
        overlay::frame(
            &t,
            format!("Delete the backup job “{}”?", self.job.name),
            480.,
            body,
            vec![
                ui::button("del-cancel", "Cancel").disabled(self.working).on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element(),
                ui::button("del-go", "Delete").kind(ui::Kind::Confirm).loading(self.working).on_click(cx.listener(|d, _, _, cx| d.delete(cx))).render(&t).into_any_element(),
            ],
        )
    }
}

// ======================= Install rclone (§3.9.5) =======================

pub struct InstallDialog {
    ctx: Ctx,
    parent: WeakEntity<BackupView>,
    r: Rclone,
    fallback: bool,
    show: bool,
    working: bool,
    error: Option<String>,
}

impl InstallDialog {
    pub fn new(ctx: Ctx, parent: WeakEntity<BackupView>, r: Rclone, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let _ = cx;
        let fallback = r.arch == "other";
        InstallDialog { ctx, parent, r, fallback, show: false, working: false, error: None }
    }

    fn commands(&self) -> String {
        if self.fallback {
            match self.r.pkg.as_deref().and_then(|p| sh::pkg_install_line(p, "rclone")) {
                Some(l) => format!("sudo sh -c '{l}'\nrclone version"),
                None => "Install rclone 1.60 or later from https://rclone.org/install/".into(),
            }
        } else {
            sh::rclone_manual_commands(&self.r.arch)
        }
    }

    fn install(&mut self, cx: &mut Context<Self>) {
        if self.working {
            return;
        }
        let script = if self.fallback {
            match self.r.pkg.as_deref().and_then(sh::rclone_pkg_script) {
                Some(s) => s,
                None => {
                    self.error = Some("This server has no package manager Rigs knows. Run the commands yourself, then press Refresh.".into());
                    self.show = true;
                    cx.notify();
                    return;
                }
            }
        } else {
            sh::rclone_install_script(&self.r.arch)
        };
        self.working = true;
        self.error = None;
        cx.notify();
        let s = self.ctx.session.clone();
        super::sudo_exec(cx, &s, script, |d: &mut Self, out, cx| {
            d.working = false;
            match out {
                Ok(o) => match bk_line(&o.stdout, "BK=rclone ") {
                    Some(l) if kv(l, "ok") == Some("1") => {
                        overlay::ok(cx, format!("rclone {} installed.", kv(l, "version").unwrap_or("")));
                        let _ = d.parent.update(cx, |v, cx| v.refresh(cx));
                        overlay::close_modal(cx);
                    }
                    Some(l) => {
                        let fail = kv(l, "fail").unwrap_or("other");
                        match fail {
                            "download" | "checksum" | "unzip" if !d.fallback && d.r.pkg.is_some() => {
                                d.fallback = true;
                                d.error = Some(format!(
                                    "Rigs could not {} rclone {}. Install rclone {} from {} instead?",
                                    if fail == "checksum" { "verify" } else { "get" },
                                    sh::RCLONE_PIN,
                                    d.r.pkg_version.clone().unwrap_or_default(),
                                    d.r.pkg.clone().unwrap_or_default()
                                ));
                            }
                            "old_version" => d.error = Some(format!("The package manager has rclone {}. Rigs needs {} or later. Use the commands below instead.", kv(l, "version").unwrap_or("?"), sh::RCLONE_MIN)),
                            "root" => d.error = Some("The install must run as root, and sudo did not give root.".into()),
                            other => d.error = Some(format!("The install failed ({other}). {}", tail_lines(&o.stderr, 3))),
                        }
                    }
                    None => {
                        d.error = Some(if super::super::needs_sudo_password(&o) { "sudo needs a password. Run the commands below yourself, then press Refresh.".into() } else { format!("The install failed. {}", tail_lines(&format!("{}\n{}", o.stdout, o.stderr), 4)) });
                        d.show = true;
                    }
                },
                Err(e) => d.error = Some(format!("{e:#}")),
            }
        });
    }
}

impl Render for InstallDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let text = if self.fallback {
            format!("Rigs installs rclone {} with {}. Runs with sudo.", self.r.pkg_version.clone().unwrap_or_else(|| "from the package manager".into()), self.r.pkg.clone().unwrap_or_else(|| "the package manager".into()))
        } else {
            format!("Rigs downloads rclone {} for linux-{} from downloads.rclone.org, checks its SHA-256, and installs it in /usr/local/bin. Runs with sudo.", sh::RCLONE_PIN, self.r.arch)
        };
        let body = v_flex()
            .gap(px(12.))
            .child(div().text_size(px(12.5)).line_height(px(18.)).text_color(t.muted).child(text))
            .when_some(self.error.clone(), |d, e| d.child(ui::notice(&t, Tone::Warn, "triangle-alert", e, None)))
            .child(
                div()
                    .id("show-cmds")
                    .cursor_pointer()
                    .text_size(px(12.))
                    .text_color(t.accent)
                    .on_click(cx.listener(|d, _, _, cx| {
                        d.show = !d.show;
                        cx.notify();
                    }))
                    .child(if self.show { "Hide commands" } else { "Show commands" }),
            )
            .when(self.show, |d| d.child(ui::code_block(&t, "rclone-cmds", self.commands())));
        overlay::frame(
            &t,
            "Install rclone",
            560.,
            body,
            vec![
                ui::button("in-cancel", "Cancel").disabled(self.working).on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element(),
                ui::primary("in-go", "Install").icon("download").loading(self.working).on_click(cx.listener(|d, _, _, cx| d.install(cx))).render(&t).into_any_element(),
            ],
        )
    }
}

// ======================= Log of a past run =======================

pub struct LogDialog {
    job: Job,
    run: RunRec,
    tz: String,
    text: Option<Result<String, String>>,
}

impl LogDialog {
    pub fn new(ctx: Ctx, job: Job, run: RunRec, tz: String, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let script = sh::log_script(&job.id, &run.run_id);
        let s = ctx.session.clone();
        crate::remote::run(cx, move || sh::run(&s, &script, &[], Duration::from_secs(30)), |d: &mut Self, out, _| {
            d.text = Some(match out {
                Ok(o) => match bk_line(&o.stdout, "BK=log ") {
                    Some(l) if kv(l, "found") == Some("1") => Ok(b64d(l.split("data=").nth(1).unwrap_or(""))),
                    Some(_) => Err("The log of this run is gone (Rigs keeps the last 30).".into()),
                    None => Err(tail_lines(&o.stderr, 3)),
                },
                Err(e) => Err(format!("{e:#}")),
            });
        })
        .detach();
        LogDialog { job, run, tz, text: None }
    }
}

impl Render for LogDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let r = &self.run;
        let tzz = tz_of(&self.tz);
        let when = iso_secs(&r.started_at).map(|s| fmt_server_time(s, &tzz)).unwrap_or_default();
        let cause = r.error_kind.as_deref().map(|k| explain(k, r.reason.as_deref()));
        let tone = match r.status.as_str() {
            "success" => Tone::Success,
            "partial" | "interrupted" | "skipped" => Tone::Warn,
            "failed" => Tone::Danger,
            _ => Tone::Muted,
        };
        let head = format!("{when} · {}{}{}", outcome(&r.status), cause.map(|c| format!(" · {c}")).unwrap_or_default(), r.bytes.map(|b| format!(" · {}", ui::bytes(b))).unwrap_or_default());
        let log: AnyElement = match &self.text {
            None => h_flex().gap(px(6.)).items_center().child(ui::spinner("log-spin", 12., t.muted)).child(div().text_size(px(12.)).text_color(t.muted).child("Loading the log…")).into_any_element(),
            Some(Err(e)) => ui::notice(&t, Tone::Warn, "triangle-alert", e.clone(), None).into_any_element(),
            Some(Ok(text)) => div()
                .id("past-log")
                .h(px(360.))
                .overflow_y_scroll()
                .p(px(10.))
                .rounded(px(6.))
                .bg(t.rail)
                .border_1()
                .border_color(t.subtle_border)
                .font_family(MONO)
                .text_size(px(11.5))
                .line_height(px(17.))
                .children(text.lines().map(|l| {
                    let c = if l.starts_with("==> STEP") { t.accent } else if l.starts_with("Failed:") { t.danger } else { t.foreground };
                    div().text_color(c).child(if l.is_empty() { " ".to_owned() } else { l.to_owned() })
                }))
                .into_any_element(),
        };
        let copy = match &self.text {
            Some(Ok(text)) => format!("Rigs backup report\n\n{}\nRun        {}\nStatus     {}\nStep       {}\nKind       {}\n\n{}", self.job.name, r.run_id, r.status, r.step, r.error_kind.clone().unwrap_or_else(|| "-".into()), tail_lines(text, 30)),
            _ => String::new(),
        };
        let mut footer = vec![];
        if !copy.is_empty() {
            footer.push(ui::button("log-copy", "Copy report").icon("copy").on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()))).render(&t).into_any_element());
        }
        footer.push(ui::primary("log-close", "Close").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element());
        overlay::frame(&t, format!("{} · run {}", self.job.name, r.run_id), 720., v_flex().gap(px(12.)).child(ui::notice(&t, tone, "scroll-text", head, None)).child(log), footer)
    }
}
