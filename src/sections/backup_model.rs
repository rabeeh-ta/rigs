//! Backup data: the job definition (job.json on the server), run records,
//! restore points, S3 providers, cron maths and the error-kind texts.

use base64::Engine;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

// ---- job.json (field order matters: the shell greps `"destination":{"id":`,
// `"schedule":{"preset":"…","cron":"…"}` and `"enabled":true`) ----

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    #[serde(default)]
    pub schema: u32,
    pub id: String,
    #[serde(default)]
    pub rev: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub run_as: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub source: Source,
    #[serde(default)]
    pub folder: String,
    #[serde(default)]
    pub archive_base: String,
    #[serde(default)]
    pub server_folder: String,
    #[serde(default)]
    pub destination: Dest,
    #[serde(default)]
    pub schedule: Schedule,
    #[serde(default)]
    pub late_after: Option<i64>,
    #[serde(default)]
    pub prefix: String,
    #[serde(default = "seven")]
    pub keep_last: u32,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub timeout_sec: u64,
    #[serde(default)]
    pub surface: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub app_version: String,
}

fn seven() -> u32 {
    7
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Source {
    #[serde(rename = "type", default)]
    pub kind: String, // files | db
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>, // postgres | mysql | sqlite
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Dest {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub bucket: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default = "yes")]
    pub can_delete: bool,
    #[serde(default)]
    pub iam: bool,
    #[serde(default)]
    pub bwlimit: Option<String>,
}

fn yes() -> bool {
    true
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Schedule {
    #[serde(default)]
    pub preset: String,
    #[serde(default)]
    pub cron: String,
}

impl Job {
    pub fn is_db(&self) -> bool {
        self.source.kind == "db"
    }

    pub fn source_label(&self) -> String {
        if self.is_db() {
            let engine = engine_label(self.source.engine.as_deref().unwrap_or(""));
            match self.source.engine.as_deref() {
                Some("sqlite") => format!("{engine} · {}", self.source.path.clone().unwrap_or_default()),
                _ => format!("{engine} · {}", self.source.database.clone().unwrap_or_default()),
            }
        } else {
            self.source.path.clone().unwrap_or_default()
        }
    }

    pub fn rdir(&self) -> String {
        rdir(&self.destination.bucket, &self.destination.path, &self.server_folder, &self.folder)
    }

    pub fn has_server_folder(&self) -> bool {
        !self.server_folder.is_empty() && self.server_folder != super::sh::SF_PLACEHOLDER
    }

    /// The manifest head the run script completes (§3.5 Manifest).
    pub fn man_head(&self) -> String {
        let src = serde_json::to_string(&self.source).unwrap_or_else(|_| "null".into());
        let sf = if self.has_server_folder() { self.server_folder.clone() } else { super::sh::SF_PLACEHOLDER.into() };
        format!(
            "{{\"schema\":1,\"kind\":{},\"source\":{src},\"folder\":{},\"serverFolder\":{},\"jobId\":{},",
            serde_json::to_string(&self.kind).unwrap_or_default(),
            serde_json::to_string(&self.folder).unwrap_or_default(),
            serde_json::to_string(&sf).unwrap_or_default(),
            serde_json::to_string(&self.id).unwrap_or_default()
        )
    }

    pub fn run_vars(&self) -> super::sh::RunVars {
        let sf = if self.has_server_folder() { self.server_folder.clone() } else { super::sh::SF_PLACEHOLDER.into() };
        let s = &self.source;
        super::sh::RunVars {
            id: self.id.clone(),
            kind: if self.is_db() { "db".into() } else { "files".into() },
            spath: s.path.clone().unwrap_or_default(),
            base: self.archive_base.clone(),
            folder: self.folder.clone(),
            dest_id: self.destination.id.clone(),
            rdir: rdir(&self.destination.bucket, &self.destination.path, &sf, &self.folder),
            can_delete: self.destination.can_delete,
            keep: self.keep_last,
            db_engine: s.engine.clone().unwrap_or_default(),
            db_name: s.database.clone().unwrap_or_default(),
            db_host: s.host.clone().unwrap_or_default(),
            db_port: s.port.clone().unwrap_or_default(),
            db_user: s.user.clone().unwrap_or_default(),
            man_head: self.man_head(),
            app_version: env!("CARGO_PKG_VERSION").into(),
        }
    }
}

pub fn engine_label(e: &str) -> &'static str {
    match e {
        "postgres" => "PostgreSQL",
        "mysql" => "MySQL",
        "sqlite" => "SQLite",
        _ => "Database",
    }
}

pub fn rdir(bucket: &str, path: &str, sf: &str, folder: &str) -> String {
    [bucket, path, sf, folder].iter().map(|p| p.trim_matches('/')).filter(|p| !p.is_empty()).collect::<Vec<_>>().join("/")
}

