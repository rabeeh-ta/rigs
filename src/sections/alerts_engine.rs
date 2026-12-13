//! The alert engine. Rigs evaluates alerts itself, on this Mac: while it runs
//! and a server is connected, each enabled rule's read-only probe runs over
//! the existing SSH session on its schedule, the result goes through a small
//! state machine (one alert per incident, reminders, one recovery message),
//! and alerts are delivered from the Mac to the rule's channels and as macOS
//! notifications. Nothing is installed on the server.
//!
//! The templates, thresholds, messages and state rules follow the CtrlOps
//! alert catalog (spec §5.8-5.9); only where the work happens differs.

use crate::store::{self, Channel};
use crate::ssh::{Session, sh_quote};
use gpui::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

// ---------------------------------------------------------------- catalog

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Percent,
    Count,
    Mount,
    Service,
    YesNo,
    Url,
    HttpStatus,
    Retries,
    Host,
    Port,
    Days,
    Failures,
}

pub struct Param {
    pub name: &'static str,
    pub label: &'static str,
    pub kind: Kind,
    pub default: &'static str,
    pub placeholder: &'static str,
}

const fn p(name: &'static str, label: &'static str, kind: Kind, default: &'static str, placeholder: &'static str) -> Param {
    Param { name, label, kind, default, placeholder }
}

pub struct Template {
    pub id: &'static str,
    pub group: &'static str,
    pub icon: &'static str,
    pub name: &'static str,
    pub summary: &'static str,
    /// Default minutes between checks.
    pub interval: u32,
    /// Minutes between reminders while a problem lasts (0: every time).
    pub remind: i64,
    pub params: &'static [Param],
    /// Fields that make one alert distinct from another of the same template.
    pub keys: &'static [&'static str],
    /// Reads the system log (kernel log, SSH log) or root-owned files.
    pub needs_logs: bool,
    pub systemd: bool,
}

pub const GROUPS: [(&str, &str); 5] = [("system", "System resources"), ("storage", "Storage"), ("services", "Services"), ("website", "Website and SSL"), ("security", "Security")];

pub static TEMPLATES: &[Template] = &[
    Template {
        id: "cpu-usage",
        group: "system",
        icon: "cpu",
        name: "High CPU usage",
        summary: "CPU stays above 85% for about 10 minutes. Includes the top processes.",
        interval: 5,
        remind: 60,
        params: &[p("thresholdPercent", "CPU limit", Kind::Percent, "85", "85"), p("sustainedChecks", "Bad checks in a row before alerting", Kind::Count, "2", "2")],
        keys: &["thresholdPercent"],
        needs_logs: false,
        systemd: false,
    },
    Template {
        id: "memory-usage",
        group: "system",
        icon: "memory-stick",
        name: "High memory usage",
        summary: "Memory stays above 90% for about 10 minutes. Includes the biggest processes.",
        interval: 5,
        remind: 60,
        params: &[p("thresholdPercent", "Memory limit", Kind::Percent, "90", "90"), p("sustainedChecks", "Bad checks in a row before alerting", Kind::Count, "2", "2")],
        keys: &["thresholdPercent"],
        needs_logs: false,
        systemd: false,
    },
    Template {
        id: "swap-usage",
        group: "system",
        icon: "activity",
        name: "Swap usage high",
        summary: "Swap stays above 80%, the early sign that RAM has run out.",
        interval: 5,
        remind: 60,
        params: &[p("thresholdPercent", "Swap limit", Kind::Percent, "80", "80"), p("sustainedChecks", "Bad checks in a row before alerting", Kind::Count, "2", "2")],
        keys: &["thresholdPercent"],
        needs_logs: false,
        systemd: false,
    },
    Template {
        id: "oom-kill",
        group: "system",
        icon: "zap",
        name: "Out-of-memory kill",
        summary: "The kernel killed a process because memory ran out.",
        interval: 5,
        remind: 15,
        params: &[],
        keys: &[],
        needs_logs: true,
        systemd: false,
    },
    Template {
        id: "disk-usage",
        group: "storage",
        icon: "hard-drive",
        name: "Disk space low",
        summary: "A filesystem goes above 85%. Includes the largest folders.",
        interval: 30,
        remind: 360,
        params: &[p("thresholdPercent", "Disk limit", Kind::Percent, "85", "85"), p("mountPath", "Mount path, or all", Kind::Mount, "all", "all")],
        keys: &["mountPath", "thresholdPercent"],
        needs_logs: false,
        systemd: false,
    },
    Template {
        id: "inode-usage",
        group: "storage",
        icon: "layers",
        name: "Inodes running out",
        summary: "Inodes above 90%. New files fail even while disk space is free.",
        interval: 60,
        remind: 360,
        params: &[p("thresholdPercent", "Inode limit", Kind::Percent, "90", "90")],
        keys: &["thresholdPercent"],
        needs_logs: false,
        systemd: false,
    },
    Template {
        id: "backup-late",
        group: "storage",
        icon: "database",
        name: "Backup failed or late",
        summary: "Sends an alert when a Rigs backup fails or does not run on time.",
        interval: 60,
        remind: 720,
        params: &[],
        keys: &[],
        needs_logs: true,
        systemd: false,
    },
    Template {
        id: "service-down",
        group: "services",
        icon: "server",
        name: "Service stopped",
        summary: "A systemd service you name stops running. Can restart it for you.",
        interval: 2,
        remind: 60,
        params: &[p("serviceName", "Service name", Kind::Service, "", "nginx"), p("autoRestart", "Restart it automatically", Kind::YesNo, "no", "no")],
        keys: &["serviceName"],
        needs_logs: false,
        systemd: true,
    },
    Template {
        id: "failed-units",
        group: "services",
        icon: "triangle-alert",
        name: "Failed systemd services",
        summary: "Any systemd unit enters the failed state.",
        interval: 15,
        remind: 360,
        params: &[],
        keys: &[],
        needs_logs: false,
        systemd: true,
    },
    Template {
        id: "server-reboot",
        group: "services",
        icon: "refresh-cw",
        name: "Server rebooted",
        summary: "The server restarted, planned or not. One alert per boot.",
        interval: 5,
        remind: 0,
        params: &[],
        keys: &[],
        needs_logs: false,
        systemd: false,
    },
    Template {
        id: "website-down",
        group: "website",
        icon: "globe",
        name: "Website down",
        summary: "A URL stops returning 200, after 2 retries. Checked from this server.",
        interval: 2,
        remind: 30,
        params: &[p("url", "Website URL", Kind::Url, "", "https://example.com/health"), p("expectedStatus", "Expected HTTP status", Kind::HttpStatus, "200", "200"), p("retries", "Retries before alerting", Kind::Retries, "2", "2")],
        keys: &["url"],
        needs_logs: false,
        systemd: false,
    },
    Template {
        id: "ssl-expiry",
        group: "website",
        icon: "shield-check",
        name: "SSL certificate expiring",
        summary: "Reminders 14, 7, 3 and 1 days before a certificate expires.",
        interval: 1440,
        remind: 1380,
        params: &[p("hostname", "Hostname", Kind::Host, "", "example.com"), p("port", "TLS port", Kind::Port, "443", "443"), p("warningDays", "First warning", Kind::Days, "14", "14")],
        keys: &["hostname", "port"],
        needs_logs: false,
        systemd: false,
    },
    Template {
        id: "ssh-brute-force",
        group: "security",
        icon: "shield",
        name: "SSH brute force",
        summary: "20 or more failed SSH logins between checks. Includes the top source IPs.",
        interval: 10,
        remind: 60,
        params: &[p("maxFailures", "Failed logins before alerting", Kind::Failures, "20", "20")],
        keys: &["maxFailures"],
        needs_logs: true,
        systemd: false,
    },
];

pub fn template(id: &str) -> Option<&'static Template> {
    TEMPLATES.iter().find(|t| t.id == id)
}

pub fn group_label(id: &str) -> &'static str {
    GROUPS.iter().find(|g| g.0 == id).map(|g| g.1).unwrap_or("Other")
}

pub const INTERVALS: [u32; 9] = [1, 2, 5, 10, 15, 30, 60, 360, 1440];

pub fn schedule_label(min: u32) -> String {
    match min {
        1440 => "Daily".into(),
        60 => "Hourly".into(),
        m if m % 60 == 0 => format!("Every {} hours", m / 60),
        1 => "Every minute".into(),
        m => format!("Every {m} min"),
    }
}

pub fn unit(kind: Kind) -> Option<&'static str> {
    match kind {
        Kind::Percent => Some("%"),
        Kind::Count => Some("checks"),
        Kind::Retries => Some("tries"),
        Kind::Days => Some("days"),
        Kind::Failures => Some("logins"),
        _ => None,
    }
}

