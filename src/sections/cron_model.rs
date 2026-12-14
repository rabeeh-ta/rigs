//! Cron Jobs: schedules, the crontab and the shell that reads and changes it.
//!
//! Jobs Rigs manages live on the server, not on this Mac, so any Mac sees the
//! same list. Each one is a folder `~/.local/share/rigs/cron/<id>/` holding
//! `meta` (name and options), `job.sh` (the command), `run.sh` (a runner that
//! applies the time limit, skips overlapping runs and keeps logs) and the
//! run history, plus one crontab line ending in `# rigs-cron_<id>`. A paused
//! job keeps its line, commented out with `#rigs-paused# `.
//!
//! Other crontab lines are the user's own ("native"). Rigs can pause them
//! (`#rigs-off# ` in front), edit, delete or adopt them, always checking the
//! line is still exactly what was read, so a concurrent edit is never lost.
//! Backup's lines (`# rigs-job_<id>`) belong to the Backup section and are
//! only shown.

use super::backup::model::{Cron, parse_cron};
use crate::ssh::sh_quote;
use base64::Engine;
use jiff::tz::TimeZone;

pub const MARK: &str = "# rigs-cron_";
pub const PAUSED: &str = "#rigs-paused# ";
pub const OFF: &str = "#rigs-off# ";
const BACKUP_MARK: &str = "# rigs-job_";

pub fn b64(s: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(s.as_bytes())
}

pub fn unb64(s: &str) -> String {
    base64::engine::general_purpose::STANDARD.decode(s.trim()).ok().map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()
}

// ---------------------------------------------------------------- schedules

/// A schedule after macros and names are turned into numbers.
#[derive(Clone, Debug, PartialEq)]
pub enum Schedule {
    Reboot,
    Expr(String),
}

const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

fn names_to_numbers(field: &str, names: &[&str], base: usize) -> String {
    let mut out = field.to_lowercase();
    for (i, n) in names.iter().enumerate() {
        out = out.replace(n, &(i + base).to_string());
    }
    out
}

/// Turns `@daily`, `MON-FRI`, `JAN` … into the five numeric fields cron and
/// `parse_cron` understand. Errors read as plain sentences.
pub fn normalize(expr: &str) -> Result<Schedule, String> {
    let e = expr.trim();
    let macro_expr = match e.to_lowercase().as_str() {
        "@reboot" => return Ok(Schedule::Reboot),
        "@yearly" | "@annually" => Some("0 0 1 1 *"),
        "@monthly" => Some("0 0 1 * *"),
        "@weekly" => Some("0 0 * * 0"),
        "@daily" | "@midnight" => Some("0 0 * * *"),
        "@hourly" => Some("0 * * * *"),
        m if m.starts_with('@') => return Err(format!("“{e}” is not a schedule cron knows.")),
        _ => None,
    };
    let e = macro_expr.map(str::to_owned).unwrap_or_else(|| e.to_owned());
    let f: Vec<&str> = e.split_whitespace().collect();
    if f.len() != 5 {
        return Err("A schedule has five fields: minute hour day-of-month month day-of-week, for example 0 3 * * *.".into());
    }
    let fields = [f[0].to_owned(), f[1].to_owned(), f[2].to_owned(), names_to_numbers(f[3], &MONTHS, 1), names_to_numbers(f[4], &DAYS, 0)];
    let norm = fields.join(" ");
    parse_cron(&norm)?;
    Ok(Schedule::Expr(norm))
}

pub fn parse(expr: &str) -> Result<Option<Cron>, String> {
    match normalize(expr)? {
        Schedule::Reboot => Ok(None),
        Schedule::Expr(e) => parse_cron(&e).map(Some),
    }
}

/// The next `n` run times after `now` (unix seconds) in the server's zone.
pub fn next_runs(expr: &str, now: i64, tz: &TimeZone, n: usize) -> Vec<i64> {
    let Ok(Some(c)) = parse(expr) else { return vec![] };
    let mut out = vec![];
    let mut t = now;
    while out.len() < n {
        match c.next_after(t, tz) {
            Some(x) => {
                out.push(x);
                t = x;
            }
            None => break,
        }
    }
    out
}

const WEEKDAY_NAMES: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];