pub fn slug(name: &str, fallback: &str) -> String {
    let lower = name.to_lowercase();
    let mut out = String::new();
    let mut dash = false;
    for c in lower.chars() {
        if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
            out.push(c);
            dash = false;
        } else if !dash {
            out.push('-');
            dash = true;
        }
    }
    let t: String = out.trim_matches(|c| c == '-' || c == '.').chars().take(40).collect();
    let t = t.trim_matches(|c| c == '-' || c == '.').to_owned();
    if t.is_empty() { fallback.to_owned() } else { t }
}

pub fn hex(n: usize) -> String {
    let mut s = String::new();
    while s.len() < n {
        s.push_str(&uuid::Uuid::new_v4().simple().to_string());
    }
    s.truncate(n);
    s
}

pub fn now_iso() -> String {
    Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn iso_secs(s: &str) -> Option<i64> {
    s.parse::<Timestamp>().ok().map(|t| t.as_second())
}

// ---- run record / last.json ----

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RunRec {
    pub run_id: String,
    pub trigger: String,
    pub status: String,
    pub step: String,
    pub error_kind: Option<String>,
    pub reason: Option<String>,
    pub exit_code: Option<i64>,
    pub file: Option<String>,
    pub bytes: Option<f64>,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub duration_sec: Option<i64>,
    pub warnings: Vec<String>,
    pub last_success_at: Option<String>,
    pub last_success_file: Option<String>,
    pub last_real_status: Option<String>,
}

impl RunRec {
    /// `lastRealStatus` stands in for a `skipped` last run.
    pub fn effective(&self) -> String {
        if self.status == "skipped" { self.last_real_status.clone().unwrap_or_default() } else { self.status.clone() }
    }
}

pub fn outcome(status: &str) -> &'static str {
    match status {
        "success" => "Done",
        "partial" => "Done with a problem",
        "failed" => "Failed",
        "skipped" => "Skipped",
        "interrupted" => "Stopped before the end",
        "cancelled" => "Cancelled",
        "running" => "Runs now",
        _ => "Unknown",
    }
}

pub fn outcome_tone(status: &str) -> crate::ui::Tone {
    use crate::ui::Tone;
    match status {
        "success" => Tone::Success,
        "partial" | "interrupted" => Tone::Warn,
        "failed" => Tone::Danger,
        "running" => Tone::Accent,
        _ => Tone::Muted,
    }
}

#[derive(Clone, Debug, Default)]
#[allow(dead_code)] // parsed for completeness; only `alive` drives the UI today
pub struct Current {
    pub run_id: String,
    pub step: String,
    pub started: i64,
    pub alive: bool,
}

// ---- the read (§3.7.1) ----

#[derive(Clone, Debug, Default)]
pub struct Rclone {
    pub present: bool,
    pub version: Option<String>,
    pub arch: String,
    pub pkg: Option<String>,
    pub pkg_version: Option<String>,
}

impl Rclone {
    pub fn ok(&self) -> bool {
        self.present && self.version.as_deref().is_some_and(|v| ver_ge(v, super::sh::RCLONE_MIN))
    }
}

#[derive(Clone, Debug)]
pub struct Row {
    pub job: Job,
    pub last: Option<RunRec>,
    pub current: Option<Current>,
}

#[derive(Clone, Debug, Default)]
pub struct Read {
    pub uid: String,
    pub user: String,
    pub home: String,
    pub root: Option<String>,
    pub rows: Vec<Row>,
    pub confs: Vec<String>,
    pub server_folder: Option<String>,
    pub tz: String,
    pub now: i64,
    pub read_at: i64,
    pub cron_state: String,
    pub cron_lines: Vec<String>,
    pub rclone: Rclone,
    pub orphans: Vec<(String, String)>,
    pub scheduled: Vec<String>,
}

pub fn b64d(s: &str) -> String {
    base64::engine::general_purpose::STANDARD.decode(s.trim()).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()
}

/// `key=value` from a `BK=` line (values never hold spaces).
pub fn kv<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split_whitespace().find_map(|w| w.strip_prefix(key).and_then(|r| r.strip_prefix('='))).filter(|v| *v != "-" && *v != "none")
}

pub fn bk_line<'a>(out: &'a str, prefix: &str) -> Option<&'a str> {
    out.lines().map(|l| l.trim_end_matches('\r')).find(|l| l.starts_with(prefix))
}