/// Spec §5.8 field validation. Returns the error text.
pub fn validate(kind: Kind, raw: &str) -> Result<String, String> {
    let v = raw.trim();
    if v.is_empty() {
        return Err("Required".into());
    }
    let num = |lo: u64, hi: u64, msg: &str| -> Result<String, String> {
        if !v.bytes().all(|b| b.is_ascii_digit()) || v.len() > 9 {
            return Err(msg.into());
        }
        let n: u64 = v.parse().map_err(|_| msg.to_owned())?;
        if n < lo || n > hi { Err(msg.into()) } else { Ok(n.to_string()) }
    };
    match kind {
        Kind::Percent => num(1, 100, "Enter a whole number from 1 to 100."),
        Kind::Count => num(1, 10, "Enter a whole number from 1 to 10."),
        Kind::HttpStatus => num(100, 599, "Enter an HTTP status from 100 to 599."),
        Kind::Retries => num(0, 10, "Enter a whole number from 0 to 10."),
        Kind::Port => num(1, 65535, "Enter a port from 1 to 65535."),
        Kind::Days => num(1, 365, "Enter a whole number of days from 1 to 365."),
        Kind::Failures => num(1, 10000, "Enter a whole number from 1 to 10000."),
        Kind::Mount => {
            if v == "all" || (v.starts_with('/') && !v.contains(char::is_whitespace)) { Ok(v.to_owned()) } else { Err("Use all, or an absolute path like /var.".into()) }
        }
        Kind::Service => {
            if v.chars().all(|c| c.is_ascii_alphanumeric() || "@._:-".contains(c)) { Ok(v.to_owned()) } else { Err("Use the unit name, like nginx or nginx.service.".into()) }
        }
        Kind::Url => {
            let l = v.to_lowercase();
            let rest = l.strip_prefix("https://").or_else(|| l.strip_prefix("http://"));
            match rest {
                Some(r) if !v.contains(char::is_whitespace) && r.split(['/', '?', '#']).next().is_some_and(|h| !h.is_empty()) => Ok(v.to_owned()),
                _ => Err("Enter a full URL that starts with http:// or https://.".into()),
            }
        }
        Kind::Host => {
            if v.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-') { Ok(v.to_owned()) } else { Err("Enter a host name like example.com, without https:// or a path.".into()) }
        }
        Kind::YesNo => {
            if v == "yes" || v == "no" { Ok(v.to_owned()) } else { Err("Pick yes or no.".into()) }
        }
    }
}

/// Normalises a key field so near-identical alerts are caught as duplicates.
fn norm_key(name: &str, v: &str) -> String {
    let v = v.trim();
    match name {
        "serviceName" => {
            let l = v.to_lowercase();
            l.strip_suffix(".service").unwrap_or(&l).to_owned()
        }
        "hostname" => v.to_lowercase(),
        "mountPath" => {
            if v == "all" {
                return "all".into();
            }
            let t = v.trim_end_matches('/');
            if t.is_empty() { "/".into() } else { t.to_owned() }
        }
        "url" => {
            let t = v.trim_end_matches('/');
            match t.find("://") {
                Some(i) => {
                    let after = &t[i + 3..];
                    let host_end = after.find(['/', '?', '#']).unwrap_or(after.len());
                    format!("{}{}{}", t[..i + 3].to_lowercase(), after[..host_end].to_lowercase(), &after[host_end..])
                }
                None => t.to_owned(),
            }
        }
        _ => v.trim_start_matches('0').to_owned(),
    }
}

/// Another rule of the same template that watches the same thing.
pub fn duplicate_of<'a>(rules: &'a [Rule], tpl: &Template, params: &BTreeMap<String, String>, except: Option<Uuid>) -> Option<&'a Rule> {
    if tpl.keys.is_empty() {
        return rules.iter().find(|r| r.template == tpl.id && Some(r.id) != except);
    }
    rules.iter().find(|r| {
        r.template == tpl.id
            && Some(r.id) != except
            && tpl.keys.iter().all(|k| {
                let a = norm_key(k, r.param(k));
                let b = norm_key(k, params.get(*k).map(|s| s.as_str()).unwrap_or(""));
                a == b || (*k == "mountPath" && (a == "all" || b == "all"))
            })
    })
}

pub fn repeatable(tpl: &Template) -> bool {
    !tpl.keys.is_empty()
}

// ---------------------------------------------------------------- rules

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuleState {
    /// ok | pending | alert | event | setup
    pub status: String,
    pub count: u32,
    pub since: i64,
    pub last: i64,
    pub cursor: String,
    pub last_check: i64,
    pub last_summary: String,
    pub last_error: String,
    pub last_fired: i64,
    pub delivery_failed: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rule {
    pub id: Uuid,
    pub template: String,
    #[serde(default)]
    pub params: BTreeMap<String, String>,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub channels: Vec<Uuid>,
    pub interval: u32,
    #[serde(default = "yes")]
    pub notify_mac: bool,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub state: RuleState,
}

fn yes() -> bool {
    true
}

impl Rule {
    pub fn new(tpl: &Template) -> Rule {
        Rule {
            id: Uuid::new_v4(),
            template: tpl.id.into(),
            params: tpl.params.iter().map(|p| (p.name.to_owned(), p.default.to_owned())).collect(),
            enabled: true,
            channels: vec![],
            interval: tpl.interval,
            notify_mac: true,
            created_at: store::now(),
            updated_at: store::now(),
            state: RuleState::default(),
        }
    }

    pub fn tpl(&self) -> Option<&'static Template> {
        template(&self.template)
    }

    pub fn param(&self, name: &str) -> &str {
        self.params.get(name).map(|s| s.as_str()).unwrap_or_else(|| self.tpl().and_then(|t| t.params.iter().find(|p| p.name == name)).map(|p| p.default).unwrap_or(""))
    }

    fn num(&self, name: &str) -> i64 {
        self.param(name).trim().parse().unwrap_or(0)
    }

    pub fn label(&self) -> String {
        let name = self.tpl().map(|t| t.name).unwrap_or("Alert");
        match chip(&self.template, &self.params) {
            Some(c) => format!("{name} · {c}"),
            None => name.to_owned(),
        }
    }
}

/// The short "which one" text (spec §5.8 chip).
pub fn chip(tpl: &str, params: &BTreeMap<String, String>) -> Option<String> {
    let g = |k: &str| params.get(k).map(|s| s.trim().to_owned()).unwrap_or_default();
    match tpl {
        "cpu-usage" | "memory-usage" | "swap-usage" | "inode-usage" => Some(format!("{}%", g("thresholdPercent"))),
        "disk-usage" => Some(format!("{} · {}%", if g("mountPath").is_empty() { "all".into() } else { g("mountPath") }, g("thresholdPercent"))),
        "service-down" => Some(g("serviceName")).filter(|s| !s.is_empty()),
        "website-down" => Some(g("url")).filter(|s| !s.is_empty()),
        "ssl-expiry" => {
            let h = g("hostname");
            if h.is_empty() {
                None
            } else if g("port") != "443" && !g("port").is_empty() {
                Some(format!("{h}:{}", g("port")))
            } else {
                Some(h)
            }
        }
        "ssh-brute-force" => Some(format!("{}+ logins", g("maxFailures"))),
        _ => None,
    }
}

/// "Watching for" line (spec §5.8).
pub fn watching(rule: &Rule) -> String {
    let g = |k: &str| rule.param(k).to_owned();
    match rule.template.as_str() {
        "cpu-usage" => format!("CPU above {}% for {} checks", g("thresholdPercent"), g("sustainedChecks")),
        "memory-usage" => format!("Memory above {}% for {} checks", g("thresholdPercent"), g("sustainedChecks")),
        "swap-usage" => format!("Swap above {}% for {} checks", g("thresholdPercent"), g("sustainedChecks")),
        "oom-kill" => "Any process the kernel kills for memory".into(),
        "disk-usage" => format!("Disk above {}% on {}", g("thresholdPercent"), if g("mountPath") == "all" { "every mount".into() } else { g("mountPath") }),
        "inode-usage" => format!("Inodes above {}%", g("thresholdPercent")),
        "service-down" => format!("{} not running{}", g("serviceName"), if g("autoRestart") == "yes" { ", restarts it" } else { "" }),
        "failed-units" => "Any systemd unit in the failed state".into(),
        "backup-late" => "Any backup that fails or does not run on time".into(),
        "server-reboot" => "Every boot of this server".into(),
        "website-down" => format!("{} must return {}", g("url"), g("expectedStatus")),
        "ssl-expiry" => format!("{}, first warning {} days before", g("hostname"), g("warningDays")),
        "ssh-brute-force" => format!("More than {} failed SSH logins between checks", g("maxFailures")),
        _ => String::new(),
    }
}

/// When the alert fires, in words (spec "Checks" window text).
pub fn window_text(rule: &Rule) -> String {
    let checks = rule.num("sustainedChecks");
    if checks >= 1 && rule.interval < 60 {
        return format!("Alerts once it stays above the limit for about {} minutes.", checks * rule.interval as i64);
    }
    let g = |k: &str| rule.param(k).to_owned();
    match rule.template.as_str() {
        "oom-kill" => "Alerts on the first check after the kernel kills a process.".into(),
        "inode-usage" => "Alerts on the first check above the limit, on any filesystem.".into(),
        "service-down" => format!("Alerts on the first check that finds it stopped{}.", if g("autoRestart") == "yes" { ", and tries to restart it" } else { "" }),
        "failed-units" => "Alerts when a unit fails, and again when another one fails.".into(),
        "backup-late" => "Alerts on the first check after a backup fails or becomes late, and again when another one does.".into(),
        "server-reboot" => "Alerts once after each boot.".into(),
        "website-down" => {
            let r = rule.num("retries");
            format!("Alerts when the URL still fails after {r} {}, 5 seconds apart.", if r == 1 { "retry" } else { "retries" })
        }
        "ssl-expiry" => format!("Warns {} days before expiry, then at 7, 3 and 1 days, and once it has expired.", g("warningDays")),
        "ssh-brute-force" => format!("Alerts when a check finds more than {} failed logins since the one before.", g("maxFailures")),
        _ => "Alerts on the first check above the limit.".into(),
    }
}