fn ordinal(n: u32) -> String {
    let s = match (n % 10, n % 100) {
        (1, 11) | (2, 12) | (3, 13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{s}")
}

/// Plain words for a schedule: "Every 5 minutes", "Daily at 02:00",
/// "Weekdays at 09:30". Unusual ones fall back to the expression.
pub fn describe(expr: &str) -> String {
    let norm = match normalize(expr) {
        Ok(Schedule::Reboot) => return "When the server starts".into(),
        Ok(Schedule::Expr(e)) => e,
        Err(_) => return "Invalid schedule".into(),
    };
    let f: Vec<&str> = norm.split_whitespace().collect();
    let num = |s: &str| s.parse::<u32>().ok();
    let step = |s: &str| s.strip_prefix("*/").and_then(|n| n.parse::<u32>().ok());
    let at = |m: &str, h: &str| match (num(m), num(h)) {
        (Some(m), Some(h)) => Some(format!("{h:02}:{m:02}")),
        _ => None,
    };
    let plural = |n: u32, one: &str, many: &str| if n == 1 { one.to_owned() } else { format!("{n} {many}") };
    match (f[0], f[1], f[2], f[3], f[4]) {
        ("*", "*", "*", "*", "*") => "Every minute".into(),
        (m, "*", "*", "*", "*") if step(m).is_some() => format!("Every {}", plural(step(m).unwrap(), "minute", "minutes")),
        (m, "*", "*", "*", "*") if num(m).is_some() => format!("Hourly at :{:02}", num(m).unwrap()),
        (m, "*", "*", "*", "*") if offset_step(m).is_some() => {
            let (from, n) = offset_step(m).unwrap();
            format!("Every {} from :{from:02}", plural(n, "minute", "minutes"))
        }
        (m, h, "*", "*", "*") if num(m).is_some() && step(h).is_some() => format!("Every {} at :{:02}", plural(step(h).unwrap(), "hour", "hours"), num(m).unwrap()),
        (m, h, "*", "*", "*") if at(m, h).is_some() => format!("Daily at {}", at(m, h).unwrap()),
        (m, h, d, "*", "*") if at(m, h).is_some() && step(d).is_some() => format!("Every {} at {}", plural(step(d).unwrap(), "day", "days"), at(m, h).unwrap()),
        (m, h, "*", "*", "1-5") if at(m, h).is_some() => format!("Weekdays at {}", at(m, h).unwrap()),
        (m, h, "*", "*", "0,6" | "6,0") if at(m, h).is_some() => format!("Weekends at {}", at(m, h).unwrap()),
        (m, h, "*", "*", w) if at(m, h).is_some() && w.split(',').all(|x| num(x).is_some_and(|d| d <= 7)) => {
            let days: Vec<&str> = w.split(',').filter_map(num).map(|d| &WEEKDAY_NAMES[(d % 7) as usize][..3]).collect();
            if days.len() == 1 {
                format!("Every {} at {}", WEEKDAY_NAMES[(num(w).unwrap() % 7) as usize], at(m, h).unwrap())
            } else {
                format!("{} at {}", days.join(", "), at(m, h).unwrap())
            }
        }
        (m, h, d, "*", "*") if at(m, h).is_some() && num(d).is_some() => format!("Monthly on the {} at {}", ordinal(num(d).unwrap()), at(m, h).unwrap()),
        (m, h, d, mo, "*") if at(m, h).is_some() && num(d).is_some() && num(mo).is_some_and(|x| (1..=12).contains(&x)) => {
            let month = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"][(num(mo).unwrap() - 1) as usize];
            format!("Every year on {month} {} at {}", num(d).unwrap(), at(m, h).unwrap())
        }
        _ => format!("Custom: {}", expr.trim()),
    }
}

/// `5/10` or `5-55/10` as (start, step).
fn offset_step(s: &str) -> Option<(u32, u32)> {
    let (range, n) = s.split_once('/')?;
    let n: u32 = n.parse().ok().filter(|n| *n > 0)?;
    let (from, to) = match range.split_once('-') {
        Some((a, b)) => (a.parse::<u32>().ok()?, b.parse::<u32>().ok()?),
        None => (range.parse().ok()?, 59),
    };
    // Only when the series runs to the end of the hour (5-55/10, not 1-10/2).
    let last = |end: u32| from + (end.saturating_sub(from) / n) * n;
    (from <= to && last(to) == last(59)).then_some((from, n))
}

/// The schedule builder's shapes. `Custom` keeps any expression.
#[derive(Clone, Debug, PartialEq)]
pub enum Preset {
    EveryMinutes(u32),
    Hourly(u32),
    EveryHours(u32, u32),
    Daily(u32, u32),
    EveryDays(u32, u32, u32),
    /// Days of the week (0 = Sunday), hour, minute.
    Weekly(Vec<u32>, u32, u32),
    Monthly(u32, u32, u32),
    Reboot,
    Custom(String),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PresetKind {
    EveryMinutes,
    Hourly,
    EveryHours,
    Daily,
    EveryDays,
    Weekly,
    Monthly,
    Reboot,
    Custom,
}

impl PresetKind {
    pub const ALL: [PresetKind; 9] = [PresetKind::EveryMinutes, PresetKind::Hourly, PresetKind::EveryHours, PresetKind::Daily, PresetKind::EveryDays, PresetKind::Weekly, PresetKind::Monthly, PresetKind::Reboot, PresetKind::Custom];

    pub fn label(self) -> &'static str {
        match self {
            PresetKind::EveryMinutes => "Every N minutes",
            PresetKind::Hourly => "Hourly",
            PresetKind::EveryHours => "Every N hours",
            PresetKind::Daily => "Daily",
            PresetKind::EveryDays => "Every N days",
            PresetKind::Weekly => "Weekly",
            PresetKind::Monthly => "Monthly",
            PresetKind::Reboot => "At startup",
            PresetKind::Custom => "Custom",
        }
    }
}

impl Preset {
    pub fn kind(&self) -> PresetKind {
        match self {
            Preset::EveryMinutes(_) => PresetKind::EveryMinutes,
            Preset::Hourly(_) => PresetKind::Hourly,
            Preset::EveryHours(..) => PresetKind::EveryHours,
            Preset::Daily(..) => PresetKind::Daily,
            Preset::EveryDays(..) => PresetKind::EveryDays,
            Preset::Weekly(..) => PresetKind::Weekly,
            Preset::Monthly(..) => PresetKind::Monthly,
            Preset::Reboot => PresetKind::Reboot,
            Preset::Custom(_) => PresetKind::Custom,
        }
    }

    pub fn to_expr(&self) -> String {
        match self {
            Preset::EveryMinutes(n) if *n <= 1 => "* * * * *".into(),
            Preset::EveryMinutes(n) => format!("*/{n} * * * *"),
            Preset::Hourly(m) => format!("{m} * * * *"),
            Preset::EveryHours(n, m) if *n <= 1 => format!("{m} * * * *"),
            Preset::EveryHours(n, m) => format!("{m} */{n} * * *"),
            Preset::Daily(h, m) => format!("{m} {h} * * *"),
            Preset::EveryDays(n, h, m) if *n <= 1 => format!("{m} {h} * * *"),
            Preset::EveryDays(n, h, m) => format!("{m} {h} */{n} * *"),
            Preset::Weekly(days, h, m) => {
                let mut d = days.clone();
                d.sort();
                d.dedup();
                let w = if d.is_empty() { "1".to_owned() } else if d == [1, 2, 3, 4, 5] { "1-5".to_owned() } else { d.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(",") };
                format!("{m} {h} * * {w}")
            }
            Preset::Monthly(d, h, m) => format!("{m} {h} {d} * *"),
            Preset::Reboot => "@reboot".into(),
            Preset::Custom(e) => e.trim().to_owned(),
        }
    }

    /// The builder shape that writes `expr` back exactly, else `Custom`.
    pub fn from_expr(expr: &str) -> Preset {
        let e = expr.trim();
        if e.eq_ignore_ascii_case("@reboot") {
            return Preset::Reboot;
        }
        let f: Vec<&str> = e.split_whitespace().collect();
        let num = |s: &str| s.parse::<u32>().ok();
        let step = |s: &str| s.strip_prefix("*/").and_then(|n| n.parse::<u32>().ok());
        let guess = if f.len() == 5 {
            match (f[0], f[1], f[2], f[3], f[4]) {
                ("*", "*", "*", "*", "*") => Some(Preset::EveryMinutes(1)),
                (m, "*", "*", "*", "*") if step(m).is_some() => Some(Preset::EveryMinutes(step(m).unwrap())),
                (m, "*", "*", "*", "*") if num(m).is_some() => Some(Preset::Hourly(num(m).unwrap())),
                (m, h, "*", "*", "*") if num(m).is_some() && step(h).is_some() => Some(Preset::EveryHours(step(h).unwrap(), num(m).unwrap())),
                (m, h, "*", "*", "*") if num(m).is_some() && num(h).is_some() => Some(Preset::Daily(num(h).unwrap(), num(m).unwrap())),
                (m, h, d, "*", "*") if num(m).is_some() && num(h).is_some() && step(d).is_some() => Some(Preset::EveryDays(step(d).unwrap(), num(h).unwrap(), num(m).unwrap())),
                (m, h, "*", "*", w) if num(m).is_some() && num(h).is_some() => {
                    let days: Option<Vec<u32>> = if w == "1-5" { Some(vec![1, 2, 3, 4, 5]) } else { w.split(',').map(|x| num(x).filter(|d| *d <= 6)).collect() };
                    days.map(|d| Preset::Weekly(d, num(h).unwrap(), num(m).unwrap()))
                }
                (m, h, d, "*", "*") if num(m).is_some() && num(h).is_some() && num(d).is_some() => Some(Preset::Monthly(num(d).unwrap(), num(h).unwrap(), num(m).unwrap())),
                _ => None,
            }
        } else {
            None
        };
        match guess {
            Some(p) if p.to_expr() == e => p,
            _ => Preset::Custom(e.to_owned()),
        }
    }
}

// ---------------------------------------------------------------- crontab lines

/// One meaningful crontab line.
#[derive(Clone, Debug, PartialEq)]
pub enum Line {
    /// A job Rigs manages; `paused` when commented out by Rigs.
    Managed { id: String, expr: String, paused: bool, raw: String },
    /// One of Backup's lines.
    Backup { id: String, expr: String, raw: String },
    /// The user's own job; `paused` when Rigs commented it out.
    Native { expr: String, command: String, paused: bool, raw: String },
}

/// Splits `<schedule> <command>`; `@macro` schedules take one word.
pub fn split_entry(line: &str) -> Option<(String, String)> {
    let l = line.trim();
    if l.is_empty() || l.starts_with('#') {
        return None;
    }
    let words: Vec<&str> = l.split_whitespace().collect();
    let n = if words.first()?.starts_with('@') { 1 } else { 5 };
    if words.len() <= n {
        return None;
    }
    // Environment lines (NAME=value) are not jobs.
    if n == 5 && words[0].contains('=') {
        return None;
    }
    let expr = words[..n].join(" ");
    // The command is the rest of the original line, spacing kept.
    let mut rest = l;
    for _ in 0..n {
        rest = rest.trim_start();
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        rest = &rest[end..];
    }
    Some((expr, rest.trim().to_owned()))
}

fn is_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 40 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn parse_crontab(text: &str) -> Vec<Line> {
    let mut out = vec![];
    for raw in text.lines() {
        let l = raw.trim_end();
        if let Some(rest) = l.strip_prefix(PAUSED) {
            if let Some(id) = rest.rsplit_once(MARK).map(|(_, id)| id.trim()).filter(|id| is_id(id)) {
                if let Some((expr, _)) = split_entry(rest) {
                    out.push(Line::Managed { id: id.to_owned(), expr, paused: true, raw: raw.to_owned() });
                }
            }
            continue;
        }
        if let Some(rest) = l.strip_prefix(OFF) {
            if let Some((expr, command)) = split_entry(rest) {
                out.push(Line::Native { expr, command, paused: true, raw: raw.to_owned() });
            }
            continue;
        }
        let Some((expr, command)) = split_entry(l) else { continue };
        if let Some(id) = l.rsplit_once(MARK).map(|(_, id)| id.trim()).filter(|id| is_id(id)) {
            out.push(Line::Managed { id: id.to_owned(), expr, paused: false, raw: raw.to_owned() });
        } else if let Some(id) = l.rsplit_once(BACKUP_MARK).map(|(_, id)| id.trim()).filter(|id| is_id(id)) {
            out.push(Line::Backup { id: id.to_owned(), expr, raw: raw.to_owned() });
        } else {
            out.push(Line::Native { expr, command, paused: false, raw: raw.to_owned() });
        }
    }
    out
}

// ---------------------------------------------------------------- reading

#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    pub start: i64,
    /// Exit code; `None` when the run was skipped because one was still going.
    pub code: Option<i32>,
    pub secs: i64,
    pub manual: bool,
}

impl Run {
    pub fn ok(&self) -> bool {
        self.code.is_none_or(|c| c == 0)
    }
    pub fn timed_out(&self) -> bool {
        self.code == Some(124)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Job {
    pub id: String,
    pub name: String,
    pub expr: String,
    pub paused: bool,
    pub command: String,
    pub timeout: u64,
    pub retain: u32,
    pub skip_overlap: bool,
    pub created: i64,
    /// Start time of a run in progress.
    pub running: Option<i64>,
    /// Newest last.
    pub history: Vec<Run>,
    /// The job's files exist but its crontab line is gone.
    pub orphan: bool,
    /// The crontab line exists but the job's folder is gone.
    pub missing_files: bool,
    pub raw: String,
}

impl Job {
    pub fn last(&self) -> Option<&Run> {
        self.history.iter().rev().find(|r| r.code.is_some())
    }
    pub fn failing(&self) -> bool {
        self.last().is_some_and(|r| !r.ok())
    }
}

/// A line from /etc/crontab or /etc/cron.d (read only).
#[derive(Clone, Debug, PartialEq)]
pub struct SystemLine {
    pub file: String,
    pub expr: String,
    pub user: String,
    pub command: String,
}

#[derive(Clone, Debug, Default)]
pub struct Listing {
    pub user: String,
    pub crontab_missing: bool,
    pub daemon: String,
    pub jobs: Vec<Job>,
    pub native: Vec<Line>,
    pub backup: Vec<Line>,
    pub system: Vec<SystemLine>,
    /// The crontab exactly as read (for conflict checks and the raw view).
    pub crontab: String,
}

/// Read-only: the crontab, Rigs' job folders and the system cron files.
/// Every command here only reads.
pub const LIST: &str = r#"U=$(id -un); H=$(getent passwd "$U" | cut -d: -f6); [ -n "$H" ] || H=$HOME
B="$H/.local/share/rigs/cron"
echo "@@USER $U"
if command -v systemctl >/dev/null 2>&1; then
  d=$(systemctl is-active cron 2>/dev/null || true); [ "$d" = active ] || d=$(systemctl is-active crond 2>/dev/null || echo "$d")
else d=unknown; fi
[ "$d" = active ] || { pgrep -x cron >/dev/null 2>&1 || pgrep -x crond >/dev/null 2>&1; } && d=active
echo "@@DAEMON ${d:-unknown}"
if command -v crontab >/dev/null 2>&1; then printf '@@TAB '; crontab -l 2>/dev/null | base64 | tr -d '\n'; echo; else echo "@@NOCRONTAB"; fi
if [ -d "$B" ]; then for d in "$B"/*/; do
  [ -f "$d/meta" ] || continue
  id=$(basename "$d"); echo "@@JOB $id"
  sed 's/^/@@META /' "$d/meta"
  [ -f "$d/running" ] && echo "@@RUNNING $(cat "$d/running")"
  [ -f "$d/history" ] && tail -n 30 "$d/history" | sed 's/^/@@HIST /'
  printf '@@CMD '; base64 < "$d/job.sh" 2>/dev/null | tr -d '\n'; echo
done; fi
if [ "${1:-}" != nosystem ]; then for f in /etc/crontab /etc/cron.d/*; do
  [ -f "$f" ] && [ -r "$f" ] || continue
  grep -Ev '^[[:space:]]*(#|$)' "$f" 2>/dev/null | grep -Ev '^[[:space:]]*[A-Za-z_][A-Za-z0-9_]*=' | while IFS= read -r l; do printf '@@SYS %s\t%s\n' "$f" "$l"; done
done; fi
echo "@@END"
"#;

fn parse_meta(job: &mut Job, line: &str) {
    let Some((k, v)) = line.split_once('=') else { return };
    let v = v.trim().trim_matches('\'');
    match k.trim() {
        "NAME_B64" => job.name = unb64(v),
        "TIMEOUT" => job.timeout = v.parse().unwrap_or(0),
        "RETAIN" => job.retain = v.parse().unwrap_or(14),
        "OVERLAP" => job.skip_overlap = v != "allow",
        "CREATED" => job.created = v.parse().unwrap_or(0),
        _ => {}
    }
}

fn parse_hist(line: &str) -> Option<Run> {
    let f: Vec<&str> = line.split_whitespace().collect();
    let start = f.first()?.parse().ok()?;
    let code = match *f.get(1)? {
        "skipped" => None,
        c => Some(c.parse().ok()?),
    };
    Some(Run { start, code, secs: f.get(2).and_then(|s| s.parse().ok()).unwrap_or(0), manual: f.get(3) == Some(&"manual") })
}

pub fn parse_listing(out: &str) -> Listing {
    let mut l = Listing::default();
    let mut files: Vec<Job> = vec![];
    for line in out.lines() {
        let (tag, rest) = line.split_once(' ').unwrap_or((line, ""));
        match tag {
            "@@USER" => l.user = rest.trim().to_owned(),
            "@@DAEMON" => l.daemon = rest.trim().to_owned(),
            "@@NOCRONTAB" => l.crontab_missing = true,
            "@@TAB" => l.crontab = unb64(rest),
            "@@JOB" => files.push(Job { id: rest.trim().to_owned(), retain: 14, skip_overlap: true, ..Default::default() }),
            "@@META" => {
                if let Some(j) = files.last_mut() {
                    parse_meta(j, rest);
                }
            }
            "@@RUNNING" => {
                if let Some(j) = files.last_mut() {
                    j.running = rest.split_whitespace().next().and_then(|s| s.parse().ok());
                }
            }
            "@@HIST" => {
                if let (Some(j), Some(r)) = (files.last_mut(), parse_hist(rest)) {
                    j.history.push(r);
                }
            }
            "@@CMD" => {
                if let Some(j) = files.last_mut() {
                    j.command = unb64(rest);
                }
            }
            "@@SYS" => {
                if let Some((file, entry)) = rest.split_once('\t') {
                    // /etc/crontab and cron.d lines carry a user after the schedule.
                    if let Some((expr, rest)) = split_entry(entry) {
                        let (user, command) = rest.split_once(char::is_whitespace).map(|(u, c)| (u.to_owned(), c.trim().to_owned())).unwrap_or((rest.clone(), String::new()));
                        l.system.push(SystemLine { file: file.to_owned(), expr, user, command });
                    }
                }
            }
            _ => {}
        }
    }
    for line in parse_crontab(&l.crontab) {
        match line {
            Line::Managed { ref id, ref expr, paused, ref raw } => {
                let mut job = match files.iter().position(|j| &j.id == id) {
                    Some(i) => files.remove(i),
                    None => Job { id: id.clone(), name: id.clone(), missing_files: true, retain: 14, skip_overlap: true, ..Default::default() },
                };
                job.expr = expr.clone();
                job.paused = paused;
                job.raw = raw.clone();
                l.jobs.push(job);
            }
            Line::Backup { .. } => l.backup.push(line),
            Line::Native { .. } => l.native.push(line),
        }
    }
    for mut j in files {
        j.orphan = true;
        l.jobs.push(j);
    }
    l
}

// ---------------------------------------------------------------- changing

/// Shared shell for every change: read the crontab, write it back only if
/// nobody changed it meanwhile, and check what was installed.
const LIB: &str = r#"set -u
U=$(id -un); H=$(getent passwd "$U" | cut -d: -f6); [ -n "$H" ] || H=$HOME
B="$H/.local/share/rigs/cron"
W=$(mktemp -d) || { echo "@@FAIL tmp"; exit 0; }
trap 'rm -rf "$W"' EXIT
command -v crontab >/dev/null 2>&1 || { echo "@@FAIL nocrontab"; exit 0; }
cron_read() { : > "$W/cur"; crontab -l > "$W/cur" 2> "$W/err" && return 0; grep -qi 'no crontab' "$W/err" && { : > "$W/cur"; return 0; }; return 1; }
cron_commit() {
  cmp -s "$W/cur" "$W/next" && return 0
  crontab -l > "$W/latest" 2>/dev/null || : > "$W/latest"
  cmp -s "$W/cur" "$W/latest" || { echo "@@FAIL conflict"; exit 0; }
  if [ -s "$W/next" ]; then crontab "$W/next" 2>> "$W/err" || { echo "@@FAIL install $(tail -n 1 "$W/err")"; exit 0; }
  else crontab -r 2>/dev/null || crontab "$W/next" 2>/dev/null || :; fi
  crontab -l > "$W/after" 2>/dev/null || : > "$W/after"
  cmp -s "$W/next" "$W/after" || { crontab "$W/cur" >/dev/null 2>&1; echo "@@FAIL verify"; exit 0; }
}
cron_read || { echo "@@FAIL read"; exit 0; }
"#;

const RUNNER: &str = r#"#!/bin/sh
# Rigs cron job runner. Edit this job in Rigs (Cron Jobs); changes here are overwritten.
D=$(cd "$(dirname "$0")" && pwd)
TIMEOUT=0; RETAIN=14; OVERLAP=skip
. "$D/meta"
PATH="${HOME:-/root}/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"; export PATH
T="${1:-cron}"
mkdir -p "$D/runs"
if [ "$OVERLAP" = skip ]; then
  if ! mkdir "$D/lock" 2>/dev/null; then
    p=$(cat "$D/lock/pid" 2>/dev/null)
    if [ -n "$p" ] && kill -0 "$p" 2>/dev/null; then printf '%s skipped 0 %s\n' "$(date +%s)" "$T" >> "$D/history"; exit 0; fi
    rm -rf "$D/lock"; mkdir "$D/lock" 2>/dev/null || exit 0
  fi
  echo $$ > "$D/lock/pid"
  trap 'rm -rf "$D/lock"' EXIT
fi
S=$(date +%s)
printf '%s %s\n' "$S" "$$" > "$D/running"
L="$D/runs/$S.log"
SH=/bin/sh; command -v bash >/dev/null 2>&1 && SH=bash
cd "${HOME:-/}" 2>/dev/null || cd /
if [ "${TIMEOUT:-0}" -gt 0 ] 2>/dev/null && command -v timeout >/dev/null 2>&1; then
  timeout -k 10 "$TIMEOUT" "$SH" "$D/job.sh" > "$L" 2>&1; R=$?
else
  "$SH" "$D/job.sh" > "$L" 2>&1; R=$?
fi
E=$(date +%s)
printf '%s %s %s %s\n' "$S" "$R" "$((E - S))" "$T" >> "$D/history"
rm -f "$D/running"
ls -1t "$D/runs" 2>/dev/null | tail -n +"$((${RETAIN:-14} + 1))" | while IFS= read -r f; do rm -f "$D/runs/$f"; done
tail -n 500 "$D/history" > "$D/history.t" 2>/dev/null && mv -f "$D/history.t" "$D/history"
exit $R
"#;

#[derive(Clone, Debug, PartialEq)]
pub struct Save {
    pub id: String,
    pub name: String,
    pub expr: String,
    pub command: String,
    pub timeout: u64,
    pub retain: u32,
    pub skip_overlap: bool,
    pub paused: bool,
    /// The job's crontab line as last read; empty for a new job.
    pub old_raw: String,
    /// A native line this job takes over (adopt); removed in the same write.
    pub adopt_raw: String,
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_owned()
}

/// The crontab line for a managed job. The runner path is quoted for sh.
pub fn job_line(expr: &str, id: &str, paused: bool) -> String {
    let line = format!("{expr} /bin/sh \"$HOME/.local/share/rigs/cron/{id}/run.sh\" cron >/dev/null 2>&1 {MARK}{id}");
    if paused { format!("{PAUSED}{line}") } else { line }
}

/// Creates or updates a job: files first, then the crontab line.
pub fn save_script(s: &Save) -> String {
    assert!(is_id(&s.id));
    let meta = format!(
        "NAME_B64='{}'\nTIMEOUT={}\nRETAIN={}\nOVERLAP={}\nCREATED={}\n",
        b64(&s.name),
        s.timeout,
        s.retain.max(1),
        if s.skip_overlap { "skip" } else { "allow" },
        crate::store::now()
    );
    let line = job_line(&s.expr, &s.id, s.paused);
    let mut cmd = s.command.replace("\r\n", "\n");
    if !cmd.ends_with('\n') {
        cmd.push('\n');
    }
    format!(
        r#"{LIB}ID={id}; J="$B/$ID"
OLD={old}; ADOPT={adopt}
if [ -n "$OLD" ]; then grep -Fxq -- "$(printf '%s' "$OLD" | base64 -d)" "$W/cur" || {{ echo "@@FAIL changed"; exit 0; }}; fi
if [ -n "$ADOPT" ]; then grep -Fxq -- "$(printf '%s' "$ADOPT" | base64 -d)" "$W/cur" || {{ echo "@@FAIL changed"; exit 0; }}; fi
mkdir -p "$J/runs" && chmod 700 "$B" "$J" 2>/dev/null
C=$(grep '^CREATED=' "$J/meta" 2>/dev/null | head -n 1)
printf '%s' {meta} | base64 -d > "$J/meta.new" || {{ echo "@@FAIL files"; exit 0; }}
[ -n "$C" ] && sed -i "s/^CREATED=.*/$C/" "$J/meta.new"
printf '%s' {cmd} | base64 -d > "$J/job.sh.new" && printf '%s' {runner} | base64 -d > "$J/run.sh.new" || {{ echo "@@FAIL files"; exit 0; }}
mv -f "$J/meta.new" "$J/meta" && mv -f "$J/job.sh.new" "$J/job.sh" && mv -f "$J/run.sh.new" "$J/run.sh" && chmod 700 "$J/run.sh" "$J/job.sh"
grep -v -- '{mark}'"$ID"'$' "$W/cur" > "$W/next" || :
if [ -n "$ADOPT" ]; then grep -Fxv -- "$(printf '%s' "$ADOPT" | base64 -d)" "$W/next" > "$W/next2" || :; mv -f "$W/next2" "$W/next"; fi
printf '%s\n' {line} >> "$W/next"
cron_commit
echo "@@OK"
"#,
        id = s.id,
        old = sh_quote(&b64(&s.old_raw)),
        adopt = sh_quote(&b64(&s.adopt_raw)),
        meta = sh_quote(&b64(&meta)),
        cmd = sh_quote(&b64(&cmd)),
        runner = sh_quote(&b64(RUNNER)),
        mark = MARK,
        line = sh_quote(&line),
    )
}

/// Replaces the line `old` with `new` (or drops it when `new` is empty),
/// failing if `old` is no longer in the crontab.
pub fn replace_line_script(old: &str, new: &str) -> String {
    format!(
        r#"{LIB}OLD=$(printf '%s' {old} | base64 -d); NEW=$(printf '%s' {new} | base64 -d)
grep -Fxq -- "$OLD" "$W/cur" || {{ echo "@@FAIL changed"; exit 0; }}
awk -v old="$OLD" -v new="$NEW" 'BEGIN {{ done = 0 }} {{ if (!done && $0 == old) {{ done = 1; if (new != "") print new }} else print }}' "$W/cur" > "$W/next"
cron_commit
echo "@@OK"
"#,
        old = sh_quote(&b64(old)),
        new = sh_quote(&b64(new)),
    )
}

/// Pauses or resumes a line, whichever kind it is.
pub fn toggled(line: &Line) -> Option<(String, String)> {
    match line {
        Line::Managed { raw, paused, .. } => Some((raw.clone(), if *paused { raw.trim_start_matches(PAUSED).to_owned() } else { format!("{PAUSED}{raw}") })),
        Line::Native { raw, paused, .. } => Some((raw.clone(), if *paused { raw.trim_start_matches(OFF).to_owned() } else { format!("{OFF}{raw}") })),
        Line::Backup { .. } => None,
    }
}

/// Deletes a managed job: its crontab line (if still `old_raw`) and folder.
pub fn delete_script(id: &str, old_raw: &str) -> String {
    assert!(is_id(id));
    format!(
        r#"{LIB}ID={id}; OLD={old}
if [ -n "$OLD" ]; then
  O=$(printf '%s' "$OLD" | base64 -d)
  grep -Fxq -- "$O" "$W/cur" || {{ echo "@@FAIL changed"; exit 0; }}
  grep -Fxv -- "$O" "$W/cur" > "$W/next" || :
  cron_commit
fi
case "$ID" in ''|*/*|.*) echo "@@FAIL id"; exit 0 ;; esac
rm -rf -- "$B/$ID"
echo "@@OK"
"#,
        old = sh_quote(&b64(old_raw)),
    )
}

/// Starts a run in the background, detached from this SSH session.
pub fn run_now_script(id: &str) -> String {
    assert!(is_id(id));
    format!(
        r#"U=$(id -un); H=$(getent passwd "$U" | cut -d: -f6); [ -n "$H" ] || H=$HOME
J="$H/.local/share/rigs/cron/{id}"
[ -f "$J/run.sh" ] || {{ echo "@@FAIL missing"; exit 0; }}
cd "$H" 2>/dev/null || cd /
if command -v setsid >/dev/null 2>&1; then HOME="$H" setsid nohup /bin/sh "$J/run.sh" manual >/dev/null 2>&1 < /dev/null &
else HOME="$H" nohup /bin/sh "$J/run.sh" manual >/dev/null 2>&1 < /dev/null & fi
sleep 1
echo "@@OK"
"#
    )
}

/// Read-only: one run's log (the last 256 KB of it).
pub fn log_script(id: &str, start: i64) -> String {
    assert!(is_id(id));
    format!(
        r#"U=$(id -un); H=$(getent passwd "$U" | cut -d: -f6); [ -n "$H" ] || H=$HOME
f="$H/.local/share/rigs/cron/{id}/runs/{start}.log"
if [ -f "$f" ]; then echo "@@SIZE $(wc -c < "$f")"; tail -c 262144 "$f"; else echo "@@GONE"; fi
"#
    )
}

/// The result marker a change script prints: Ok(()) or a sentence.
pub fn outcome(out: &crate::ssh::Output) -> Result<(), String> {
    if out.stdout.lines().any(|l| l.trim() == "@@OK") {
        return Ok(());
    }
    let fail = out.stdout.lines().find_map(|l| l.strip_prefix("@@FAIL ")).unwrap_or("").trim().to_owned();
    Err(match fail.split_whitespace().next().unwrap_or("") {
        "conflict" => "The crontab changed while Rigs was saving. Reload and try again.".into(),
        "changed" => "This line changed on the server since Rigs read it. Reload and try again.".into(),
        "nocrontab" => "This server has no crontab command. Install cron first.".into(),
        "read" => "Rigs could not read the crontab.".into(),
        "verify" => "The crontab didn't match after saving, so Rigs put the old one back.".into(),
        "install" => format!("crontab refused the new table: {}", fail.trim_start_matches("install").trim()),
        "files" => "Rigs could not write the job's files on the server.".into(),
        "missing" => "This job's files are missing on the server.".into(),
        "tmp" => "Rigs could not create a temporary folder on the server.".into(),
        _ if !out.stderr.trim().is_empty() => out.stderr.trim().lines().last().unwrap_or("").to_owned(),
        _ => format!("The change failed (exit {}).", out.code),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_macros_and_names() {
        assert_eq!(normalize("@daily"), Ok(Schedule::Expr("0 0 * * *".into())));
        assert_eq!(normalize("@reboot"), Ok(Schedule::Reboot));
        assert_eq!(normalize("30 9 * * MON-FRI"), Ok(Schedule::Expr("30 9 * * 1-5".into())));
        assert_eq!(normalize("0 0 1 JAN,jul *"), Ok(Schedule::Expr("0 0 1 1,7 *".into())));
        assert!(normalize("@sometimes").is_err());
        assert!(normalize("61 * * * *").is_err());
        assert!(normalize("* * *").is_err());
    }

    #[test]
    fn describes() {
        assert_eq!(describe("*/5 * * * *"), "Every 5 minutes");
        assert_eq!(describe("5-55/10 * * * *"), "Every 10 minutes from :05");
        assert_eq!(describe("0 2 * * *"), "Daily at 02:00");
        assert_eq!(describe("@hourly"), "Hourly at :00");
        assert_eq!(describe("15 */3 * * *"), "Every 3 hours at :15");
        assert_eq!(describe("30 9 * * mon-fri"), "Weekdays at 09:30");
        assert_eq!(describe("0 4 * * 0"), "Every Sunday at 04:00");
        assert_eq!(describe("0 4 * * 1,3"), "Mon, Wed at 04:00");
        assert_eq!(describe("0 1 1 * *"), "Monthly on the 1st at 01:00");
        assert_eq!(describe("@reboot"), "When the server starts");
        assert_eq!(describe("0 0 29 2 *"), "Every year on February 29 at 00:00");
        assert!(describe("1-10/2 * * * *").starts_with("Custom"));
    }

    #[test]
    fn presets_round_trip() {
        for p in [
            Preset::EveryMinutes(15),
            Preset::EveryMinutes(1),
            Preset::Hourly(5),
            Preset::EveryHours(6, 0),
            Preset::Daily(2, 30),
            Preset::EveryDays(3, 4, 0),
            Preset::Weekly(vec![1, 2, 3, 4, 5], 9, 0),
            Preset::Weekly(vec![0, 6], 10, 15),
            Preset::Monthly(1, 0, 0),
            Preset::Reboot,
        ] {
            assert_eq!(Preset::from_expr(&p.to_expr()), p, "{p:?}");
        }
        assert_eq!(Preset::from_expr("0 */2 * * 1"), Preset::Custom("0 */2 * * 1".into()));
    }

    #[test]
    fn next_runs_in_zone() {
        let tz = TimeZone::get("Asia/Kolkata").unwrap();
        // 2026-01-01 00:00 UTC = 05:30 IST.
        let now = 1_767_225_600;
        let runs = next_runs("0 6 * * *", now, &tz, 3);
        assert_eq!(runs, vec![now + 1800, now + 1800 + 86400, now + 1800 + 2 * 86400]);
        assert!(next_runs("@reboot", now, &tz, 3).is_empty());
    }

    #[test]
    fn classifies_crontab() {
        let tab = format!(
            "MAILTO=\"\"\n# my notes\n*/5 * * * * /usr/bin/backup.sh --fast  arg\n{}\n{OFF}@daily echo hi\n0 3 * * * /bin/sh '/home/u/.local/share/rigs/backups/jobs/abc/run.sh' cron # rigs-job_abc\n{PAUSED}{}\n",
            job_line("0 2 * * *", "j1", false),
            job_line("@hourly", "j2", false)
        );
        let lines = parse_crontab(&tab);
        assert_eq!(lines.len(), 5);
        assert!(matches!(&lines[0], Line::Native { expr, command, paused: false, .. } if expr == "*/5 * * * *" && command == "/usr/bin/backup.sh --fast  arg"));
        assert!(matches!(&lines[1], Line::Managed { id, expr, paused: false, .. } if id == "j1" && expr == "0 2 * * *"));
        assert!(matches!(&lines[2], Line::Native { expr, paused: true, .. } if expr == "@daily"));
        assert!(matches!(&lines[3], Line::Backup { id, .. } if id == "abc"));
        assert!(matches!(&lines[4], Line::Managed { id, paused: true, expr, .. } if id == "j2" && expr == "@hourly"));
        let (old, new) = toggled(&lines[1]).unwrap();
        assert_eq!(new, format!("{PAUSED}{old}"));
        let (old2, new2) = toggled(&lines[2]).unwrap();
        assert_eq!(new2, old2.trim_start_matches(OFF));
    }

    #[test]
    fn parses_listing() {
        let tab = format!("{}\n0 1 * * * echo native\n", job_line("0 2 * * *", "j1", false));
        let out = format!(
            "@@USER deploy\n@@DAEMON active\n@@TAB {}\n@@JOB j1\n@@META NAME_B64='{}'\n@@META TIMEOUT=60\n@@META RETAIN=5\n@@META OVERLAP=allow\n@@META CREATED=100\n@@HIST 1000 0 3 cron\n@@HIST 2000 skipped 0 cron\n@@HIST 3000 1 2 manual\n@@CMD {}\n@@JOB gone\n@@META NAME_B64='{}'\n@@CMD \n@@SYS /etc/cron.d/certbot\t0 */12 * * * root certbot -q renew\n@@END\n",
            b64(&tab),
            b64("Nightly cleanup"),
            b64("echo hi\n"),
            b64("Old job")
        );
        let l = parse_listing(&out);
        assert_eq!(l.user, "deploy");
        assert_eq!(l.jobs.len(), 2);
        let j = &l.jobs[0];
        assert_eq!((j.name.as_str(), j.timeout, j.retain, j.skip_overlap, j.command.as_str()), ("Nightly cleanup", 60, 5, false, "echo hi\n"));
        assert_eq!(j.history.len(), 3);
        assert!(j.failing());
        assert!(j.last().unwrap().manual);
        assert!(l.jobs[1].orphan);
        assert_eq!(l.native.len(), 1);
        assert_eq!(l.system, vec![SystemLine { file: "/etc/cron.d/certbot".into(), expr: "0 */12 * * *".into(), user: "root".into(), command: "certbot -q renew".into() }]);
    }

    #[test]
    fn scripts_quote_everything() {
        let s = Save { id: "abc123".into(), name: "it's \"quoted\"".into(), expr: "0 2 * * *".into(), command: "echo '$HOME' && rm -rf /tmp/x\n".into(), timeout: 60, retain: 3, skip_overlap: true, paused: false, old_raw: String::new(), adopt_raw: String::new() };
        let sc = save_script(&s);
        assert!(!sc.contains("rm -rf /tmp/x"));
        assert!(!sc.contains("it's"));
        assert!(delete_script("abc123", "").contains("rm -rf -- \"$B/$ID\""));
    }
}

#[cfg(test)]
mod live {
    use super::*;
    use crate::testkit::{session, sh};
    use std::time::Duration;

    fn list(s: &crate::ssh::Session) -> Listing {
        parse_listing(&s.exec(LIST).unwrap().stdout)
    }
    fn job<'a>(l: &'a Listing, id: &str) -> &'a Job {
        l.jobs.iter().find(|j| j.id == id).expect("job listed")
    }
    fn ok(s: &crate::ssh::Session, script: &str) {
        let o = s.exec(script).unwrap();
        assert_eq!(outcome(&o), Ok(()), "{}\n{}", o.stdout, o.stderr);
    }
    fn wait_for(s: &crate::ssh::Session, id: &str, n: usize, secs: u64) -> Job {
        for _ in 0..secs * 2 {
            let l = list(s);
            let j = job(&l, id).clone();
            if j.history.len() >= n && j.running.is_none() {
                return j;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        panic!("job {id} did not reach {n} runs");
    }

    #[test]
    #[ignore]
    fn live_cron_jobs() {
        let Some(s) = session() else { return };
        sh(&s, "crontab -r 2>/dev/null; rm -rf ~/.local/share/rigs/cron; (echo 'MAILTO=\"\"'; echo '*/7 * * * * echo native  >/dev/null') | crontab -");
        let l = list(&s);
        assert_eq!(l.user, "tester");
        assert_eq!(l.daemon, "active");
        assert!(l.jobs.is_empty());
        assert_eq!(l.native.len(), 1);

        // Create; it runs every minute so cron itself fires it below.
        let mut save = Save { id: "live1".into(), name: "Say hello".into(), expr: "* * * * *".into(), command: "echo \"hello $(whoami)\"\necho done".into(), timeout: 30, retain: 3, skip_overlap: true, paused: false, old_raw: String::new(), adopt_raw: String::new() };
        ok(&s, &save_script(&save));
        let l = list(&s);
        let j = job(&l, "live1");
        assert_eq!((j.name.as_str(), j.expr.as_str(), j.timeout, j.retain), ("Say hello", "* * * * *", 30, 3));
        assert!(j.command.contains("hello $(whoami)"));
        assert_eq!(l.native.len(), 1, "native line kept");

        // Run now, read the log.
        ok(&s, &run_now_script("live1"));
        let j = wait_for(&s, "live1", 1, 20);
        let r = j.history.last().unwrap();
        assert!(r.manual && r.code == Some(0), "{r:?}");
        let log = s.exec(&log_script("live1", r.start)).unwrap().stdout;
        assert!(log.contains("hello tester") && log.contains("done"), "{log}");

        // Edit: time limit 1 s on a 5 s command → exit 124.
        let raw = job(&list(&s), "live1").raw.clone();
        save = Save { command: "sleep 5".into(), timeout: 1, old_raw: raw, expr: "0 3 * * *".into(), ..save };
        ok(&s, &save_script(&save));
        let before = job(&list(&s), "live1").history.len();
        ok(&s, &run_now_script("live1"));
        let j = wait_for(&s, "live1", before + 1, 20);
        assert!(j.history.last().unwrap().timed_out(), "{:?}", j.history);
        assert_eq!(j.expr, "0 3 * * *");

        // Overlap: a second run while the first holds the lock is skipped.
        let raw = job(&list(&s), "live1").raw.clone();
        save = Save { command: "sleep 4".into(), timeout: 30, old_raw: raw, ..save };
        ok(&s, &save_script(&save));
        let before = job(&list(&s), "live1").history.len();
        ok(&s, &run_now_script("live1"));
        ok(&s, &run_now_script("live1"));
        let j = wait_for(&s, "live1", before + 2, 30);
        let tail = &j.history[j.history.len() - 2..];
        assert!(tail.iter().any(|r| r.code.is_none()) && tail.iter().any(|r| r.code == Some(0)), "{tail:?}");

        // Saving with a stale line is refused.
        let stale = Save { old_raw: "0 9 * * * not the line # rigs-cron_live1".into(), ..save.clone() };
        assert!(outcome(&s.exec(&save_script(&stale)).unwrap()).unwrap_err().contains("changed"));

        // Pause and resume the managed job and the native line.
        let l = list(&s);
        let line = parse_crontab(&l.crontab).into_iter().find(|x| matches!(x, Line::Managed { .. })).unwrap();
        let (old, new) = toggled(&line).unwrap();
        ok(&s, &replace_line_script(&old, &new));
        assert!(job(&list(&s), "live1").paused);
        let (old, new) = toggled(&list(&s).native[0]).unwrap();
        ok(&s, &replace_line_script(&old, &new));
        assert!(matches!(&list(&s).native[0], Line::Native { paused: true, .. }));
        assert!(sh(&s, "crontab -l").contains(&format!("{OFF}*/7 * * * * echo native  >/dev/null")));
        let (old, new) = toggled(&list(&s).native[0]).unwrap();
        ok(&s, &replace_line_script(&old, &new));
        assert!(sh(&s, "crontab -l").contains("\n*/7 * * * * echo native  >/dev/null"));
        // Replacing a line that is gone fails without touching anything.
        let tab = sh(&s, "crontab -l");
        assert!(outcome(&s.exec(&replace_line_script("1 1 1 1 1 nope", "")).unwrap()).unwrap_err().contains("changed"));
        assert_eq!(sh(&s, "crontab -l"), tab);

        // Real cron: resume on an every-minute schedule and wait for cron to fire it.
        let raw = job(&list(&s), "live1").raw.clone();
        save = Save { command: "echo from cron".into(), expr: "* * * * *".into(), paused: false, old_raw: raw, ..save };
        ok(&s, &save_script(&save));
        let before = job(&list(&s), "live1").history.len();
        let j = wait_for(&s, "live1", before + 1, 75);
        let r = j.history.last().unwrap();
        assert!(!r.manual && r.code == Some(0), "{r:?}");
        assert!(s.exec(&log_script("live1", r.start)).unwrap().stdout.contains("from cron"));
        assert!(j.history.len() <= 500);
        assert!(sh(&s, "ls ~/.local/share/rigs/cron/live1/runs | wc -l").trim().parse::<u32>().unwrap() <= 3, "retention");

        // Delete: line and folder go, the native line stays.
        let raw = job(&list(&s), "live1").raw.clone();
        ok(&s, &delete_script("live1", &raw));
        let l = list(&s);
        assert!(l.jobs.is_empty() && l.native.len() == 1);
        assert!(sh(&s, "ls ~/.local/share/rigs/cron/ 2>&1").trim().is_empty());

        // Root's crontab through sudo.
        let o = s.exec_sudo(LIST).unwrap();
        assert_eq!(parse_listing(&o.stdout).user, "root");
        sh(&s, "crontab -r");
        s.disconnect();
    }
}