pub fn parse_read(out: &str) -> Result<Read, String> {
    if !out.lines().any(|l| l.trim() == "BK=end") {
        return Err("Rigs could not read the backups.".into());
    }
    let mut r = Read { read_at: crate::store::now(), ..Default::default() };
    let mut jobs: Vec<Row> = vec![];
    let mut lasts: HashMap<String, RunRec> = HashMap::new();
    let mut currents: HashMap<String, Current> = HashMap::new();
    for line in out.lines().map(|l| l.trim_end_matches('\r')) {
        let Some(rest) = line.strip_prefix("BK=") else { continue };
        let verb = rest.split_whitespace().next().unwrap_or("");
        match verb {
            "env" => {
                r.uid = kv(line, "uid").unwrap_or("").into();
                r.user = b64d(kv(line, "user").unwrap_or(""));
                r.home = b64d(kv(line, "home").unwrap_or(""));
            }
            "root" => r.root = Some(b64d(kv(line, "path").unwrap_or(""))),
            "job" => {
                if let Ok(job) = serde_json::from_str::<Job>(b64d(kv(line, "data").unwrap_or("")).trim()) {
                    if !job.id.is_empty() {
                        jobs.push(Row { job, last: None, current: None });
                    }
                }
            }
            "last" => {
                if let (Some(id), Ok(rec)) = (kv(line, "id"), serde_json::from_str::<RunRec>(b64d(kv(line, "data").unwrap_or("")).trim())) {
                    lasts.insert(id.into(), rec);
                }
            }
            "current" => {
                let data = b64d(kv(line, "data").unwrap_or(""));
                let f = |k: &str| kv(&data, k).unwrap_or("").to_owned();
                let run_id = f("runId");
                if let (Some(id), true) = (kv(line, "id"), is_run_id(&run_id)) {
                    currents.insert(id.into(), Current { run_id, step: f("step"), started: f("startedAt").parse().unwrap_or(0), alive: kv(line, "alive") == Some("1") });
                }
            }
            "conf" => {
                if let Some(id) = kv(line, "id") {
                    r.confs.push(id.into());
                }
            }
            "server" => r.server_folder = kv(line, "folder").map(Into::into),
            "tz" => r.tz = b64d(kv(line, "data").unwrap_or("")).trim().to_owned(),
            "now" => r.now = kv(line, "epoch").and_then(|v| v.parse().ok()).unwrap_or(r.read_at),
            "crontab" => r.cron_state = kv(line, "state").unwrap_or("ok").into(),
            "cron" => r.cron_lines.push(b64d(kv(line, "data").unwrap_or(""))),
            "rclone" => {
                r.rclone = Rclone {
                    present: kv(line, "present") == Some("1"),
                    version: kv(line, "version").map(Into::into),
                    arch: kv(line, "arch").unwrap_or("other").into(),
                    pkg: kv(line, "pkg").map(Into::into),
                    pkg_version: kv(line, "pkgVersion").map(Into::into),
                }
            }
            _ => {}
        }
    }
    for mut row in jobs {
        row.last = lasts.remove(&row.job.id);
        row.current = currents.remove(&row.job.id).filter(|c| c.alive);
        r.rows.push(row);
    }
    r.rows.sort_by_key(|a| a.job.name.to_lowercase());
    // Crontab analysis (§3.7.1 yB).
    let strict = regex::Regex::new(r"/bin/sh '([^']+)/jobs/([0-9a-f]{16})/run\.sh' cron\s+#\s*rigs-job_([0-9a-f]{16})\s*$").unwrap();
    for line in &r.cron_lines {
        if let Some(c) = strict.captures(line) {
            if c[2] == c[3] {
                let id = c[2].to_owned();
                if r.rows.iter().any(|row| row.job.id == id) {
                    r.scheduled.push(id);
                } else {
                    r.orphans.push((id, line.clone()));
                }
            }
        }
    }
    Ok(r)
}

pub fn is_run_id(s: &str) -> bool {
    regex::Regex::new(r"^\d{8}T\d{6}Z-[0-9a-f]{4}$").unwrap().is_match(s)
}

/// Run-id stamp (`20260101T030000Z-1a2b`) → unix seconds.
pub fn run_id_secs(s: &str) -> Option<i64> {
    if s.len() < 16 {
        return None;
    }
    let iso = format!("{}-{}-{}T{}:{}:{}Z", &s[0..4], &s[4..6], &s[6..8], &s[9..11], &s[11..13], &s[13..15]);
    iso_secs(&iso)
}

// ---- restore points (§3.7.9) ----

#[derive(Clone, Debug)]
pub struct RPoint {
    pub file: String,
    pub size: f64,
    pub time: i64,
    pub has_manifest: bool,
    pub uploading: bool,
}

impl RPoint {
    pub fn can_restore(&self) -> bool {
        self.has_manifest && !self.uploading
    }
}