/// "What the message looks like" (spec §5.8 sample).
pub fn sample(rule: &Rule, server: &str) -> String {
    let tpl = rule.tpl().map(|t| t.name).unwrap_or("Alert");
    let t = rule.num("thresholdPercent");
    let l = (t + 7).min(100);
    let g = |k: &str, d: &str| {
        let v = rule.param(k).trim().to_owned();
        if v.is_empty() { d.to_owned() } else { v }
    };
    let body = match rule.template.as_str() {
        "cpu-usage" => format!("CPU at {l}% (limit {t}%)\nLoad average and the top processes follow."),
        "memory-usage" => format!("Memory at {l}% used (limit {t}%)\nSwap use and the biggest processes follow."),
        "swap-usage" => format!("Swap at {l}% used (limit {t}%)\nThe processes using the most swap follow."),
        "oom-kill" => "The kernel killed node (pid 4121) because memory ran out\nThe kernel log lines follow.".into(),
        "disk-usage" => {
            let m = g("mountPath", "/");
            format!("Disk {} at {l}% (limit {t}%), 4 GiB free\nThe largest folders follow.", if m == "all" { "/" } else { &m })
        }
        "inode-usage" => format!("Inodes on / at {l}% used (limit {t}%)\nThe folders holding the most files follow."),
        "service-down" => format!(
            "{} is not running (state: failed){}\nIts last log lines follow.",
            g("serviceName", "nginx"),
            if rule.param("autoRestart") == "yes" { ", restarted automatically and now running" } else { "" }
        ),
        "failed-units" => "1 systemd unit failed: backup.service\nIts last log lines follow.".into(),
        "backup-late" => "Backup pgdata failed at 2026-10-28 03:00 UTC.\nBackup site-files is late. The last good backup is from 2026-10-26 03:00 UTC.".into(),
        "server-reboot" => "The server booted 2 minutes ago\nThe previous boot's last log lines follow.".into(),
        "website-down" => format!("{} returned 503 (expected {})\nAttempts: {}, 5 s apart.", g("url", "https://example.com/health"), g("expectedStatus", "200"), rule.num("retries") + 1),
        "ssl-expiry" => format!("The certificate for {} expires in {} days\nIts issuer and expiry date follow.", g("hostname", "example.com"), g("warningDays", "14")),
        "ssh-brute-force" => {
            let m = rule.num("maxFailures");
            format!("{} failed SSH logins since the last check (limit {m})\nThe top source IPs follow.", m + 12)
        }
        _ => String::new(),
    };
    format!("{tpl}: Alert on {server}\n{body}")
}

// ---------------------------------------------------------------- probes

const PRELUDE: &str = r#"echo "@@NOW $(date +%s)"
journal_readable() {
  command -v journalctl >/dev/null 2>&1 || return 1
  j_probe=$(journalctl -n 1 -q --no-pager "$@" 2>&1) || return 1
  case "$j_probe" in *'insufficient permissions'*|*'No journal files'*|*'not seeing messages'*) return 1 ;; esac
  return 0
}
hint="run the check with sudo, or add $(id -un 2>/dev/null || printf 'this user') to the adm and systemd-journal groups"
"#;

/// What every Alerts page needs to know about the server (read-only).
pub const CAPS: &str = r#"echo "@@NOW $(date +%s)"
echo "@@USER $(id -un) $(id -u)"
command -v systemctl >/dev/null 2>&1 && echo "@@SYSTEMD"
command -v curl >/dev/null 2>&1 && echo "@@CURL"
command -v openssl >/dev/null 2>&1 && echo "@@OPENSSL"
if command -v journalctl >/dev/null 2>&1; then p=$(journalctl -n 1 -q --no-pager 2>&1) && case "$p" in *'insufficient permissions'*|*'No journal files'*|*'not seeing messages'*) ;; *) echo "@@JOURNAL" ;; esac; fi"#;