pub fn parse_points(out: &str, job: &Job) -> Result<Vec<RPoint>, String> {
    let status = bk_line(out, "BK=points ").ok_or_else(|| "Rigs could not read the restore points.".to_owned())?;
    if kv(status, "ok") != Some("1") {
        return Err(kind_text(kv(status, "kind").unwrap_or("other")).into());
    }
    let running = kv(status, "running").unwrap_or("").to_owned();
    let re = regex::Regex::new(r"-(\d{8}T\d{6}Z-[0-9a-f]{4})\.tar\.gz$").unwrap();
    let mut archives: Vec<(String, f64)> = vec![];
    let mut manifests: Vec<String> = vec![];
    for line in out.lines().filter(|l| l.starts_with("BK=obj ")) {
        let name = b64d(kv(line, "name").unwrap_or(""));
        let size: f64 = kv(line, "size").and_then(|s| s.parse().ok()).unwrap_or(0.);
        if let Some(base) = name.strip_suffix(".json") {
            manifests.push(base.to_owned());
        } else if name.ends_with(".tar.gz") {
            archives.push((name, size));
        }
    }
    let mut points = vec![];
    for (file, size) in archives {
        let Some(c) = re.captures(&file) else { continue };
        let stamp = c[1].to_owned();
        let before = &file[..file.len() - stamp.len() - ".tar.gz".len() - 1];
        if !before.ends_with(&job.archive_base) {
            continue;
        }
        let has_manifest = manifests.contains(&file);
        points.push(RPoint { time: run_id_secs(&stamp).unwrap_or(0), uploading: !has_manifest && stamp == running, file, size, has_manifest });
    }
    points.sort_by(|a, b| b.time.cmp(&a.time));
    Ok(points)
}

// ---- providers (§3.5 jE) ----

pub struct Provider {
    pub key: &'static str,
    pub label: &'static str,
    pub rclone: &'static str,
    /// None: the endpoint is required. Some(template): built from the region.
    pub template: Option<&'static str>,
    pub default_region: &'static str,
    pub path_style: bool,
    pub endpoint_hint: &'static str,
}

pub const PROVIDERS: &[Provider] = &[
    Provider { key: "aws", label: "AWS S3", rclone: "AWS", template: Some("https://s3.{region}.amazonaws.com"), default_region: "us-east-1", path_style: false, endpoint_hint: "Leave empty for AWS" },
    Provider { key: "r2", label: "Cloudflare R2", rclone: "Cloudflare", template: None, default_region: "auto", path_style: false, endpoint_hint: "https://<account-id>.r2.cloudflarestorage.com" },
    Provider { key: "b2", label: "Backblaze B2", rclone: "Other", template: Some("https://s3.{region}.backblazeb2.com"), default_region: "us-west-004", path_style: false, endpoint_hint: "Built from the region" },
    Provider { key: "digitalocean", label: "DigitalOcean Spaces", rclone: "DigitalOcean", template: Some("https://{region}.digitaloceanspaces.com"), default_region: "nyc3", path_style: false, endpoint_hint: "Built from the region" },
    Provider { key: "wasabi", label: "Wasabi", rclone: "Wasabi", template: Some("https://s3.{region}.wasabisys.com"), default_region: "us-east-1", path_style: false, endpoint_hint: "Built from the region" },
    Provider { key: "other", label: "MinIO / custom", rclone: "Other", template: None, default_region: "us-east-1", path_style: true, endpoint_hint: "https://minio.example.com:9000" },
];

pub fn provider(key: &str) -> &'static Provider {
    PROVIDERS.iter().find(|p| p.key == key).unwrap_or(&PROVIDERS[PROVIDERS.len() - 1])
}

pub fn normalize_endpoint(e: &str) -> String {
    let e = e.trim().trim_end_matches('/');
    if e.is_empty() {
        return String::new();
    }
    if e.starts_with("http://") || e.starts_with("https://") { e.to_owned() } else { format!("https://{e}") }
}

pub fn effective_endpoint(p: &Provider, endpoint: &str, region: &str) -> String {
    let e = normalize_endpoint(endpoint);
    if !e.is_empty() {
        return e;
    }
    let region = if region.trim().is_empty() { p.default_region } else { region.trim() };
    p.template.map(|t| t.replace("{region}", region)).unwrap_or_default()
}

/// The rclone config text written to `destinations/<id>.conf` (§3.5 RF).
pub fn rclone_conf(rev: &str, d: &Dest, access_key: &str, secret: &str) -> String {
    let p = provider(&d.provider);
    let region = d.region.clone().filter(|r| !r.is_empty()).unwrap_or_else(|| p.default_region.into());
    let mut s = format!("# rigs-rev:{rev}\n[dest]\ntype = s3\nprovider = {}\nenv_auth = false\naccess_key_id = {access_key}\nsecret_access_key = {secret}\nregion = {region}\n", p.rclone);
    let explicit = d.endpoint.clone().unwrap_or_default();
    if !(p.key == "aws" && explicit.is_empty()) {
        let e = effective_endpoint(p, &explicit, &region);
        if !e.is_empty() {
            s.push_str(&format!("endpoint = {e}\n"));
        }
    }
    if p.path_style {
        s.push_str("force_path_style = true\n");
    }
    s
}

// ---- validation helpers ----

fn has_control(s: &str) -> bool {
    s.chars().any(|c| c.is_control())
}

pub fn check_bucket(b: &str) -> Option<&'static str> {
    if b.is_empty() {
        return Some("Enter the bucket name.");
    }
    (!regex::Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]{1,62}$").unwrap().is_match(b)).then_some("Use 2-63 letters, digits, dots, dashes or underscores.")
}

pub fn check_region(r: &str) -> Option<&'static str> {
    (!r.is_empty() && !regex::Regex::new(r"^[A-Za-z0-9._:/@-]+$").unwrap().is_match(r)).then_some("The region has characters Rigs does not accept.")
}

pub fn check_endpoint(p: &Provider, e: &str) -> Option<&'static str> {
    let e = normalize_endpoint(e);
    if e.is_empty() {
        return p.template.is_none().then_some("Enter the endpoint URL.");
    }
    (!regex::Regex::new(r"^https?://[A-Za-z0-9.-]+(?::\d{1,5})?(?:/[A-Za-z0-9._~/-]*)?$").unwrap().is_match(&e)).then_some("Use a URL like https://host[:port].")
}

pub fn check_folder(p: &str) -> Option<&'static str> {
    if !regex::Regex::new(r"^[A-Za-z0-9._/-]*$").unwrap().is_match(p) {
        return Some("Use letters, digits, dots, dashes, underscores and slashes.");
    }
    p.split('/').any(|s| s == "..").then_some("The folder cannot contain “..”.")
}

pub fn check_key(k: &str) -> Option<&'static str> {
    if k.is_empty() {
        return Some("Required.");
    }
    has_control(k).then_some("The key has control characters.")
}

pub fn normalize_path(p: &str) -> String {
    let mut s = p.trim().to_owned();
    while s.contains("//") {
        s = s.replace("//", "/");
    }
    if s.len() > 1 {
        s = s.trim_end_matches('/').to_owned();
    }
    if s == "/var/run" {
        s = "/run".into();
    } else if let Some(r) = s.strip_prefix("/var/run/") {
        s = format!("/run/{r}");
    }
    s
}

/// Client-side version of `refused_path` (§3.6 L_REFUSED); `risky` adds /etc and /root.
pub fn refused(p: &str, risky: bool) -> bool {
    let p = normalize_path(p);
    let under = |root: &str| p == root || p.starts_with(&format!("{root}/"));
    if p == "/" || ["/proc", "/sys", "/dev", "/run", "/boot", "/var/lib/docker", "/var/lib/rigs/backups"].iter().any(|r| under(r)) {
        return true;
    }
    if p.contains("/.local/share/rigs/backups") {
        return true;
    }
    risky && (under("/etc") || under("/root"))
}

pub fn check_source_path(p: &str) -> Option<String> {
    let n = normalize_path(p);
    if n.is_empty() {
        return Some("Enter the folder to back up.".into());
    }
    if !n.starts_with('/') {
        return Some("Use an absolute path that starts with /.".into());
    }
    if has_control(&n) {
        return Some("The path cannot contain line breaks or control characters.".into());
    }
    if n.split('/').any(|s| s == "..") {
        return Some("The path cannot contain “..”.".into());
    }
    if refused(&n, false) {
        return Some(format!("Rigs cannot make a backup of {n}."));
    }
    None
}

pub fn check_db_ident(v: &str, what: &str, required: bool) -> Option<String> {
    if v.is_empty() {
        return required.then(|| format!("Enter the {what}."));
    }
    let ok = regex::Regex::new(r"^[A-Za-z0-9_][A-Za-z0-9_.$@:/-]*$").unwrap().is_match(v);
    (!ok).then(|| format!("The {what} has characters Rigs does not accept."))
}

// ---- cron (5 fields, server time zone) ----

#[derive(Clone, Debug, PartialEq)]
pub struct Cron {
    min: u64,
    hour: u64,
    dom: u64,
    mon: u64,
    dow: u64,
    dom_star: bool,
    dow_star: bool,
}