/// The read-only script for one check. `cursor` is the rule's saved cursor.
pub fn probe(rule: &Rule, user: &str) -> String {
    let q = |k: &str| sh_quote(rule.param(k).trim());
    let cursor = sh_quote(&rule.state.cursor);
    let body = match rule.template.as_str() {
        "cpu-usage" => r#"[ -r /proc/stat ] || { echo "@@SETUP /proc/stat is not readable. This alert needs a Linux server"; exit 0; }
s() { awk '/^cpu /{i=$5+$6;t=0;for(k=2;k<=NF;k++)t+=$k;print t, i; exit}' /proc/stat; }
a=$(s); sleep 3; b=$(s)
echo "@@CPU $a $b"
echo "@@CORES $(grep -c '^processor' /proc/cpuinfo 2>/dev/null)"
echo "@@LOAD $(cut -d' ' -f1-3 /proc/loadavg 2>/dev/null)""#
            .to_owned(),
        "memory-usage" | "swap-usage" => r#"[ -r /proc/meminfo ] || { echo "@@SETUP /proc/meminfo is not readable. This alert needs a Linux server"; exit 0; }
awk '/^(MemTotal|MemAvailable|MemFree|Buffers|Cached|SwapTotal|SwapFree):/{sub(":","",$1);print "@@M", $1, $2}' /proc/meminfo"#
            .to_owned(),
        "oom-kill" => format!(
            r#"last={cursor}
if journal_readable -k; then
  echo "@@MODE j"
  case "$last" in j*) journalctl -k -q --no-pager --since "@${{last#j}}" 2>/dev/null | grep -i 'killed process' | tail -n 20 | sed 's/^/@@K /' ;; esac
elif dmesg >/dev/null 2>&1; then
  all=$(dmesg 2>/dev/null | grep -i 'killed process'); count=$(printf '%s' "$all" | grep -c .)
  echo "@@MODE d$count"
  case "$last" in d*) prev=${{last#d}}; case "$prev" in ''|*[!0-9]*) prev=0 ;; esac; [ "$prev" -le "$count" ] || prev=0; [ "$count" -gt "$prev" ] && printf '%s\n' "$all" | tail -n $((count - prev)) | tail -n 20 | sed 's/^/@@K /' ;; esac
else
  echo "@@SETUP Cannot read the kernel log: $hint"
fi"#
        ),
        "disk-usage" => format!(
            r#"mount_path={}
if [ "$mount_path" = all ]; then df -P 2>/dev/null; else df -P "$mount_path" 2>/dev/null; fi | awk 'NR > 1 && $1 !~ /^(tmpfs|devtmpfs|overlay|squashfs|udev|none|shm|efivarfs)$/ && $6 !~ /^\/(snap|run|dev|sys|proc)(\/|$)/ {{ gsub(/%/, "", $5); print "@@R", $5, $4, $6 }}'"#,
            q("mountPath")
        ),
        "inode-usage" => r#"df -P -i 2>/dev/null | awk 'NR > 1 && $5 ~ /^[0-9]+%$/ && $1 !~ /^(tmpfs|devtmpfs|overlay|squashfs|udev|none|shm|efivarfs)$/ && $6 !~ /^\/(snap|run|dev|sys|proc)(\/|$)/ { gsub(/%/, "", $5); print "@@R", $5, $6 }'"#.to_owned(),
        "service-down" => format!(
            r#"service={}
command -v systemctl >/dev/null 2>&1 || {{ echo "@@SETUP systemctl not found. This alert needs a systemd server"; exit 0; }}
case "$(systemctl show -p LoadState "$service" 2>/dev/null)" in *not-found*|'') echo "@@SETUP No systemd service named $service on this server"; exit 0 ;; esac
echo "@@STATE $(systemctl is-active "$service" 2>/dev/null)""#,
            q("serviceName")
        ),
        "failed-units" => r#"command -v systemctl >/dev/null 2>&1 || { echo "@@SETUP systemctl not found. This alert needs a systemd server"; exit 0; }
systemctl list-units --state=failed --no-legend --plain 2>/dev/null | awk '$1 != "" { print "@@U", $1 }'"#.to_owned(),
        "server-reboot" => r#"echo "@@BTIME $(awk '/^btime/ { print $2 }' /proc/stat 2>/dev/null)""#.to_owned(),
        "website-down" => format!(
            r#"url={}; expected={}; retries={}
command -v curl >/dev/null 2>&1 || {{ echo "@@SETUP curl is not installed on this server"; exit 0; }}
attempt=0
while :; do
  attempt=$((attempt + 1))
  out=$(curl --silent --show-error --location --output /dev/null --max-time 20 --write-out 'RIGSW %{{http_code}} %{{time_total}}' -- "$url" 2>&1)
  code=$(printf '%s' "$out" | sed -n 's/.*RIGSW \([0-9]*\) .*/\1/p')
  [ "$code" = "$expected" ] && break
  [ "$attempt" -gt "$retries" ] && break
  sleep 5
done
printf '%s\n' "$out" | grep 'RIGSW' | sed 's/.*RIGSW/@@W/'
echo "@@ATTEMPTS $attempt"
printf '%s\n' "$out" | sed 's/RIGSW.*//' | grep . | head -c 300 | sed 's/^/@@ERR /'"#,
            q("url"),
            q("expectedStatus"),
            q("retries")
        ),
        "ssl-expiry" => format!(
            r#"host={}; port={}
command -v openssl >/dev/null 2>&1 || {{ echo "@@SETUP openssl is not installed on this server"; exit 0; }}
t=""; command -v timeout >/dev/null 2>&1 && t="timeout 20"
cert=$($t openssl s_client -connect "$host:$port" -servername "$host" </dev/null 2>/dev/null | openssl x509 -outform PEM 2>/dev/null)
if [ -z "$cert" ]; then echo "@@NOCERT"; exit 0; fi
e=$(printf '%s\n' "$cert" | openssl x509 -noout -enddate | cut -d= -f2-)
echo "@@END $(date -d "$e" +%s 2>/dev/null || echo x) $e"
echo "@@ISSUER $(printf '%s\n' "$cert" | openssl x509 -noout -issuer | sed 's/^issuer= *//')""#,
            q("hostname"),
            q("port")
        ),
        "ssh-brute-force" => format!(
            r#"last={cursor}
pattern='Failed password|Failed publickey|Invalid user|authentication failure|maximum authentication attempts'
top() {{ grep -oE 'from [0-9a-fA-F:.]+' | awk '{{ print $2 }}' | sort | uniq -c | sort -rn | head -n 5 | sed 's/^ */@@D /'; }}
if journal_readable _COMM=sshd; then
  echo "@@MODE j"
  case "$last" in j*) f=$(journalctl _COMM=sshd _COMM=sshd-session -q --no-pager --since "@${{last#j}}" 2>/dev/null | grep -E "$pattern"); echo "@@COUNT $(printf '%s' "$f" | grep -c .)"; printf '%s\n' "$f" | top ;; esac
else
  file=""
  for c in /var/log/auth.log /var/log/secure; do [ -r "$c" ] && file=$c && break; done
  [ -n "$file" ] || {{ echo "@@SETUP Cannot read SSH logs: $hint"; exit 0; }}
  lines=$(wc -l < "$file" | tr -d ' ')
  echo "@@MODE f$lines"
  case "$last" in f*) set -- ${{last#f}}; prev=${{1:-0}}; case "$prev" in ''|*[!0-9]*) prev=0 ;; esac; [ "$prev" -le "$lines" ] || prev=0
    f=$(tail -n $((lines - prev)) "$file" | grep -E "$pattern"); echo "@@COUNT $(printf '%s' "$f" | grep -c .)"; printf '%s\n' "$f" | top ;; esac
fi"#
        ),
        "backup-late" => format!(
            r#"uh=$(getent passwd {} 2>/dev/null | cut -d: -f6); [ -n "$uh" ] || uh="${{HOME:-/nonexistent}}"
for R in "$uh/.local/share/rigs/backups" /var/lib/rigs/backups; do
  [ -d "$R" ] || continue
  {{ [ -r "$R" ] && [ -x "$R" ]; }} || {{ echo "@@CANT $R"; continue; }}
  [ ! -e "$R/jobs" ] || {{ [ -r "$R/jobs" ] && [ -x "$R/jobs" ]; }} || {{ echo "@@CANT $R/jobs"; continue; }}
  for f in "$R"/jobs/*/job.json; do
    [ -f "$f" ] || continue
    [ -r "$f" ] || {{ echo "@@CANT $f"; continue; }}
    id=$(basename "$(dirname "$f")")
    echo "@@JOB $id $(base64 < "$f" | tr -d '\n')"
    s="$R/status/$id.last.json"
    if [ -e "$s" ]; then if [ -r "$s" ]; then echo "@@LAST $id $(base64 < "$s" | tr -d '\n')"; else echo "@@CANT $s"; fi; fi
    [ -e "$R/jobs/$id/current" ] && echo "@@CUR $id"
  done
done"#,
            sh_quote(user)
        ),
        _ => r#"echo "@@SETUP This alert is not known to this version of Rigs""#.to_owned(),
    };
    format!("{PRELUDE}{body}\n")
}

/// Heavier read-only detail commands, run only when an alert is sent.
fn details_script(rule: &Rule, hint: &str) -> Option<String> {
    let h = sh_quote(hint);
    let t = r#"t=""; command -v timeout >/dev/null 2>&1 && t="timeout 30""#;
    Some(match rule.template.as_str() {
        "cpu-usage" => "echo 'Top processes by CPU:'; ps -eo pid,pcpu,pmem,comm --sort=-pcpu 2>/dev/null | head -n 6".into(),
        "memory-usage" => r#"awk '/^(SwapTotal|SwapFree):/ { v[$1] = $2 } END { if (v["SwapTotal:"] > 0) printf "Swap used: %d of %d MiB\n", (v["SwapTotal:"] - v["SwapFree:"]) / 1024, v["SwapTotal:"] / 1024; else print "Swap: none configured" }' /proc/meminfo
echo 'Top processes by memory:'
ps -eo pid,rss,pmem,comm --sort=-rss 2>/dev/null | head -n 6 | awk 'NR == 1 { print "  PID   MiB %MEM COMMAND"; next } { printf "%5s %5d %4s %s\n", $1, $2 / 1024, $3, $4 }'"#
            .into(),
        "swap-usage" => r#"echo 'Top processes in swap:'
for f in /proc/[0-9]*/status; do awk '/^Name:/ { n = $2 } /^VmSwap:/ { if ($2 > 0) print $2, n }' "$f" 2>/dev/null; done | sort -rn | head -n 5 | awk '{ printf "  %6d MiB  %s\n", $1 / 1024, $2 }'"#
            .into(),
        "disk-usage" if !hint.is_empty() => format!("{t}\nprintf 'Largest folders on %s:\\n' {h}\n$t du -x -k -d 1 {h} 2>/dev/null | sort -rn | sed -n '2,6p' | awk '{{ printf \"  %6.1f GiB  %s\\n\", $1 / 1048576, $2 }}'"),
        "inode-usage" if !hint.is_empty() => format!("{t}\nprintf 'Folders holding the most files on %s:\\n' {h}\n$t find {h} -xdev -type f 2>/dev/null | awk -F/ 'NF > 3 {{ print \"/\" $2 \"/\" $3 }}' | sort | uniq -c | sort -rn | head -n 5"),
        "service-down" => {
            let s = sh_quote(rule.param("serviceName").trim());
            format!("printf 'Last log lines for %s:\\n' {s}\njournalctl -u {s} -n 10 -q --no-pager 2>/dev/null || systemctl status {s} -n 10 --no-pager 2>/dev/null | tail -n 10")
        }
        "failed-units" if !hint.is_empty() => format!("for unit in {hint}; do printf '%s: %s\\n' \"$unit\" \"$(journalctl -u \"$unit\" -n 1 -q --no-pager 2>/dev/null | cut -c1-200)\"; done"),
        "server-reboot" => "journalctl -b -1 -n 5 -q --no-pager 2>/dev/null | cut -c1-200 | sed '1i Last lines before the reboot:'".into(),
        _ => return None,
    })
}

// ---------------------------------------------------------------- evaluation

#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    Bad(String),
    Ok(String),
    Event(String),
    Quiet(String),
    Setup(String),
}

impl Verdict {
    pub fn text(&self) -> &str {
        match self {
            Verdict::Bad(s) | Verdict::Ok(s) | Verdict::Event(s) | Verdict::Quiet(s) | Verdict::Setup(s) => s,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fire {
    Alert,
    Still,
    Recovered,
    Setup,
    Test,
}

impl Fire {
    pub fn key(self) -> &'static str {
        match self {
            Fire::Alert => "alert",
            Fire::Still => "still",
            Fire::Recovered => "recovered",
            Fire::Setup => "setup",
            Fire::Test => "test",
        }
    }
    pub fn status(self) -> &'static str {
        match self {
            Fire::Alert => "Alert",
            Fire::Still => "Still a problem",
            Fire::Recovered => "Recovered",
            Fire::Setup => "Check can't run",
            Fire::Test => "Test",
        }
    }
    pub fn color(self) -> &'static str {
        match self {
            Fire::Alert => "#ef4444",
            Fire::Still => "#f59e0b",
            Fire::Recovered => "#35b729",
            Fire::Setup => "#9ca3af",
            Fire::Test => "#3b82f6",
        }
    }
}

struct Out {
    map: HashMap<String, Vec<String>>,
}

impl Out {
    fn parse(stdout: &str) -> Out {
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        for line in stdout.lines() {
            let Some(rest) = line.trim_end().strip_prefix("@@") else { continue };
            let (k, v) = rest.split_once(' ').unwrap_or((rest, ""));
            map.entry(k.to_owned()).or_default().push(v.to_owned());
        }
        Out { map }
    }
    fn one(&self, k: &str) -> Option<&str> {
        self.map.get(k).and_then(|v| v.first()).map(|s| s.as_str())
    }
    fn all(&self, k: &str) -> &[String] {
        self.map.get(k).map(|v| v.as_slice()).unwrap_or(&[])
    }
    fn has(&self, k: &str) -> bool {
        self.map.contains_key(k)
    }
}

fn whole(s: &str) -> Option<i64> {
    let s = s.trim();
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().ok()).flatten()
}