fn cron_field(s: &str, lo: u32, hi: u32, dow: bool) -> Result<(u64, bool), String> {
    let mut mask = 0u64;
    let star = s == "*";
    for part in s.split(',') {
        let (base, step) = match part.split_once('/') {
            Some((b, st)) => (b, st.parse::<u32>().map_err(|_| format!("Bad step in “{part}”."))?),
            None => (part, 1),
        };
        if step == 0 {
            return Err(format!("Bad step in “{part}”."));
        }
        let max = if dow { 7 } else { hi };
        let (a, b) = if base == "*" {
            (lo, hi)
        } else if let Some((x, y)) = base.split_once('-') {
            (x.parse::<u32>().map_err(|_| format!("Bad range “{part}”."))?, y.parse::<u32>().map_err(|_| format!("Bad range “{part}”."))?)
        } else {
            let v = base.parse::<u32>().map_err(|_| format!("Bad value “{part}”."))?;
            (v, if part.contains('/') { hi } else { v })
        };
        if a < lo || b > max || a > b {
            return Err(format!("“{part}” is out of range ({lo}-{max})."));
        }
        let mut v = a;
        while v <= b {
            let bit = if dow && v == 7 { 0 } else { v };
            mask |= 1 << bit;
            v += step;
        }
    }
    Ok((mask, star))
}

pub fn parse_cron(expr: &str) -> Result<Cron, String> {
    let expr = expr.trim();
    if !regex::Regex::new(r"^[0-9*/, -]+$").unwrap().is_match(expr) {
        return Err("Use five fields with numbers, for example 0 3 * * *.".into());
    }
    let f: Vec<&str> = expr.split_whitespace().collect();
    if f.len() != 5 {
        return Err("Use five fields with numbers, for example 0 3 * * *.".into());
    }
    let (min, _) = cron_field(f[0], 0, 59, false)?;
    let (hour, _) = cron_field(f[1], 0, 23, false)?;
    let (dom, dom_star) = cron_field(f[2], 1, 31, false)?;
    let (mon, _) = cron_field(f[3], 1, 12, false)?;
    let (dow, dow_star) = cron_field(f[4], 0, 6, true)?;
    Ok(Cron { min, hour, dom, mon, dow, dom_star, dow_star })
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        _ => 28,
    }
}

fn weekday(y: i32, m: u32, d: u32) -> u32 {
    // Sakamoto's method, 0 = Sunday.
    let t = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let y = if m < 3 { y - 1 } else { y };
    ((y + y / 4 - y / 100 + y / 400 + t[(m - 1) as usize] + d as i32).rem_euclid(7)) as u32
}

pub fn tz_of(name: &str) -> TimeZone {
    TimeZone::get(name).unwrap_or(TimeZone::UTC)
}

impl Cron {
    fn day_ok(&self, y: i32, m: u32, d: u32) -> bool {
        let dom = self.dom & (1 << d) != 0;
        let dow = self.dow & (1 << weekday(y, m, d)) != 0;
        match (self.dom_star, self.dow_star) {
            (true, true) => true,
            (true, false) => dow,
            (false, true) => dom,
            (false, false) => dom || dow,
        }
    }

    /// The first fire time strictly after `after` (unix seconds).
    pub fn next_after(&self, after: i64, tz: &TimeZone) -> Option<i64> {
        let start = after - after.rem_euclid(60) + 60;
        let dt = Timestamp::from_second(start).ok()?.to_zoned(tz.clone()).datetime();
        let (mut y, mut mo, mut d, mut h, mut mi) = (dt.year() as i32, dt.month() as u32, dt.day() as u32, dt.hour() as u32, dt.minute() as u32);
        let limit = y + 6;
        for _ in 0..200_000 {
            if y > limit {
                return None;
            }
            if self.mon & (1 << mo) == 0 {
                mo += 1;
                if mo > 12 {
                    mo = 1;
                    y += 1;
                }
                (d, h, mi) = (1, 0, 0);
                continue;
            }
            if !self.day_ok(y, mo, d) {
                d += 1;
                if d > days_in_month(y, mo) {
                    d = 1;
                    mo += 1;
                    if mo > 12 {
                        mo = 1;
                        y += 1;
                    }
                }
                (h, mi) = (0, 0);
                continue;
            }
            if self.hour & (1 << h) == 0 {
                h += 1;
                mi = 0;
                if h > 23 {
                    h = 0;
                    d += 1;
                    if d > days_in_month(y, mo) {
                        d = 1;
                        mo += 1;
                        if mo > 12 {
                            mo = 1;
                            y += 1;
                        }
                    }
                }
                continue;
            }
            if self.min & (1 << mi) == 0 {
                mi += 1;
                if mi > 59 {
                    mi = 0;
                    h += 1;
                    if h > 23 {
                        h = 0;
                        d += 1;
                        if d > days_in_month(y, mo) {
                            d = 1;
                            mo += 1;
                            if mo > 12 {
                                mo = 1;
                                y += 1;
                            }
                        }
                    }
                }
                continue;
            }
            let ts = jiff::civil::Date::new(y as i16, mo as i8, d as i8).ok()?.at(h as i8, mi as i8, 0, 0).to_zoned(tz.clone()).ok()?.timestamp().as_second();
            if ts >= start {
                return Some(ts);
            }
            mi += 1;
            if mi > 59 {
                mi = 0;
                h = (h + 1).min(23);
            }
        }
        None
    }