fn to_epoch(v: &serde_json::Value) -> Option<i64> {
    match v {
        serde_json::Value::Number(n) => n.as_i64().map(|n| if n > 99_999_999_999 { n / 1000 } else { n }),
        serde_json::Value::String(s) if !s.is_empty() => whole(s).map(|n| if s.len() > 11 { n / 1000 } else { n }).or_else(|| s.parse::<jiff::Timestamp>().ok().map(|t| t.as_second())),
        _ => None,
    }
}

fn fmt_time(epoch: Option<i64>) -> String {
    match epoch.and_then(|e| jiff::Timestamp::from_second(e).ok()) {
        Some(t) => t.strftime("%Y-%m-%d %H:%M UTC").to_string(),
        None => "an unknown time".into(),
    }
}

/// Turns a probe's output into a verdict. Updates `st.cursor` (and, for checks
/// where a new set of problems is a new incident, `st.status`). `details`
/// collects lines for the message; `hint` feeds the details script.
pub fn evaluate(rule: &Rule, st: &mut RuleState, stdout: &str, details: &mut Vec<String>, hint: &mut String) -> Verdict {
    let o = Out::parse(stdout);
    if let Some(s) = o.one("SETUP") {
        return Verdict::Setup(s.to_owned());
    }
    let now = o.one("NOW").and_then(whole).unwrap_or_else(store::now);
    let thr = rule.num("thresholdPercent");
    match rule.template.as_str() {
        "cpu-usage" => {
            let n: Vec<i64> = o.one("CPU").unwrap_or("").split_whitespace().filter_map(whole).collect();
            if n.len() != 4 || n[2] <= n[0] {
                return Verdict::Setup("Could not sample CPU time from /proc/stat".into());
            }
            let (dt, di) = (n[2] - n[0], n[3] - n[1]);
            let usage = 100 * (dt - di) / dt;
            details.push(format!("Load average (1, 5, 15 min): {} on {} cores", o.one("LOAD").unwrap_or("?"), o.one("CORES").unwrap_or("?")));
            let s = format!("CPU at {usage}% (limit {thr}%)");
            if usage >= thr { Verdict::Bad(s) } else { Verdict::Ok(s) }
        }
        "memory-usage" | "swap-usage" => {
            let m: HashMap<&str, i64> = o.all("M").iter().filter_map(|l| l.split_once(' ')).filter_map(|(k, v)| Some((k, whole(v)?))).collect();
            if rule.template == "memory-usage" {
                let total = *m.get("MemTotal").unwrap_or(&0);
                if total <= 0 {
                    return Verdict::Setup("Could not read MemTotal from /proc/meminfo".into());
                }
                let avail = m.get("MemAvailable").copied().unwrap_or_else(|| m.get("MemFree").unwrap_or(&0) + m.get("Buffers").unwrap_or(&0) + m.get("Cached").unwrap_or(&0));
                let used = total - avail;
                let usage = 100 * used / total;
                let s = format!("Memory at {usage}% used (limit {thr}%): {} of {} MiB", used / 1024, total / 1024);
                if usage >= thr { Verdict::Bad(s) } else { Verdict::Ok(s) }
            } else {
                let total = *m.get("SwapTotal").unwrap_or(&0);
                if total <= 0 {
                    return Verdict::Ok("No swap configured on this server".into());
                }
                let used = total - m.get("SwapFree").unwrap_or(&0);
                let usage = 100 * used / total;
                let s = format!("Swap at {usage}% used (limit {thr}%): {} of {} MiB", used / 1024, total / 1024);
                if usage >= thr { Verdict::Bad(s) } else { Verdict::Ok(s) }
            }
        }
        "oom-kill" => {
            let mode = o.one("MODE").unwrap_or("");
            let prev = std::mem::take(&mut st.cursor);
            if mode == "j" {
                st.cursor = format!("j{now}");
                if !prev.starts_with('j') {
                    return Verdict::Quiet("Watching the kernel log for out-of-memory kills from now on".into());
                }
            } else {
                st.cursor = mode.to_owned();
                if !prev.starts_with('d') {
                    return Verdict::Quiet("Watching dmesg for out-of-memory kills from now on".into());
                }
            }
            let kills = o.all("K");
            if kills.is_empty() {
                return Verdict::Quiet("No out-of-memory kills since the last check".into());
            }
            let re = regex::Regex::new(r"[Kk]illed process \d+ \(([^)]*)\)").unwrap();
            let mut victims: Vec<String> = kills.iter().filter_map(|k| re.captures(k).map(|c| c[1].to_owned())).collect();
            victims.sort();
            victims.dedup();
            details.push("Kernel log:".into());
            details.extend(kills.iter().rev().take(5).rev().cloned());
            Verdict::Event(format!("Out-of-memory killer stopped {} process(es): {}", kills.len(), if victims.is_empty() { "unknown".into() } else { victims.join(" ") }))
        }
        "disk-usage" => {
            let rows: Vec<(i64, i64, String)> = o
                .all("R")
                .iter()
                .filter_map(|l| {
                    let mut it = l.splitn(3, ' ');
                    Some((whole(it.next()?)?, whole(it.next()?)?, it.next()?.to_owned()))
                })
                .collect();
            let Some(worst) = rows.iter().max_by_key(|r| r.0).cloned() else {
                return Verdict::Setup(format!("Could not read disk usage for: {}", rule.param("mountPath")));
            };
            let over: Vec<String> = rows.iter().filter(|r| r.0 >= thr).map(|r| format!("  {} at {}% ({:.1} GiB free)", r.2, r.0, r.1 as f64 / 1048576.)).collect();
            if !over.is_empty() {
                details.push(format!("Filesystems over {thr}%:"));
                details.extend(over);
            }
            *hint = worst.2.clone();
            let s = format!("Disk {} at {}% (limit {thr}%), {} GiB free", worst.2, worst.0, worst.1 / 1048576);
            if worst.0 >= thr { Verdict::Bad(s) } else { Verdict::Ok(s) }
        }
        "inode-usage" => {
            let rows: Vec<(i64, String)> = o.all("R").iter().filter_map(|l| l.split_once(' ').and_then(|(a, b)| Some((whole(a)?, b.to_owned())))).collect();
            let Some(worst) = rows.iter().max_by_key(|r| r.0).cloned() else {
                return Verdict::Ok("No filesystem reports inode usage".into());
            };
            let over: Vec<String> = rows.iter().filter(|r| r.0 >= thr).map(|r| format!("  {} at {}%", r.1, r.0)).collect();
            if !over.is_empty() {
                details.push(format!("Filesystems over {thr}% inodes used:"));
                details.extend(over);
            }
            *hint = worst.1.clone();
            let s = format!("Inodes on {} at {}% used (limit {thr}%)", worst.1, worst.0);
            if worst.0 >= thr { Verdict::Bad(s) } else { Verdict::Ok(s) }
        }
        "service-down" => {
            let svc = rule.param("serviceName").trim().to_owned();
            let state = o.one("STATE").unwrap_or("").trim().to_owned();
            if state == "active" {
                return Verdict::Ok(format!("{svc} is running"));
            }
            let note = match o.one("RESTART") {
                Some("active") => ", restarted automatically and now running".to_owned(),
                Some("nosudo") => ", auto-restart skipped: needs sudo".to_owned(),
                Some(_) => ", auto-restart did not bring it back".to_owned(),
                None => String::new(),
            };
            Verdict::Bad(format!("{svc} is {}{note}", if state.is_empty() { "unknown" } else { &state }))
        }
        "failed-units" => {
            let mut units: Vec<String> = o.all("U").to_vec();
            units.sort();
            let names = units.join(" ");
            let previous = std::mem::replace(&mut st.cursor, names.clone());
            if units.is_empty() {
                return Verdict::Ok("No failed systemd units".into());
            }
            if st.status == "alert" && names != previous {
                st.status = "ok".into();
            }
            *hint = units.iter().map(|u| sh_quote(u)).collect::<Vec<_>>().join(" ");
            Verdict::Bad(format!("{} failed systemd unit(s): {names}", units.len()))
        }
        "server-reboot" => {
            let Some(boot) = o.one("BTIME").and_then(whole) else {
                return Verdict::Setup("Could not read the boot time from /proc/stat. This alert needs a Linux server".into());
            };
            let previous = std::mem::replace(&mut st.cursor, boot.to_string());
            let Some(prev) = whole(&previous) else {
                return Verdict::Quiet("Recorded the current boot time, watching for reboots from now on".into());
            };
            if boot - prev <= 60 {
                return Verdict::Quiet("No reboot since the last check".into());
            }
            details.push(format!("Up for {} min", (now - boot) / 60));
            Verdict::Event(format!("Server rebooted at {}", fmt_time(Some(boot))))
        }
        "website-down" => {
            let url = rule.param("url").trim().to_owned();
            let expected = rule.param("expectedStatus").trim().to_owned();
            let w = o.one("W").unwrap_or("");
            let (code, secs) = w.split_once(' ').unwrap_or((w, ""));
            if !code.is_empty() && code == expected {
                return Verdict::Ok(format!("{url} returned {code} in {secs}s"));
            }
            details.push(format!("Attempts: {}, 5 s apart", o.one("ATTEMPTS").unwrap_or("?")));
            let err = o.all("ERR").join(" ");
            if !err.trim().is_empty() {
                details.push(format!("Error: {}", err.trim()));
            }
            Verdict::Bad(format!("{url} returned {} (expected {expected})", if code.is_empty() || code == "000" { "no response" } else { code }))
        }
        "ssl-expiry" => {
            let host = rule.param("hostname").trim().to_owned();
            let port = rule.param("port").trim().to_owned();
            let warning = rule.num("warningDays").max(1);
            if o.has("NOCERT") {
                return Verdict::Bad(format!("Could not read a TLS certificate from {host}:{port}"));
            }
            let end = o.one("END").unwrap_or("");
            let (epoch, text) = end.split_once(' ').unwrap_or((end, ""));
            let Some(epoch) = whole(epoch) else {
                return Verdict::Setup(format!("Could not read the certificate expiry date for {host}"));
            };
            let left = epoch - now;
            let days_left = left.div_euclid(86400);
            let stage = [0, 1, 3, 7, warning].into_iter().find(|d| *d <= warning && left <= d * 86400);
            details.push(format!("Expires: {text}"));
            details.push(format!("Issuer: {}", o.one("ISSUER").unwrap_or("?")));
            let Some(stage) = stage else {
                st.cursor.clear();
                details.clear();
                return Verdict::Ok(format!("Certificate for {host} valid until {text} ({days_left} days left)"));
            };
            if st.cursor != stage.to_string() {
                st.status = "ok".into();
            }
            st.cursor = stage.to_string();
            details.push("Renew it (for example: certbot renew) and reload the web server.".into());
            if stage == 0 { Verdict::Bad(format!("Certificate for {host} has EXPIRED ({text})")) } else { Verdict::Bad(format!("Certificate for {host} expires in {days_left} days")) }
        }
        "ssh-brute-force" => {
            let max = rule.num("maxFailures");
            let mode = o.one("MODE").unwrap_or("");
            let prev = std::mem::take(&mut st.cursor);
            let (prev_mode_ok, prev_time) = if mode == "j" {
                st.cursor = format!("j{now}");
                (prev.starts_with('j'), whole(prev.trim_start_matches('j')).unwrap_or(now))
            } else {
                let lines = mode.trim_start_matches('f');
                st.cursor = format!("f{lines} {now}");
                (prev.starts_with('f'), prev.split_whitespace().nth(1).and_then(whole).unwrap_or(now))
            };
            if !prev_mode_ok {
                return Verdict::Quiet("Watching SSH logins from now on".into());
            }
            let window = (now - prev_time).max(0) / 60;
            let count = o.one("COUNT").and_then(whole).unwrap_or(0);
            let s = format!("{count} failed SSH logins in the last {window} min (limit {max})");
            if count < max {
                return Verdict::Quiet(s);
            }
            details.push("Top source IPs:".into());
            details.extend(o.all("D").iter().map(|l| format!("  {}", l.trim())));
            Verdict::Event(s)
        }
        "backup-late" => {
            if let Some(c) = o.one("CANT") {
                return Verdict::Setup(format!("The alert cannot read the backup status ({c}). Rigs reads it with sudo when it can."));
            }
            let b64 = |s: &str| -> Option<serde_json::Value> {
                use base64::Engine;
                let bytes = base64::engine::general_purpose::STANDARD.decode(s.trim()).ok()?;
                serde_json::from_slice(&bytes).ok()
            };
            let lasts: HashMap<String, serde_json::Value> = o.all("LAST").iter().filter_map(|l| l.split_once(' ').and_then(|(id, d)| Some((id.to_owned(), b64(d)?)))).collect();
            let running: HashSet<&str> = o.all("CUR").iter().map(|s| s.as_str()).collect();
            let mut names: HashMap<String, String> = HashMap::new();
            let mut keys: Vec<String> = vec![];
            let mut lines: Vec<String> = vec![];
            for l in o.all("JOB") {
                let Some((id, d)) = l.split_once(' ') else { continue };
                let Some(j) = b64(d) else { continue };
                let s = |v: &serde_json::Value| v.as_str().unwrap_or("").to_owned();
                let mut name = s(&j["name"]);
                if name.is_empty() {
                    name = s(&j["source"]["name"]);
                }
                if name.is_empty() {
                    name = s(&j["source"]["path"]);
                }
                if name.is_empty() {
                    name = id.to_owned();
                }
                names.insert(id.to_owned(), name.clone());
                if j["enabled"].as_bool() != Some(true) {
                    continue;
                }
                let last = lasts.get(id);
                let status = last.map(|l| {
                    let st = s(&l["status"]);
                    if st == "skipped" { s(&l["lastRealStatus"]) } else { st }
                });
                if matches!(status.as_deref(), Some("failed") | Some("partial")) {
                    let at = last.and_then(|l| to_epoch(&l["finishedAt"]).or_else(|| to_epoch(&l["startedAt"])));
                    keys.push(format!("{id}:failed"));
                    lines.push(format!("Backup {name} failed at {}.", fmt_time(at)));
                    continue;
                }
                let late = j["lateAfter"].as_i64().unwrap_or(0);
                if late <= 0 || running.contains(id) {
                    continue;
                }
                let good = last.and_then(|l| to_epoch(&l["lastSuccessAt"]));
                let Some(since) = good.or_else(|| to_epoch(&j["createdAt"])) else { continue };
                if now - since <= late {
                    continue;
                }
                keys.push(format!("{id}:late"));
                lines.push(match good {
                    Some(g) => format!("Backup {name} is late. The last good backup is from {}.", fmt_time(Some(g))),
                    None => format!("Backup {name} is late. There is no good backup yet."),
                });
            }
            let previous = std::mem::replace(&mut st.cursor, keys.join(" "));
            if keys.is_empty() {
                let back: Vec<String> = previous.split_whitespace().filter_map(|t| names.get(t.split(':').next().unwrap_or(""))).map(|n| format!("Backup {n} is good again.")).collect();
                return Verdict::Ok(if back.is_empty() { "No backup failed or is late.".into() } else { back.join(" ") });
            }
            let prev: HashSet<&str> = previous.split_whitespace().collect();
            if st.status == "alert" && keys.iter().any(|k| !prev.contains(k.as_str())) {
                st.status = "ok".into();
            }
            Verdict::Bad(lines.join(" "))
        }
        _ => Verdict::Setup("This alert is not known to this version of Rigs".into()),
    }
}

/// The shared state library (spec §5.9), in Rust: decides whether a verdict
/// becomes a message.
pub fn apply(st: &mut RuleState, v: &Verdict, checks: u32, remind_min: i64, now: i64) -> Option<(Fire, String)> {
    let remind = remind_min * 60;
    match v {
        Verdict::Setup(s) => {
            if st.status == "setup" {
                return None;
            }
            *st = RuleState { status: "setup".into(), last: now, cursor: std::mem::take(&mut st.cursor), ..Default::default() };
            Some((Fire::Setup, s.clone()))
        }
        Verdict::Bad(s) => {
            st.count += 1;
            if st.status != "pending" && st.status != "alert" {
                st.since = now;
            }
            if st.status == "alert" {
                if now - st.last < remind {
                    return None;
                }
                st.last = now;
                return Some((Fire::Still, format!("{s} for {} min", (now - st.since) / 60)));
            }
            if st.count < checks.max(1) {
                st.status = "pending".into();
                return None;
            }
            st.status = "alert".into();
            st.last = now;
            Some((Fire::Alert, s.clone()))
        }
        Verdict::Ok(s) => {
            let was = st.status == "alert";
            let since = st.since;
            st.status = "ok".into();
            st.count = 0;
            st.since = 0;
            st.last = 0;
            was.then(|| (Fire::Recovered, format!("{s} (was a problem for {} min)", (now - since) / 60)))
        }
        Verdict::Event(s) => {
            if st.last > 0 && now - st.last < remind {
                return None;
            }
            st.status = "event".into();
            st.since = now;
            st.last = now;
            Some((Fire::Alert, s.clone()))
        }
        Verdict::Quiet(_) => {
            if st.status == "setup" {
                st.status = "ok".into();
            }
            None
        }
    }
}