    /// §3.5 lateAfter: the longest gap between runs plus an hour.
    pub fn late_after(&self, now: i64, tz: &TimeZone) -> Option<i64> {
        let mut t = now;
        let mut times = vec![];
        while times.len() < 5000 {
            let Some(n) = self.next_after(t, tz) else { break };
            if n - now > 2 * 366 * 86400 {
                break;
            }
            times.push(n);
            t = n;
            if n - now > 28 * 86400 && times.len() >= 2 {
                break;
            }
        }
        if times.len() < 2 {
            return None;
        }
        let gap = times.windows(2).map(|w| w[1] - w[0]).max()?;
        Some(gap + 3600)
    }
}

pub const WEEKDAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];

/// Plain words for the common cron shapes.
pub fn describe_cron(expr: &str) -> String {
    let f: Vec<&str> = expr.split_whitespace().collect();
    if f.len() != 5 {
        return expr.to_owned();
    }
    let num = |s: &str| s.parse::<u32>().ok();
    let at = |m: &str, h: &str| match (num(m), num(h)) {
        (Some(m), Some(h)) => Some(format!("{h:02}:{m:02}")),
        _ => None,
    };
    match (f[0], f[1], f[2], f[3], f[4]) {
        ("*", "*", "*", "*", "*") => "Every minute".into(),
        (m, "*", "*", "*", "*") if num(m).is_some() => format!("Every hour at :{:02}", num(m).unwrap()),
        (m, h, "*", "*", "*") if at(m, h).is_some() => format!("Every day at {}", at(m, h).unwrap()),
        (m, h, "*", "*", w) if at(m, h).is_some() && num(w).is_some_and(|w| w <= 7) => format!("Every {} at {}", WEEKDAYS[(num(w).unwrap() % 7) as usize], at(m, h).unwrap()),
        (m, h, d, "*", "*") if at(m, h).is_some() && num(d).is_some() => format!("Monthly on day {} at {}", num(d).unwrap(), at(m, h).unwrap()),
        _ => format!("Cron {expr}"),
    }
}

pub fn fmt_server_time(ts: i64, tz: &TimeZone) -> String {
    Timestamp::from_second(ts).map(|t| t.to_zoned(tz.clone()).strftime("%d %b %H:%M").to_string()).unwrap_or_default()
}

pub fn fmt_dur(secs: i64) -> String {
    if secs < 60 {
        format!("{secs} s")
    } else if secs < 3600 {
        format!("{} min", (secs + 30) / 60)
    } else {
        format!("{:.1} h", secs as f64 / 3600.)
    }
}

pub fn ago(diff: i64) -> String {
    let d = diff.max(0);
    if d < 60 {
        "now".into()
    } else if d < 3600 {
        format!("{} min ago", d / 60)
    } else if d < 86400 {
        format!("{} h ago", d / 3600)
    } else {
        format!("{} d ago", d / 86400)
    }
}

pub fn ver_ge(a: &str, b: &str) -> bool {
    let p = |s: &str| s.split('.').map(|x| x.parse::<u32>().unwrap_or(0)).collect::<Vec<_>>();
    p(a) >= p(b)
}

// ---- error kinds (§3.8) ----

pub fn kind_text(kind: &str) -> &'static str {
    match kind {
        "destination_auth" => "The S3 keys are not correct.",
        "bucket_missing" => "The bucket does not exist.",
        "no_write" => "The keys cannot write files to the bucket.",
        "endpoint_unreachable" => "The server cannot connect to the endpoint.",
        "rclone_missing" => "rclone is not on this server, or it is older than 1.60.",
        "cron_missing" => "Cron is not on this server.",
        "disk_full" => "The disk of the server is full.",
        "archive_failed" => "Rigs could not make the archive.",
        "upload_failed" => "The upload to the destination failed.",
        "verify_failed" => "The uploaded file does not have the correct size.",
        "checksum_mismatch" => "The backup file is damaged. Its SHA-256 does not match.",
        "busy" => "Another backup or restore of this job runs now.",
        "timeout" => "It did not finish in time.",
        "permission_denied" => "The server refused the access. The login user cannot read or write there.",
        "cancelled" => "You cancelled it.",
        "interrupted" => "The server stopped it before the end.",
        "point_missing" => "The backup file is not in the destination any more.",
        "manifest_missing" => "The backup has no manifest, so Rigs cannot restore it.",
        "crontab_conflict" => "Another program changed the crontab at the same time. Try again.",
        "crontab_read" => "Rigs could not read the crontab.",
        "crontab_install" => "Rigs could not write the crontab.",
        "needs_thaw" => "The backup is in a cold storage class. Restore it in your S3 console first.",
        "source_missing" => "The source is not on the server.",
        "config_missing" => "The destination keys are not on the server. Edit the job and enter them again.",
        "refused_path" => "Rigs cannot use this path.",
        "target_exists" => "A folder with this name exists.",
        "dump_failed" => "The database dump failed. The log shows the dump tool's error.",
        "dump_tool_missing" => "The dump tool (pg_dump, mysqldump or mariadb-dump) is not on the server.",
        "sudo_rejected" => "sudo refused the password.",
        "sudo_needs_password" => "sudo needs a password.",
        "secret" => "The destination keys are missing. Enter them again.",
        "rev" => "This job changed on the server. Refresh and try again.",
        "gone" => "This job is not on the server any more.",
        "server_id" => "Rigs could not name this server's backup folder.",
        "mkdir" | "root" | "tmp" => "Rigs could not create its folder on the server.",
        "write" => "Rigs could not write the job files.",
        "config" => "Rigs could not write the destination keys.",
        "home" => "The login user has no home folder.",
        _ => "Something went wrong on the server.",
    }
}

/// Picks the reason out of a failure line and pairs it with its text.
pub fn explain(kind: &str, reason: Option<&str>) -> String {
    let k = match (kind, reason) {
        ("other", Some(r)) if ["refused_path", "target_exists", "config_missing"].contains(&r) => r,
        ("rclone_missing", Some("old_version")) => return format!("rclone is older than {}. Install rclone again.", super::sh::RCLONE_MIN),
        _ => kind,
    };
    kind_text(k).to_owned()
}

/// The last non-empty lines of some output, for error reports.
pub fn tail_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().map(|l| l.trim_end()).filter(|l| !l.is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// Progress lines and the final BKRESULT of a run or restore log (§3.7.6 uee).
#[derive(Clone, Debug, Default)]
pub struct Progress {
    pub steps: Vec<String>,
    pub result: Option<(i32, String, String, Option<String>)>, // rc, status, step, kind
}

pub fn parse_progress(log: &str) -> Progress {
    let mut p = Progress::default();
    for line in log.lines() {
        if let Some(s) = line.strip_prefix("==> STEP ") {
            p.steps.push(s.trim().to_owned());
        } else if let Some(rest) = line.strip_prefix("BKRESULT ") {
            let rc = kv(rest, "rc").and_then(|v| v.parse().ok()).unwrap_or(1);
            p.result = Some((rc, kv(rest, "status").unwrap_or("failed").into(), kv(rest, "step").unwrap_or("").into(), kv(rest, "kind").map(Into::into)));
        }
    }
    p
}

pub fn step_label(step: &str) -> &'static str {
    match step {
        "lock" => "Wait for the lock",
        "recover" => "Tidy up earlier runs",
        "precheck" => "Check the source and destination",
        "dump" => "Dump the database",
        "archive" => "Archive and upload",
        "upload" => "Upload",
        "verify" => "Verify the upload",
        "manifest" => "Write the manifest",
        "prune" => "Remove old backups",
        "download" => "Get the backup",
        "checksum" => "Check the backup",
        "extract" => "Restore the files",
        "done" => "Done",
        _ => "Working",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cron_next_daily() {
        let c = parse_cron("0 3 * * *").unwrap();
        // 2026-01-01T00:00:00Z
        let n = c.next_after(1767225600, &TimeZone::UTC).unwrap();
        assert_eq!(n, 1767225600 + 3 * 3600);
        assert_eq!(c.late_after(1767225600, &TimeZone::UTC), Some(86400 + 3600));
    }

    #[test]
    fn cron_weekly_and_ranges() {
        let c = parse_cron("30 9 * * 1").unwrap();
        let n = c.next_after(1767225600, &TimeZone::UTC).unwrap(); // Thu 1 Jan 2026
        assert_eq!(n, 1767225600 + 4 * 86400 + 9 * 3600 + 1800); // Mon 5 Jan 09:30
        assert!(parse_cron("*/15 0-6 1,15 * *").is_ok());
        assert!(parse_cron("61 * * * *").is_err());
        assert!(parse_cron("0 3 * *").is_err());
    }

    #[test]
    fn slugs_and_dirs() {
        assert_eq!(slug("My Site!", "files"), "my-site");
        assert_eq!(slug("---", "files"), "files");
        assert_eq!(rdir("b", "/backups/", "web-1a2b3c4d", "_files/x-01234567"), "b/backups/web-1a2b3c4d/_files/x-01234567");
        assert!(refused("/proc/1", false));
        assert!(refused("/etc", true));
        assert!(!refused("/var/www", true));
    }
}