// ---------------------------------------------------------------- hub

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Event {
    pub at: i64,
    pub rule: Uuid,
    pub label: String,
    pub kind: String,
    pub text: String,
    #[serde(default)]
    pub delivered: u32,
    #[serde(default)]
    pub failed: Vec<String>,
    #[serde(default)]
    pub mac: bool,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerAlerts {
    pub rules: Vec<Rule>,
    pub events: Vec<Event>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct AlertsFile {
    servers: BTreeMap<Uuid, ServerAlerts>,
}

const FILE: &str = "alerts.json";

pub struct Hub {
    data: AlertsFile,
    channels: Vec<Channel>,
    running: HashSet<Uuid>,
    testing: HashSet<Uuid>,
    /// Set by the Overview "Set alert" buttons: (server, template) to open.
    pub pending_open: Option<(Uuid, String)>,
    _tick: Task<()>,
}

struct HubHandle(Entity<Hub>);
impl Global for HubHandle {}

/// The app-wide alert engine. Created on first use (the Alert Channels page
/// creates it at launch), it then checks every connected server's rules.
pub fn hub(cx: &mut App) -> Entity<Hub> {
    if let Some(h) = cx.try_global::<HubHandle>() {
        return h.0.clone();
    }
    let h = cx.new(Hub::new);
    cx.set_global(HubHandle(h.clone()));
    h
}

/// The live session of a connected server, and whether sudo works without asking.
fn live_session(cx: &App, sid: Uuid) -> Option<(Arc<Session>, bool)> {
    let ws = crate::model::model(cx).read(cx).workspaces.get(&sid)?.clone();
    let w = ws.read(cx);
    if w.lost {
        return None;
    }
    let s = w.session()?;
    if !s.is_alive() {
        return None;
    }
    let sudo = w.info.sudo == "yes" || s.has_sudo_password();
    Some((s, sudo))
}

impl Hub {
    fn new(cx: &mut Context<Self>) -> Self {
        let data = serde_json::from_value::<AlertsFile>(store::load_json(FILE)).unwrap_or_default();
        let tick = crate::remote::every(cx, 15, |h: &mut Hub, cx| h.tick(cx));
        Hub { data, channels: store::load_channels(), running: HashSet::new(), testing: HashSet::new(), pending_open: None, _tick: tick }
    }

    fn save(&self) {
        if let Ok(v) = serde_json::to_value(&self.data) {
            store::save_json(FILE, &v);
        }
    }

    pub fn rules(&self, sid: Uuid) -> Vec<Rule> {
        self.data.servers.get(&sid).map(|s| s.rules.clone()).unwrap_or_default()
    }

    pub fn events(&self, sid: Uuid) -> Vec<Event> {
        self.data.servers.get(&sid).map(|s| s.events.clone()).unwrap_or_default()
    }

    pub fn channels(&self) -> &[Channel] {
        &self.channels
    }

    pub fn is_running(&self, id: Uuid) -> bool {
        self.running.contains(&id)
    }

    pub fn is_testing(&self, id: Uuid) -> bool {
        self.testing.contains(&id)
    }

    pub fn any_running(&self, sid: Uuid) -> bool {
        self.data.servers.get(&sid).is_some_and(|s| s.rules.iter().any(|r| self.running.contains(&r.id)))
    }

    /// How many alerts, on any server, send to this channel.
    pub fn used_by(&self, channel: Uuid) -> usize {
        self.data.servers.values().flat_map(|s| s.rules.iter()).filter(|r| r.channels.contains(&channel)).count()
    }

    pub fn upsert_channel(&mut self, ch: Channel, cx: &mut Context<Self>) {
        match self.channels.iter_mut().find(|c| c.id == ch.id) {
            Some(c) => *c = ch,
            None => self.channels.push(ch),
        }
        store::save_channels(&self.channels);
        cx.notify();
    }

    pub fn remove_channel(&mut self, id: Uuid, cx: &mut Context<Self>) {
        self.channels.retain(|c| c.id != id);
        store::save_channels(&self.channels);
        crate::keychain::delete(&id.to_string(), "secret");
        cx.notify();
    }

    /// Adds or replaces a rule. A changed rule starts its incident state over.
    pub fn upsert(&mut self, sid: Uuid, mut rule: Rule, cx: &mut Context<Self>) {
        rule.updated_at = store::now();
        let s = self.data.servers.entry(sid).or_default();
        match s.rules.iter_mut().find(|r| r.id == rule.id) {
            Some(r) => {
                if r.params != rule.params || r.template != rule.template {
                    rule.state = RuleState::default();
                } else {
                    rule.state = r.state.clone();
                }
                if !r.enabled && rule.enabled {
                    rule.state.status = "ok".into();
                    rule.state.count = 0;
                }
                *r = rule.clone();
            }
            None => s.rules.push(rule.clone()),
        }
        self.save();
        cx.notify();
        if rule.enabled {
            self.check(sid, rule.id, false, cx);
        }
    }

    pub fn remove(&mut self, sid: Uuid, id: Uuid, cx: &mut Context<Self>) {
        if let Some(s) = self.data.servers.get_mut(&sid) {
            s.rules.retain(|r| r.id != id);
        }
        self.save();
        cx.notify();
    }

    pub fn set_enabled(&mut self, sid: Uuid, id: Uuid, on: bool, cx: &mut Context<Self>) {
        let Some(r) = self.data.servers.get_mut(&sid).and_then(|s| s.rules.iter_mut().find(|r| r.id == id)) else { return };
        r.enabled = on;
        r.updated_at = store::now();
        if on {
            r.state.status = "ok".into();
            r.state.count = 0;
            r.state.last_error.clear();
        }
        self.save();
        cx.notify();
        if on {
            self.check(sid, id, false, cx);
        }
    }

    pub fn clear_events(&mut self, sid: Uuid, cx: &mut Context<Self>) {
        if let Some(s) = self.data.servers.get_mut(&sid) {
            s.events.clear();
        }
        self.save();
        cx.notify();
    }

    /// Runs every enabled rule of `sid` now.
    pub fn check_all(&mut self, sid: Uuid, cx: &mut Context<Self>) {
        let ids: Vec<Uuid> = self.rules(sid).iter().filter(|r| r.enabled).map(|r| r.id).collect();
        for id in ids {
            self.check(sid, id, false, cx);
        }
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        let now = store::now();
        let due: Vec<(Uuid, Uuid)> = self
            .data
            .servers
            .iter()
            .flat_map(|(sid, s)| s.rules.iter().map(move |r| (*sid, r)))
            .filter(|(_, r)| r.enabled && !self.running.contains(&r.id) && now - r.state.last_check >= r.interval as i64 * 60 - 5)
            .map(|(sid, r)| (sid, r.id))
            .collect();
        for (sid, id) in due {
            if live_session(cx, sid).is_some() {
                self.check(sid, id, false, cx);
            }
        }
    }

    /// Runs one rule's check. With `test`, it always sends a message (marked
    /// as a test) with the current reading, and leaves the incident state alone.
    pub fn check(&mut self, sid: Uuid, id: Uuid, test: bool, cx: &mut Context<Self>) {
        if self.running.contains(&id) {
            return;
        }
        let Some(rule) = self.data.servers.get(&sid).and_then(|s| s.rules.iter().find(|r| r.id == id)).cloned() else { return };
        let Some((session, sudo)) = live_session(cx, sid) else {
            if test {
                crate::overlay::err(cx, "Connect to the server to run this check.");
            }
            return;
        };
        let Some(tpl) = rule.tpl() else { return };
        self.running.insert(id);
        if test {
            self.testing.insert(id);
        }
        cx.notify();
        let script = probe(&rule, &session.server.user);
        let use_sudo = tpl.needs_logs && sudo;
        let restart = rule.template == "service-down" && rule.param("autoRestart") == "yes" && !test;
        let service = rule.param("serviceName").trim().to_owned();
        let s = session.clone();
        crate::remote::run(
            cx,
            move || {
                let mut out = if use_sudo {
                    match s.exec_sudo(&script) {
                        Ok(o) if crate::sections::needs_sudo_password(&o) => s.exec_timeout(&script, Duration::from_secs(120)),
                        other => other,
                    }
                } else {
                    s.exec_timeout(&script, Duration::from_secs(120))
                }?;
                if restart && out.stdout.contains("@@STATE ") && !out.stdout.contains("@@STATE active") {
                    let q = sh_quote(&service);
                    let r = if sudo { s.exec_sudo(&format!("systemctl restart {q} >/dev/null 2>&1; sleep 3; systemctl is-active {q} 2>/dev/null")).ok() } else { None };
                    let state = r.filter(|o| !crate::sections::needs_sudo_password(o)).map(|o| o.stdout.trim().to_owned()).unwrap_or_else(|| "nosudo".into());
                    out.stdout.push_str(&format!("\n@@RESTART {state}\n"));
                }
                anyhow::Ok(out)
            },
            move |h: &mut Hub, out, cx| h.finish(sid, id, test, out, session, cx),
        )
        .detach();
    }

    fn finish(&mut self, sid: Uuid, id: Uuid, test: bool, out: anyhow::Result<crate::ssh::Output>, session: Arc<Session>, cx: &mut Context<Self>) {
        self.running.remove(&id);
        let now = store::now();
        let Some(rule) = self.data.servers.get_mut(&sid).and_then(|s| s.rules.iter_mut().find(|r| r.id == id)) else {
            self.testing.remove(&id);
            return;
        };
        let o = match out {
            Ok(o) if o.stdout.contains("@@NOW") => o,
            Ok(o) => {
                rule.state.last_check = now;
                rule.state.last_error = if o.stderr.trim().is_empty() { format!("The check printed nothing (exit {}).", o.code) } else { o.stderr.trim().chars().take(300).collect() };
                self.testing.remove(&id);
                if test {
                    crate::overlay::err(cx, format!("The check failed: {}", rule.state.last_error));
                }
                self.save();
                return;
            }
            Err(e) => {
                rule.state.last_check = now;
                rule.state.last_error = format!("{e:#}");
                self.testing.remove(&id);
                if test {
                    crate::overlay::err(cx, format!("The check failed: {e:#}"));
                }
                self.save();
                return;
            }
        };
        let tpl = rule.tpl();
        let mut details = vec![];
        let mut hint = String::new();
        let mut st = rule.state.clone();
        let verdict = evaluate(rule, &mut st, &o.stdout, &mut details, &mut hint);
        let fire = if test {
            Some((Fire::Test, verdict.text().to_owned()))
        } else {
            let checks = rule.num("sustainedChecks").max(1) as u32;
            let f = apply(&mut st, &verdict, checks, tpl.map(|t| t.remind).unwrap_or(60), now);
            st.last_check = now;
            st.last_summary = verdict.text().to_owned();
            st.last_error.clear();
            if f.is_some() {
                st.last_fired = now;
            }
            rule.state = st;
            f
        };
        if test {
            rule.state.last_summary = verdict.text().to_owned();
        }
        let rule = rule.clone();
        self.save();
        cx.notify();
        match fire {
            Some((kind, text)) => {
                let script = if matches!(kind, Fire::Alert | Fire::Still | Fire::Test) && !matches!(verdict, Verdict::Ok(_) | Verdict::Quiet(_)) { details_script(&rule, &hint) } else { None };
                self.deliver(sid, rule, kind, text, details, script, session, cx);
            }
            None => {
                self.testing.remove(&id);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn deliver(&mut self, sid: Uuid, rule: Rule, kind: Fire, text: String, mut details: Vec<String>, script: Option<String>, session: Arc<Session>, cx: &mut Context<Self>) {
        let server = session.server.clone();
        let channels: Vec<Channel> = rule.channels.iter().filter_map(|id| self.channels.iter().find(|c| c.id == *id && c.enabled)).cloned().collect();
        let mac = rule.notify_mac && crate::model::settings(cx).notifications;
        let label = rule.label();
        let title = match kind {
            Fire::Alert => format!("{label}: Alert on {}", server.name),
            Fire::Still => format!("{label}: Still a problem on {}", server.name),
            Fire::Recovered => format!("{label}: Recovered on {}", server.name),
            Fire::Setup => format!("{label}: The check can't run on {}", server.name),
            Fire::Test => format!("{label}: Test from Rigs on {}", server.name),
        };
        let (rid, text2, label2) = (rule.id, text.clone(), label.clone());
        crate::remote::run(
            cx,
            move || {
                if let Some(s) = script {
                    if let Ok(o) = session.exec_timeout(&s, Duration::from_secs(45)) {
                        details.extend(o.stdout.lines().filter(|l| !l.trim().is_empty()).map(|l| l.to_owned()));
                    }
                }
                details.truncate(30);
                let msg = crate::channels::Message {
                    title: title.clone(),
                    status: kind.status().into(),
                    alert: label,
                    summary: text,
                    details: details.join("\n"),
                    server: server.name.clone(),
                    server_ip: server.host.clone(),
                    time: jiff::Timestamp::now().to_string(),
                    color: kind.color().into(),
                };
                if mac {
                    crate::channels::notify_mac(&title, &msg.summary);
                }
                let mut ok = 0u32;
                let mut failed = vec![];
                for ch in &channels {
                    match crate::channels::deliver(ch, &msg) {
                        Ok(code) if code < 400 => ok += 1,
                        Ok(code) => failed.push(format!("{} (HTTP {code})", ch.name)),
                        Err(e) => failed.push(format!("{} ({e})", ch.name)),
                    }
                }
                (ok, failed, mac)
            },
            move |h: &mut Hub, (ok, failed, mac), cx| {
                h.testing.remove(&rid);
                if let Some(s) = h.data.servers.get_mut(&sid) {
                    if kind != Fire::Test {
                        if let Some(r) = s.rules.iter_mut().find(|r| r.id == rid) {
                            r.state.delivery_failed = failed.clone();
                        }
                    }
                    s.events.insert(0, Event { at: store::now(), rule: rid, label: label2.clone(), kind: kind.key().into(), text: text2, delivered: ok, failed: failed.clone(), mac });
                    s.events.truncate(50);
                }
                h.save();
                if kind == Fire::Test {
                    if !failed.is_empty() {
                        crate::overlay::err(cx, format!("Test alert for {label2}: {} could not be reached.", failed.join(", ")));
                    } else if ok == 0 && !mac {
                        crate::overlay::toast(cx, crate::ui::Tone::Warn, format!("{label2} has no channel to send to. Pick one in its settings."));
                    } else {
                        let mut to = vec![];
                        if ok > 0 {
                            to.push(format!("{ok} channel{}", if ok == 1 { "" } else { "s" }));
                        }
                        if mac {
                            to.push("this Mac".into());
                        }
                        crate::overlay::ok(cx, format!("Test alert sent to {}.", to.join(" and ")));
                    }
                }
            },
        )
        .detach();
    }
}

/// For the Overview "Set alert" buttons: how many alerts of `template` are on
/// this server (enabled, total) and the threshold of the first enabled one.
#[allow(dead_code)]
pub fn template_status(cx: &mut App, sid: Uuid, template_id: &str) -> (usize, usize, Option<String>) {
    let rules: Vec<Rule> = hub(cx).read(cx).rules(sid).into_iter().filter(|r| r.template == template_id).collect();
    let on: Vec<&Rule> = rules.iter().filter(|r| r.enabled).collect();
    (on.len(), rules.len(), on.first().map(|r| r.param("thresholdPercent").to_owned()))
}

/// For the Overview "Set alert" buttons: asks the Alerts section of `sid` to
/// open the set-alert dialog for `template_id` (edits the alert if there is
/// exactly one). Then select `Section::Alerts` in the workspace.
#[allow(dead_code)]
pub fn request_open(cx: &mut App, sid: Uuid, template_id: &str) {
    hub(cx).update(cx, |h, cx| {
        h.pending_open = Some((sid, template_id.to_owned()));
        cx.notify();
    });
}

#[cfg(test)]
mod tests {
    use super::{Fire, Kind, Rule, RuleState, Verdict, apply, duplicate_of, evaluate, template, validate};

    #[test]
    fn state_machine() {
        let mut st = RuleState::default();
        let bad = Verdict::Bad("CPU at 95%".into());
        assert_eq!(apply(&mut st, &bad, 2, 60, 1000), None);
        assert_eq!(st.status, "pending");
        assert_eq!(apply(&mut st, &bad, 2, 60, 1300).map(|f| f.0), Some(Fire::Alert));
        assert_eq!(apply(&mut st, &bad, 2, 60, 1600), None);
        assert_eq!(apply(&mut st, &bad, 2, 60, 1300 + 3600).map(|f| f.0), Some(Fire::Still));
        assert_eq!(apply(&mut st, &Verdict::Ok("fine".into()), 2, 60, 6000).map(|f| f.0), Some(Fire::Recovered));
        assert_eq!(apply(&mut st, &Verdict::Ok("fine".into()), 2, 60, 6300), None);
        let setup = Verdict::Setup("no tool".into());
        assert!(apply(&mut st, &setup, 1, 60, 7000).is_some());
        assert!(apply(&mut st, &setup, 1, 60, 7300).is_none());
        let ev = Verdict::Event("reboot".into());
        let mut st = RuleState::default();
        assert!(apply(&mut st, &ev, 1, 0, 100).is_some());
        assert!(apply(&mut st, &ev, 1, 0, 100).is_some());
    }

    #[test]
    fn evaluate_real_output() {
        let tpl = template("cpu-usage").unwrap();
        let rule = Rule::new(tpl);
        let mut st = RuleState::default();
        let (mut d, mut h) = (vec![], String::new());
        let out = "@@NOW 1797195073\n@@CPU 684270470 639710104 684270869 639710496\n@@CORES 2\n@@LOAD 0.08 0.14 0.20\n";
        assert_eq!(evaluate(&rule, &mut st, out, &mut d, &mut h), Verdict::Ok("CPU at 1% (limit 85%)".into()));
        let rule = Rule::new(template("disk-usage").unwrap());
        let out = "@@NOW 1\n@@R 9 138819064 /\n@@R 23 658356 /boot\n";
        let v = evaluate(&rule, &mut st, out, &mut d, &mut h);
        assert_eq!(v, Verdict::Ok("Disk /boot at 23% (limit 85%), 0 GiB free".into()));
        assert_eq!(h, "/boot");
        let rule = Rule::new(template("ssh-brute-force").unwrap());
        let mut st = RuleState::default();
        assert!(matches!(evaluate(&rule, &mut st, "@@NOW 100\n@@MODE j\n", &mut d, &mut h), Verdict::Quiet(_)));
        assert_eq!(st.cursor, "j100");
        let v = evaluate(&rule, &mut st, "@@NOW 700\n@@MODE j\n@@COUNT 29\n@@D 18 80.94.92.179\n", &mut d, &mut h);
        assert_eq!(v, Verdict::Event("29 failed SSH logins in the last 10 min (limit 20)".into()));
    }

    #[test]
    fn validation_and_duplicates() {
        assert!(validate(Kind::Percent, "0").is_err());
        assert_eq!(validate(Kind::Percent, "085").unwrap(), "85");
        assert!(validate(Kind::Url, "example.com").is_err());
        assert!(validate(Kind::Url, "https://example.com/x").is_ok());
        assert!(validate(Kind::Mount, "var").is_err());
        let tpl = template("disk-usage").unwrap();
        let mut a = Rule::new(tpl);
        a.params.insert("mountPath".into(), "/var/".into());
        let mut p = a.params.clone();
        p.insert("mountPath".into(), "all".into());
        assert!(duplicate_of(std::slice::from_ref(&a), tpl, &p, None).is_some());
        p.insert("thresholdPercent".into(), "90".into());
        assert!(duplicate_of(std::slice::from_ref(&a), tpl, &p, None).is_none());
    }
}

