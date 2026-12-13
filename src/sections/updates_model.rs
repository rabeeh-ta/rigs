//! OS Updates: parsing of the scripts' output, the error classifier, and the
//! progress model of a running job. No UI here.

use regex::Regex;
use std::collections::HashMap;
use std::sync::LazyLock;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mgr {
    Apt,
    Dnf,
    Yum,
}

impl Mgr {
    pub fn label(self) -> &'static str {
        match self {
            Mgr::Apt => "apt",
            Mgr::Dnf => "dnf",
            Mgr::Yum => "yum",
        }
    }
}

/// `key=value` lines; later keys win.
pub fn kv(text: &str) -> HashMap<String, String> {
    let mut m = HashMap::new();
    for l in text.lines() {
        if let Some((k, v)) = l.split_once('=') {
            if !k.trim().is_empty() {
                m.insert(k.trim().to_owned(), v.trim().to_owned());
            }
        }
    }
    m
}

fn kv_all<'a>(text: &'a str, key: &str) -> Vec<&'a str> {
    text.lines().filter_map(|l| l.split_once('=').filter(|(k, _)| k.trim() == key).map(|(_, v)| v.trim())).collect()
}

// ---- detection ----

#[derive(Clone, Default, Debug)]
#[allow(dead_code)]
pub struct Detect {
    pub linux: bool,
    pub id: String,
    pub version_id: String,
    pub id_like: Vec<String>,
    pub name: String,
    pub codename: String,
    pub arch: String,
    pub pkg: String,
    pub uid: String,
    /// root | nopass | password | none | missing
    pub sudo: String,
    pub sudo_msg: String,
}

impl Detect {
    pub fn parse(out: &str) -> Option<Detect> {
        let s = crate::remote::sections(out);
        if !s.contains_key("END") {
            return None;
        }
        let k = kv(s.get("KERNEL").map(|x| x.as_str()).unwrap_or(""));
        let os = kv(s.get("OS").map(|x| x.as_str()).unwrap_or(""));
        let pkg = kv(s.get("PKG").map(|x| x.as_str()).unwrap_or(""));
        let acc = kv(s.get("ACCESS").map(|x| x.as_str()).unwrap_or(""));
        let g = |m: &HashMap<String, String>, key: &str| m.get(key).cloned().unwrap_or_default();
        let id = g(&os, "id").to_lowercase();
        let version_id = g(&os, "versionId");
        let mut name = g(&os, "name");
        if name.is_empty() {
            name = format!("{id} {version_id}").trim().to_owned();
        }
        let sudo = match g(&acc, "sudo").as_str() {
            s @ ("root" | "nopass" | "password" | "none" | "missing") => s.to_owned(),
            _ => "password".to_owned(),
        };
        Some(Detect {
            linux: g(&k, "kernel") == "Linux",
            id,
            version_id,
            id_like: g(&os, "idLike").to_lowercase().split_whitespace().map(str::to_owned).collect(),
            name,
            codename: g(&os, "codename"),
            arch: g(&os, "arch"),
            pkg: g(&pkg, "pkg"),
            uid: g(&acc, "uid"),
            sudo,
            sudo_msg: g(&acc, "sudoMsg"),
        })
    }

    fn is(&self, ids: &[&str]) -> bool {
        ids.iter().any(|x| self.id == *x || self.id_like.iter().any(|l| l == x))
    }

    pub fn manager(&self) -> Option<Mgr> {
        if !self.linux {
            return None;
        }
        let rpm = |pkg: &str| match pkg {
            "dnf" => Some(Mgr::Dnf),
            "yum" => Some(Mgr::Yum),
            _ => None,
        };
        if self.is(&["debian", "ubuntu"]) {
            return (self.pkg == "apt-get").then_some(Mgr::Apt);
        }
        if self.id == "amzn" {
            if self.version_id == "2" {
                return matches!(self.pkg.as_str(), "yum" | "dnf").then_some(Mgr::Yum);
            }
            return rpm(&self.pkg);
        }
        if self.is(&["rhel", "fedora", "centos", "rocky", "almalinux", "ol"]) {
            return rpm(&self.pkg);
        }
        None
    }

    pub fn family(&self) -> &str {
        match self.id.as_str() {
            "ubuntu" | "debian" | "rocky" | "almalinux" | "fedora" | "amzn" | "rhel" => self.id.as_str(),
            "centos" | "ol" => "rhel",
            _ if self.id_like.iter().any(|l| l == "rhel") => "rhel",
            _ if self.id_like.iter().any(|l| l == "ubuntu") => "ubuntu",
            _ if self.id_like.iter().any(|l| l == "debian") => "debian",
            _ => "other",
        }
    }

    pub fn can_sudo(&self) -> bool {
        !matches!(self.sudo.as_str(), "none" | "missing")
    }
}

// ---- the update list ----

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub id: String,
    pub name: String,
    pub arch: String,
    pub current: String,
    pub next: String,
    pub source: String,
    pub security: bool,
    /// "Security" / "Bug fix" / "Enhancement" / "Regular"
    pub kind: &'static str,
    pub severity: Option<String>,
    pub needs_reboot: bool,
    pub size: u64,
}

#[derive(Clone, Debug, Default)]
#[allow(dead_code)]
pub struct Busy {
    pub pid: String,
    pub lock: String,
    pub holder: String,
}

#[derive(Clone, Debug, Default)]
#[allow(dead_code)]
pub struct Refresh {
    pub skipped: bool,
    pub rc: i32,
    pub secs: u64,
    pub tail: Vec<String>,
    pub failed: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Listing {
    pub rows: Vec<Row>,
    pub download: u64,
    pub list_error: Option<String>,
    pub tail: Vec<String>,
    pub busy: Option<Busy>,
    pub refresh: Option<Refresh>,
    pub reboot_required: bool,
    pub reboot_reasons: Vec<String>,
    pub release: Option<String>,
    pub stamp: Option<i64>,
    pub auto: Option<Auto>,
}

static APT_INST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^Inst (\S+) (?:\[([^\]]*)\] )?\((\S+) (.*?) ?\[([^\]]+)\]\)(?:\s*\[.*\])?\s*$").unwrap());
static APT_REBOOT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(linux-image-.*|linux-modules-.*|linux-(generic|virtual|lowlatency|aws|azure|gcp|oracle|kvm|ibm|raspi)(-hwe-[\d.]+)?|libc6|systemd|dbus(-daemon|-system-bus-common)?|linux-firmware|(intel|amd64)-microcode)$").unwrap()
});
static RPM_REBOOT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(kernel(-rt|-uek)?(-core|-modules(-core|-extra)?)?|glibc|systemd|dbus(-broker|-daemon|-libs)?|linux-firmware|microcode_ctl)$").unwrap());
static RPM_ARCH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(.+)\.(x86_64|noarch|aarch64|i[3-6]86|ppc64le|ppc64|s390x|armv7hl|armv7l)$").unwrap());
static ADV1: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\S+)\s+(?:([A-Za-z]+)/)?(Sec\.|security|bugfix|enhancement|newpackage|unspecified|unknown)\s+(\S+)\s*$").unwrap());
static ADV2: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\S+)\s+(security|bugfix|enhancement|newpackage|unspecified)\s+(\S+)\s+(\S+)(?:\s+.*)?$").unwrap());

fn sec<'a>(s: &'a HashMap<String, String>, k: &str) -> &'a str {
    s.get(k).map(|x| x.as_str()).unwrap_or("")
}

fn parse_busy(text: &str) -> Option<Busy> {
    let m = kv(text);
    let pid = m.get("pid").cloned().unwrap_or_default();
    if pid.is_empty() {
        return None;
    }
    let cmd = m.get("cmd").cloned().unwrap_or_default();
    let comm = m.get("comm").cloned().unwrap_or_default();
    let all = format!("{cmd} {comm}");
    let holder = if all.contains("unattended-upgr") {
        "unattended-upgrades".to_owned()
    } else if all.contains("apt.systemd.daily") {
        "apt.systemd.daily".to_owned()
    } else if all.contains("dnf-automatic") {
        "dnf-automatic".to_owned()
    } else if all.contains("yum-cron") {
        "yum-cron".to_owned()
    } else if all.to_lowercase().contains("packagekit") {
        "PackageKit".to_owned()
    } else {
        cmd.split_whitespace()
            .find(|t| !t.starts_with('-') && !t.rsplit('/').next().unwrap_or("").starts_with("python"))
            .map(|t| t.rsplit('/').next().unwrap_or(t).to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or(comm)
    };
    Some(Busy { pid, lock: m.get("lock").cloned().unwrap_or_default(), holder })
}

fn parse_refresh(s: &HashMap<String, String>) -> Option<Refresh> {
    let r = s.get("REFRESH")?;
    let m = kv(r);
    if m.get("skipped").is_some() {
        return Some(Refresh { skipped: true, ..Default::default() });
    }
    let tail: Vec<String> = sec(s, "REFRESHOUT").lines().map(str::to_owned).filter(|l| !l.trim().is_empty()).collect();
    let rc = m.get("rc").and_then(|x| x.parse().ok()).unwrap_or(0);
    let errs: Vec<&String> = tail.iter().filter(|l| l.starts_with("Err:") || l.starts_with("W: Failed to fetch") || l.starts_with("E: Failed to fetch")).collect();
    let got = tail.iter().any(|l| l.starts_with("Hit:") || l.starts_with("Get:"));
    let failed = rc != 0 || (!errs.is_empty() && (!got || errs.iter().any(|l| l.contains("security"))));
    Some(Refresh { skipped: false, rc, secs: m.get("secs").and_then(|x| x.parse().ok()).unwrap_or(0), tail, failed })
}

fn source_of(origin: &str) -> String {
    // "Ubuntu:24.04/noble-security" → "noble-security"; third-party origins
    // such as "Docker CE:jammy" stay whole so the vendor shows.
    let o = origin.trim();
    match o.rfind('/') {
        Some(i) => o[i + 1..].to_owned(),
        None => o.to_owned(),
    }
}

pub fn parse_apt(s: &HashMap<String, String>) -> Listing {
    let mut l = Listing::default();
    let mut sizes: HashMap<String, u64> = HashMap::new();
    for line in sec(s, "URIS").lines() {
        let mut it = line.split_whitespace();
        if let (Some(f), Some(sz)) = (it.next(), it.next().and_then(|x| x.parse::<u64>().ok())) {
            if f.ends_with(".deb") {
                *sizes.entry(f.split('_').next().unwrap_or(f).to_owned()).or_default() += sz;
            }
        }
    }
    let sim = sec(s, "SIM");
    for line in sim.lines() {
        if l.list_error.is_none() {
            if let Some(e) = line.strip_prefix("E: ") {
                l.list_error = Some(e.to_owned());
            }
        }
        let Some(c) = APT_INST.captures(line) else { continue };
        let name = c[1].to_owned();
        let size = sizes.get(&name).copied().unwrap_or(0);
        l.download += size;
        let Some(current) = c.get(2).map(|m| m.as_str().to_owned()) else { continue };
        let origins: Vec<&str> = c[4].split(',').map(str::trim).collect();
        let security = origins.iter().any(|o| o.to_lowercase().contains("security"));
        let origin = origins.iter().find(|o| o.to_lowercase().contains("security")).or(origins.first()).copied().unwrap_or("");
        l.rows.push(Row {
            id: name.clone(),
            needs_reboot: APT_REBOOT.is_match(&name),
            name,
            arch: c[5].to_owned(),
            current,
            next: c[3].to_owned(),
            source: source_of(origin),
            security,
            kind: if security { "Security" } else { "Regular" },
            severity: None,
            size,
        });
    }
    let rc: i32 = kv(sec(s, "SIMRC")).get("rc").and_then(|x| x.parse().ok()).unwrap_or(0);
    if rc != 0 && l.list_error.is_none() {
        l.list_error = Some(format!("apt-get -s upgrade exited with {rc}"));
    }
    let lines: Vec<&str> = sim.lines().filter(|x| !x.trim().is_empty()).collect();
    l.tail = lines[lines.len().saturating_sub(8)..].iter().map(|x| x.to_string()).collect();
    let rb = sec(s, "REBOOT");
    l.reboot_required = kv(rb).get("required").is_some_and(|v| v == "yes");
    l.reboot_reasons = dedup(kv_all(rb, "pkg").into_iter().map(str::to_owned).collect());
    static NEW: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"New release '([^']+)' available").unwrap());
    l.release = NEW.captures(sec(s, "RELEASE")).map(|c| c[1].to_owned());
    l
}

fn dedup(mut v: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    v.retain(|x| seen.insert(x.clone()));
    v
}

pub fn parse_rpm(s: &HashMap<String, String>, mgr: Mgr) -> Listing {
    let mut l = Listing::default();
    let mut rows: Vec<(String, String, String, String)> = vec![]; // name, arch, next, repo
    let mut remembered: Option<(String, String)> = None;
    for line in sec(s, "CHECK").lines() {
        if line.to_lowercase().starts_with("obsoleting packages") {
            break;
        }
        let t: Vec<&str> = line.split_whitespace().collect();
        let na = |tok: &str| RPM_ARCH.captures(tok).map(|c| (c[1].to_owned(), c[2].to_owned()));
        match t.len() {
            3 => {
                if let Some((n, a)) = na(t[0]) {
                    rows.push((n, a, t[1].to_owned(), t[2].to_owned()));
                    remembered = None;
                }
            }
            1 => remembered = na(t[0]),
            2 if line.starts_with(char::is_whitespace) => {
                if let Some((n, a)) = remembered.take() {
                    rows.push((n, a, t[0].to_owned(), t[1].to_owned()));
                }
            }
            _ => {}
        }
    }
    let mut seen = std::collections::HashSet::new();
    rows.retain(|r| seen.insert(format!("{}.{}", r.0, r.1)));
    let installed: HashMap<String, String> = sec(s, "INSTALLED").lines().filter_map(|x| x.split_once(' ').map(|(a, b)| (a.to_owned(), b.trim().to_owned()))).collect();
    let sizes: HashMap<String, u64> = sec(s, "SIZES").lines().filter_map(|x| x.split_once(' ').and_then(|(a, b)| Some((a.to_owned(), b.trim().parse().ok()?)))).collect();
    // Advisories per package: max type and severity.
    let rank_t = |t: &str| match t {
        "security" => 3,
        "bugfix" => 2,
        "enhancement" => 1,
        _ => 0,
    };
    let rank_s = |t: &str| match t {
        "critical" => 4,
        "important" => 3,
        "moderate" => 2,
        "low" => 1,
        _ => 0,
    };
    let mut adv: HashMap<String, (String, String)> = HashMap::new();
    for line in sec(s, "ADVISORIES").lines() {
        let (ty, sev, nevra) = if let Some(c) = ADV1.captures(line) {
            (c[3].to_lowercase(), c.get(2).map(|m| m.as_str().to_lowercase()).unwrap_or_default(), c[4].to_owned())
        } else if let Some(c) = ADV2.captures(line) {
            (c[2].to_lowercase(), c[3].to_lowercase(), c[4].to_owned())
        } else {
            continue;
        };
        let ty = match ty.as_str() {
            "sec." | "security" => "security",
            "bugfix" => "bugfix",
            "enhancement" => "enhancement",
            _ => "other",
        }
        .to_owned();
        let sev = if sev == "medium" { "moderate".to_owned() } else { sev };
        let sev = if rank_s(&sev) > 0 { sev } else { String::new() };
        let base = match nevra.rfind('.') {
            Some(i) => &nevra[..i],
            None => nevra.as_str(),
        };
        let parts: Vec<&str> = base.split('-').collect();
        if parts.len() < 3 {
            continue;
        }
        let name = parts[..parts.len() - 2].join("-");
        let e = adv.entry(name).or_insert((String::new(), String::new()));
        if rank_t(&ty) >= rank_t(&e.0) {
            e.0 = ty;
        }
        if rank_s(&sev) > rank_s(&e.1) {
            e.1 = sev;
        }
    }
    for (name, arch, next, repo) in rows {
        let id = format!("{name}.{arch}");
        let (ty, sev) = adv.get(&name).cloned().unwrap_or_default();
        let size = sizes.get(&name).copied().unwrap_or(0);
        l.download += size;
        l.rows.push(Row {
            current: installed.get(&id).cloned().unwrap_or_default(),
            needs_reboot: RPM_REBOOT.is_match(&name),
            security: ty == "security",
            kind: match ty.as_str() {
                "security" => "Security",
                "bugfix" => "Bug fix",
                "enhancement" => "Enhancement",
                _ => "Regular",
            },
            severity: (!sev.is_empty()).then_some(sev),
            id,
            name,
            arch,
            next,
            source: repo,
            size,
        });
    }
    let rc: i32 = kv(sec(s, "CHECKRC")).get("rc").and_then(|x| x.parse().ok()).unwrap_or(0);
    if rc != 0 && rc != 100 {
        l.list_error = Some(format!("{} check-update exited with {rc}", mgr.label()));
        let lines: Vec<&str> = sec(s, "CHECK").lines().filter(|x| !x.trim().is_empty()).collect();
        l.tail = lines[lines.len().saturating_sub(8)..].iter().map(|x| x.to_string()).collect();
    }
    let rb = sec(s, "REBOOT");
    let m = kv(rb);
    match m.get("needsRestarting").map(|x| x.as_str()) {
        Some("1") => {
            l.reboot_required = true;
            l.reboot_reasons = dedup(kv_all(rb, "pkg").into_iter().map(str::to_owned).collect());
        }
        Some("0") => {}
        _ => {
            let newest = m.get("newest").cloned().unwrap_or_default();
            let newest = newest.trim_start_matches("kernel-core-").trim_start_matches("kernel-");
            let running = m.get("running").cloned().unwrap_or_default();
            if !newest.is_empty() && !running.is_empty() && newest != running {
                l.reboot_required = true;
                l.reboot_reasons = vec!["kernel".into()];
            }
        }
    }
    l
}

/// Parses a list/check run. None when the output is incomplete.
pub fn parse_listing(out: &str, mgr: Mgr) -> Option<Listing> {
    let s = crate::remote::sections(out);
    if !s.contains_key("END") {
        return None;
    }
    let mut l = if mgr == Mgr::Apt { parse_apt(&s) } else { parse_rpm(&s, mgr) };
    let sev = |r: &Row| match r.severity.as_deref() {
        Some("critical") => 4,
        Some("important") => 3,
        Some("moderate") => 2,
        Some("low") => 1,
        _ => 0,
    };
    l.rows.sort_by(|a, b| sev(b).cmp(&sev(a)).then(a.name.cmp(&b.name)));
    l.busy = parse_busy(sec(&s, "BUSY"));
    l.refresh = parse_refresh(&s);
    l.stamp = sec(&s, "STAMP").trim().parse().ok();
    l.auto = s.get("AUTO").map(|a| Auto::parse(a, mgr));
    Some(l)
}

pub fn parse_auto_only(out: &str, mgr: Mgr) -> Option<Auto> {
    let s = crate::remote::sections(out);
    s.contains_key("END").then(|| Auto::parse(sec(&s, "AUTO"), mgr))
}

// ---- automatic updates ----

#[derive(Clone, Debug, Default)]
pub struct Auto {
    pub tool: String,
    pub installed: bool,
    pub on: bool,
    pub off_reason: Option<&'static str>,
    pub ours: bool,
    pub set_in: String,
    pub systemd: bool,
    pub read_only: bool,
    pub enable_zero: bool,
    pub dnf5: bool,
    pub server_unit: Option<String>,
    pub reboot: bool,
    pub reboot_time: String,
    pub extras: Vec<String>,
    pub last_run: Option<String>,
    pub next_run: Option<String>,
    pub last_result: Option<String>,
    pub last_installed: Option<usize>,
    pub managed_by: Option<String>,
    pub scheduled: Option<(String, i64)>,
    pub tz: String,
}

fn truthy(v: &str) -> bool {
    matches!(v.to_lowercase().as_str(), "yes" | "true" | "1" | "on")
}

fn usec_time(v: Option<&String>) -> Option<String> {
    v.map(|x| x.trim().to_owned()).filter(|x| !x.is_empty() && x != "n/a" && x != "0")
}

impl Auto {
    pub fn parse(text: &str, mgr: Mgr) -> Auto {
        let m = kv(text);
        let g = |k: &str| m.get(k).cloned().unwrap_or_default();
        let mut a = Auto {
            tool: g("tool"),
            installed: g("installed") == "yes",
            ours: m.contains_key("ours"),
            systemd: g("systemd") != "no",
            last_run: usec_time(m.get("LastTriggerUSec")),
            next_run: usec_time(m.get("NextElapseUSecRealtime")),
            last_result: usec_time(m.get("Result")),
            tz: g("tz"),
            ..Default::default()
        };
        let agent = g("managedAgent");
        let mark = g("managedMark").to_lowercase();
        a.managed_by = if agent == "puppet" || mark.contains("puppet") {
            Some("Puppet".into())
        } else if agent == "chef-client" || mark.contains("chef") {
            Some("Chef".into())
        } else if agent == "salt-minion" || mark.contains("salt") {
            Some("Salt".into())
        } else if mark.contains("ansible") {
            Some("Ansible".into())
        } else {
            None
        };
        static SCHED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""([^"]*)"\s+(\d+)"#).unwrap());
        if let Some(c) = SCHED.captures(&g("scheduled")) {
            let at = c[2].parse::<u64>().unwrap_or(0);
            if !c[1].is_empty() && at > 0 && at < u64::MAX / 2 {
                a.scheduled = Some((c[1].to_owned(), (at / 1_000_000) as i64));
            }
        }
        match mgr {
            Mgr::Apt => {
                let num = |v: String| if v == "always" { 1 } else { v.parse::<i64>().unwrap_or(0) };
                let interval = num(g("uu"));
                let timer = g("timer");
                a.enable_zero = g("enable") == "0";
                a.off_reason = if !a.installed {
                    Some("unattended-upgrades is not installed")
                } else if a.enable_zero {
                    Some("daily apt jobs are off on this server (APT::Periodic::Enable \"0\")")
                } else if interval < 1 {
                    Some("turned off on this server")
                } else if timer == "masked" {
                    Some("the daily timer is masked")
                } else if timer == "disabled" {
                    Some("the daily timer is disabled")
                } else if !a.systemd && g("cron") != "yes" {
                    Some("nothing runs the daily job on this server")
                } else {
                    None
                };
                a.on = a.off_reason.is_none();
                a.set_in = g("uuFile");
                a.reboot = truthy(&g("reboot"));
                a.reboot_time = g("rebootTime");
                static LIST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"^Unattended-Upgrade::(Allowed-Origins|Origins-Pattern|Package-Blacklist):: "(.*)";$"#).unwrap());
                let mut extras = vec![];
                for l in kv_all(text, "list") {
                    let Some(c) = LIST.captures(l) else { continue };
                    if &c[1] == "Package-Blacklist" {
                        continue;
                    }
                    if let Some(x) = classify_origin(&c[2]) {
                        extras.push(x);
                    }
                }
                a.extras = dedup(extras);
                let logs = kv_all(text, "log");
                a.last_installed = logs.iter().rev().find_map(|l| {
                    if let Some((_, pk)) = l.split_once("Packages that will be upgraded:") {
                        Some(pk.split_whitespace().count())
                    } else if l.contains("No packages found") {
                        Some(0)
                    } else {
                        None
                    }
                });
            }
            Mgr::Dnf => {
                a.dnf5 = m.contains_key("dnf5");
                let unit = |u: &str| g(&format!("unit.{u}")) == "enabled";
                let apply = truthy(&g("conf.apply_updates"));
                let ours_on = unit("rigs-security-updates");
                a.server_unit = if unit("dnf-automatic-install") {
                    Some("dnf-automatic-install".into())
                } else if apply && unit("dnf5-automatic") {
                    Some("dnf5-automatic".into())
                } else if apply && unit("dnf-automatic") {
                    Some("dnf-automatic".into())
                } else {
                    None
                };
                a.on = a.installed && (ours_on || a.server_unit.is_some()) && a.systemd;
                a.off_reason = if !a.installed {
                    Some("dnf-automatic is not installed")
                } else if !a.systemd {
                    Some("this server has no systemd")
                } else if !a.on {
                    Some("no timer installs updates")
                } else {
                    None
                };
                a.set_in = if ours_on { "rigs-security-updates.timer".into() } else { a.server_unit.clone().map(|u| format!("{u}.timer")).unwrap_or_default() };
                if !(a.ours || g("conf.upgrade_type") == "security") {
                    a.extras = vec!["all updates".into()];
                }
                a.reboot = !a.ours && !matches!(g("conf.reboot").as_str(), "" | "never");
            }
            Mgr::Yum => {
                a.read_only = true;
                a.on = a.installed && g("yumCron") == "enabled" && truthy(&g("conf.apply_updates"));
                a.off_reason = (!a.on).then_some(if a.installed { "yum-cron does not apply updates" } else { "yum-cron is not installed" });
                if g("conf.update_cmd") != "security" {
                    a.extras = vec!["all updates".into()];
                }
            }
        }
        a
    }
}

/// What an unattended-upgrades origin adds beyond security updates.
fn classify_origin(v: &str) -> Option<String> {
    let l = v.to_lowercase();
    if l.contains("-security") || l.contains("label=debian-security") {
        return None;
    }
    if l.is_empty() || l.contains("=*") || l.ends_with(":*") || l == "*" {
        return Some("every source".into());
    }
    if l.contains("-proposed") {
        return Some("proposed updates".into());
    }
    if l.contains("-updates") {
        return Some("stable updates (-updates)".into());
    }
    if l.contains("-backports") {
        return Some("backports".into());
    }
    // `${distro_id}:${distro_codename}`: the release pocket, which does not change on Ubuntu.
    if l == "${distro_id}:${distro_codename}" || l.starts_with("origin=${distro_id},codename=${distro_codename}") && !l.contains("label") {
        return if l.contains("debian") { Some("Debian point releases".into()) } else { None };
    }
    Some(v.to_owned())
}

// ---- release offers ----

pub struct ReleaseOffer {
    pub to: String,
    pub guide: &'static str,
    pub support: Option<&'static str>,
}

pub fn release_offer(d: &Detect, mgr: Mgr, l: &Listing) -> Option<ReleaseOffer> {
    let fam = d.family();
    if mgr == Mgr::Apt && fam == "ubuntu" {
        let to = l.release.clone()?;
        let mm = |v: &str| v.split('.').take(2).collect::<Vec<_>>().join(".");
        if mm(&to) == mm(&d.version_id) {
            return None;
        }
        let support = match d.version_id.as_str() {
            "20.04" => Some("Ubuntu 20.04 standard support ended May 2025."),
            "22.04" => Some("Ubuntu 22.04 standard support ends May 2027."),
            "24.04" => Some("Ubuntu 24.04 standard support ends May 2029."),
            _ => None,
        };
        return Some(ReleaseOffer { to: format!("Ubuntu {to}"), guide: "https://ubuntu.com/server/docs/how-to/software/upgrade-your-release/", support });
    }
    let major = d.version_id.split('.').next().unwrap_or("");
    let (to, guide, support): (&str, &'static str, Option<&'static str>) = match (fam, major) {
        ("debian", "11") => ("Debian 12", "https://www.debian.org/releases/bookworm/release-notes/upgrading.en.html", None),
        ("debian", "12") => ("Debian 13", "https://www.debian.org/releases/trixie/release-notes/upgrading.en.html", Some("Debian 12 regular security support ended 11 July 2026 (LTS until June 2028).")),
        ("rocky", "8") => ("Rocky Linux 9", "https://docs.rockylinux.org/guides/update_versions/", None),
        ("rocky", "9") => ("Rocky Linux 10", "https://docs.rockylinux.org/guides/update_versions/", None),
        ("almalinux", "8") => ("AlmaLinux 9", "https://wiki.almalinux.org/elevate/ELevate-quickstart-guide.html", Some("AlmaLinux 8 is supported until 31 May 2029.")),
        ("almalinux", "9") => ("AlmaLinux 10", "https://wiki.almalinux.org/elevate/ELevate-quickstart-guide.html", Some("AlmaLinux 9 is supported until 31 May 2032.")),
        ("rhel", "8") => ("RHEL 9", "https://docs.redhat.com/en/documentation/red_hat_enterprise_linux/9/html/upgrading_from_rhel_8_to_rhel_9/", None),
        ("rhel", "9") => ("RHEL 10", "https://docs.redhat.com/en/documentation/red_hat_enterprise_linux/9/html/upgrading_from_rhel_8_to_rhel_9/", None),
        ("amzn", "2") => ("Amazon Linux 2023", "https://docs.aws.amazon.com/linux/al2/ug/prepare-for-al2023.html", Some("Amazon Linux 2 reached end of life on 30 June 2026.")),
        _ => return None,
    };
    Some(ReleaseOffer { to: to.into(), guide, support })
}

// ---- errors ----

pub struct Failure {
    pub kind: &'static str,
    pub cause: &'static str,
    pub fix: &'static str,
}

pub fn classify(text: &str) -> Failure {
    static RULES: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
        [
            ("no_sudo", r"(?i)is not in the sudoers file|not allowed to execute|may not run sudo|afraid I can'?t do that|is not allowed to run sudo"),
            ("sudo_password_wrong", r"(?i)incorrect password attempt|incorrect authentication attempt|Sorry, try again|Authentication failed"),
            ("sudo_password_needed", r"(?i)a password is required|interactive authentication is required|authentication is required|no tty present and no askpass|a terminal is required"),
            ("lock_busy", r"(?i)Could not get lock|Unable to acquire the dpkg frontend lock|is another process using it|Waiting for process with pid|Another app is currently holding the yum lock|waiting for (the )?(dpkg|rpm|yum|dnf)? ?lock"),
            ("dpkg_interrupted", r"(?i)dpkg was interrupted"),
            ("disk_full", r"(?i)No space left on device|Disk quota exceeded|You don't have enough free space|not enough free (disk )?space|Disk Requirements"),
            ("gpg", r"(?i)NO_PUBKEY|GPG check FAILED|EXPKEYSIG|KEYEXPIRED|GPG error|is not signed|signatures? (couldn't be verified|were invalid)|Public key for .* is not installed|The GPG keys listed for the .* repository"),
            ("repo_eol", r"(?i)does not have a Release file|no longer has a Release file|404\s+Not Found|Status code: 404|Cannot find a valid baseurl|repository .* no longer"),
            ("network", r"(?i)Could not connect to|Temporary failure resolving|Could not resolve|Failed to fetch|Connection timed out|Curl error|Cannot download repomd\.xml|Failed to download metadata|Network is unreachable|Connection refused|Some index files failed to download"),
            ("broken_deps", r"(?im)Unable to satisfy dependencies|unmet dependencies|Conflicts:|held broken packages|conflicting requests|Depends:.*but it is not going to be installed|nothing provides|Depsolve Error|^\s*Problem: "),
            ("timeout", r"(?i)command timed out|timed out after|\btimeout\b"),
        ]
        .into_iter()
        .map(|(k, r)| (k, Regex::new(r).unwrap()))
        .collect()
    });
    let kind = RULES.iter().find(|(_, r)| r.is_match(text)).map(|(k, _)| *k).unwrap_or("other");
    failure(kind)
}

pub fn failure(kind: &'static str) -> Failure {
    let (cause, fix) = match kind {
        "no_sudo" => ("This login cannot use sudo on this server", "Connect as a user with sudo, or ask the server admin."),
        "sudo_password_wrong" => ("sudo did not accept the password", "Try again and type the sudo password."),
        "sudo_password_needed" => ("sudo needs a password", "Try again and type the sudo password."),
        "network" => ("The package mirror did not answer", "Check the server's internet access and DNS, then try again."),
        "repo_eol" => ("This OS release no longer gets updates from its mirror", "Move the server to a supported release, or point it at an archive mirror."),
        "gpg" => ("A repository's signing key is missing or changed", "Import the repository's current key, or disable that repository."),
        "dpkg_interrupted" => ("A previous install was interrupted and left the package database half-configured", "Use Repair and retry, which runs sudo dpkg --configure -a first."),
        "disk_full" => ("Not enough disk space on the server", "Free some space (for example sudo apt-get clean), then check again."),
        "broken_deps" => ("A package conflict needs a manual fix", "Fix the conflict in the terminal (sudo apt-get -f install or dnf distro-sync), then check again."),
        "timeout" => ("The server did not answer in time", "The check can take a few minutes on a slow mirror. Try again."),
        "lock_busy" => ("Another update is running on this server", "Wait until the other update ends, then try again."),
        "interrupted" => ("The update stopped before it finished: the server restarted, or the run was stopped", "Check again to see what is installed. If dpkg says it was interrupted, use Repair and retry."),
        "job_lost" => ("The run's folder on the server is gone (runs are kept for a day after they end)", "Check again to see what is installed now."),
        _ => ("The command failed", "Read the output below, fix the cause in the terminal, then try again."),
    };
    Failure { kind, cause, fix }
}

/// Services that restart when these packages update.
pub fn restart_labels(names: &[String]) -> Vec<&'static str> {
    static RULES: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
        [
            (r"^openssh-server$", "ssh"),
            (r"^(docker-ce|docker-engine|docker\.io|moby-engine|containerd|containerd\.io)$", "docker (its containers stop for a moment)"),
            (r"^nginx(-core|-full|-light|-extras)?$", "nginx"),
            (r"^(apache2(-bin)?|httpd)$", "apache"),
            (r"^(mysql-server|mysql-community-server|mariadb-server.*)$", "mysql / mariadb"),
            (r"^postgresql(-\d+)?(-server)?$", "postgresql"),
            (r"^redis(-server)?$", "redis"),
            (r"^php[\d.]*-fpm$", "php-fpm"),
            (r"^(mongodb-org-server|mongodb-server)$", "mongodb"),
            (r"^memcached$", "memcached"),
            (r"^haproxy$", "haproxy"),
            (r"^(postfix|exim4-daemon-(light|heavy))$", "mail"),
            (r"^(bind9|bind)$", "dns (bind)"),
            (r"^fail2ban$", "fail2ban"),
            (r"^(cron|cronie)$", "cron"),
            (r"^rsyslog$", "rsyslog"),
            (r"^(chrony|ntp|ntpsec)$", "time sync"),
            (r"^snapd$", "snapd"),
        ]
        .into_iter()
        .map(|(r, l)| (Regex::new(r).unwrap(), l))
        .collect()
    });
    let mut out = vec![];
    for n in names {
        let base = n.split('.').next().unwrap_or(n);
        for (r, l) in RULES.iter() {
            if (r.is_match(n) || r.is_match(base)) && !out.contains(l) {
                out.push(*l);
            }
        }
    }
    out
}

/// `<1e6: kB`, `<1e9: MB`, else GB (decimal, like apt).
pub fn fmt_size(b: u64) -> String {
    let f = b as f64;
    if f < 1e6 {
        format!("{} kB", ((f / 1e3).round() as u64).max(1))
    } else if f < 1e9 {
        format!("{:.0} MB", f / 1e6)
    } else {
        format!("{:.1} GB", f / 1e9)
    }
}

// ---- running jobs ----

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StepState {
    Waiting,
    Running,
    Done,
    Warn,
    Failed,
}

#[derive(Clone, Debug)]
pub struct Step {
    pub key: String,
    pub state: StepState,
    pub started: Option<u64>,
    pub secs: Option<u64>,
}

pub fn step_label(key: &str) -> &'static str {
    match key {
        "repair" => "Finish the interrupted install",
        "refresh" => "Refresh package lists",
        "download" => "Download packages",
        "install" => "Install",
        "reboot" => "Check if a reboot is needed",
        "settings" => "Write the settings",
        "timers" => "Turn on the daily timers",
        "service" => "Write the service",
        "window" => "Set the install time",
        "reload" => "Reload systemd",
        "log" => "Write to the system log",
        _ => "Step",
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LineKind {
    Plain,
    Cmd,
    Err,
    Dim,
    Note,
}

#[derive(Clone, Debug)]
pub struct Progress {
    pub mgr: Mgr,
    pub steps: Vec<Step>,
    pub total: u32,
    pub set_up: u32,
    pub downloads: u32,
    pub dl_size: Option<String>,
    pub current: Option<String>,
    pub wait: Option<(String, u64)>,
    pub lock_busy: bool,
    pub result: Option<i32>,
    pub reboot: Option<bool>,
    pub reboot_pkgs: Vec<String>,
    pub warn_refresh: bool,
    pub lines: Vec<(String, LineKind)>,
    in_install: bool,
    current_step: Option<String>,
}

static STEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^==> STEP (\w+) (\d+)$").unwrap());
static END: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^==> END (\w+) rc=(\d+) (\d+)$").unwrap());
static WAIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^WAIT pid=(\d*) waited=(\d+) comm=(.*?) cmd=(.*)$").unwrap());
static RESULT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^RESULT (?:step=\w+ )?rc=(\d+)$").unwrap());
static APT_TOTAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\d+) upgraded, (\d+) newly installed").unwrap());
static APT_NEED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^Need to get (.+?) of archives\.?$").unwrap());
static APT_SETUP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:Unpacking|Setting up) (\S+?)(?::\S+)? \(").unwrap());
static DNF_DL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^Total download size: (.+)$").unwrap());
static DNF_PKG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(?:\[\s*\d+/\d+\]\s+)?(Upgrading|Installing|Updating|Reinstalling)\s*:?\s+(\S+)(?:.*?\s(\d+)/(\d+))?\s*$").unwrap());
static ERR_LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(E: |Error|dpkg: error|Errors were encountered|\s+-\s+Curl error)").unwrap());
static DIM_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(W: |Hit:|Ign:|Get:|\(Reading database|Reading package lists|Building dependency tree|Reading state information|Preparing to unpack|\(\d+/\d+\): )").unwrap()
});

impl Progress {
    pub fn new(mgr: Mgr, apply: bool, repair: bool) -> Progress {
        let keys: Vec<&str> = if !apply {
            vec![]
        } else if mgr == Mgr::Apt {
            if repair { vec!["repair", "refresh", "download", "install", "reboot"] } else { vec!["refresh", "download", "install", "reboot"] }
        } else {
            vec!["refresh", "download", "install", "reboot"]
        };
        Progress {
            mgr,
            steps: keys.into_iter().map(|k| Step { key: k.into(), state: StepState::Waiting, started: None, secs: None }).collect(),
            total: 0,
            set_up: 0,
            downloads: 0,
            dl_size: None,
            current: None,
            wait: None,
            lock_busy: false,
            result: None,
            reboot: None,
            reboot_pkgs: vec![],
            warn_refresh: false,
            lines: vec![],
            in_install: false,
            current_step: None,
        }
    }

    fn step_mut(&mut self, key: &str) -> &mut Step {
        if let Some(i) = self.steps.iter().position(|s| s.key == key) {
            return &mut self.steps[i];
        }
        self.steps.push(Step { key: key.into(), state: StepState::Waiting, started: None, secs: None });
        self.steps.last_mut().unwrap()
    }

    fn start(&mut self, key: &str, at: u64) {
        let s = self.step_mut(key);
        if s.state == StepState::Waiting {
            s.state = StepState::Running;
            s.started = Some(at);
        }
    }

    fn finish(&mut self, key: &str, ok: bool, at: u64) {
        let s = self.step_mut(key);
        if matches!(s.state, StepState::Running | StepState::Waiting) {
            s.state = if ok { StepState::Done } else { StepState::Failed };
            s.secs = s.started.map(|st| at.saturating_sub(st));
        }
    }

    /// Feeds one log line (without the newline).
    pub fn feed(&mut self, raw: &str) {
        let line = raw.trim_end_matches('\r');
        // apt progress uses \r inside a line; keep the last part.
        let line = line.rsplit('\r').next().unwrap_or(line);
        if let Some(c) = STEP.captures(line) {
            let (key, at) = (c[1].to_owned(), c[2].parse().unwrap_or(0));
            self.current_step = Some(key.clone());
            if key == "install" && self.steps.iter().any(|s| s.key == "download") {
                self.in_install = true;
                if self.mgr == Mgr::Apt {
                    self.start("download", at);
                } else {
                    self.start("refresh", at);
                }
            } else {
                self.start(&key, at);
            }
            return;
        }
        if let Some(c) = END.captures(line) {
            let (key, rc, at): (String, i32, u64) = (c[1].to_owned(), c[2].parse().unwrap_or(1), c[3].parse().unwrap_or(0));
            if key == "install" && self.in_install {
                self.in_install = false;
                for k in ["refresh", "download", "install"] {
                    let running = self.steps.iter().any(|s| s.key == k && s.state == StepState::Running);
                    let waiting = self.steps.iter().any(|s| s.key == k && s.state == StepState::Waiting);
                    if rc == 0 && (running || waiting) {
                        if waiting {
                            self.start(k, at);
                        }
                        self.finish(k, true, at);
                    } else if rc != 0 && running && k != "install" {
                        self.finish(k, true, at);
                    }
                }
                if rc != 0 {
                    self.start("install", at);
                    self.finish("install", false, at);
                }
            } else {
                self.finish(&key, rc == 0, at);
            }
            return;
        }
        if let Some(c) = WAIT.captures(line) {
            let holder = if c[4].contains("unattended-upgr") { "unattended-upgrades".to_owned() } else if !c[3].is_empty() { c[3].to_owned() } else { format!("pid {}", &c[1]) };
            let secs = c[2].parse().unwrap_or(0);
            self.lines.push((format!("Waiting for another package tool to finish ({holder}, {secs} s)"), LineKind::Note));
            self.wait = Some((holder, secs));
            return;
        }
        if line.starts_with("WAIT=done") {
            self.wait = None;
            return;
        }
        if line == "RESULT=lock_busy" {
            self.lock_busy = true;
            return;
        }
        if let Some(c) = RESULT.captures(line) {
            self.result = c[1].parse().ok();
            return;
        }
        if let Some(v) = line.strip_prefix("REBOOT=") {
            self.reboot = Some(v.trim() == "yes");
            return;
        }
        if let Some(v) = line.strip_prefix("REBOOTPKG=") {
            if !self.reboot_pkgs.iter().any(|p| p == v) {
                self.reboot_pkgs.push(v.to_owned());
            }
            return;
        }
        if line.starts_with("W: apt-get update exited") {
            self.warn_refresh = true;
            if let Some(s) = self.steps.iter_mut().find(|s| s.key == "refresh") {
                s.state = StepState::Warn;
            }
        }
        if self.in_install {
            match self.mgr {
                Mgr::Apt => {
                    if let Some(c) = APT_TOTAL.captures(line) {
                        self.total = c[1].parse::<u32>().unwrap_or(0) + c[2].parse::<u32>().unwrap_or(0);
                    } else if let Some(c) = APT_NEED.captures(line) {
                        self.dl_size = Some(c[1].to_owned());
                    } else if line.starts_with("Get:") {
                        self.downloads += 1;
                    } else if line.starts_with("Fetched ") || line.starts_with("(Reading database") || line.starts_with("Preparing to unpack") || line.starts_with("Unpacking ") {
                        let now = self.steps.iter().find(|s| s.key == "download").and_then(|s| s.started).unwrap_or(0);
                        if self.steps.iter().any(|s| s.key == "download" && s.state == StepState::Running) {
                            self.finish("download", true, now);
                        }
                        self.start("install", now);
                    }
                    if let Some(c) = APT_SETUP.captures(line) {
                        self.current = Some(c[1].to_owned());
                        if line.starts_with("Setting up") {
                            self.set_up += 1;
                        }
                    }
                }
                Mgr::Dnf | Mgr::Yum => {
                    if line.starts_with("Dependencies resolved") || line.starts_with("Transaction Summary") || line.starts_with("Resolving dependencies") || line.starts_with("Nothing to do") {
                        if self.steps.iter().any(|s| s.key == "refresh" && s.state == StepState::Running) {
                            self.finish("refresh", true, 0);
                        }
                    } else if let Some(c) = DNF_DL.captures(line) {
                        self.dl_size = Some(c[1].to_owned());
                    } else if line.starts_with("Downloading Packages") || line.starts_with("Downloading packages") {
                        self.start("download", 0);
                    } else if line.starts_with("Running transaction") {
                        if self.steps.iter().any(|s| s.key == "download" && s.state == StepState::Running) {
                            self.finish("download", true, 0);
                        }
                        self.start("install", 0);
                    }
                    if let Some(c) = DNF_PKG.captures(line) {
                        let name = c[2].to_owned();
                        static NV: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(.+?)-\d.*$").unwrap());
                        self.current = Some(NV.captures(&name).map(|x| x[1].to_owned()).unwrap_or(name));
                        if let (Some(a), Some(b)) = (c.get(3), c.get(4)) {
                            self.set_up = a.as_str().parse().unwrap_or(self.set_up);
                            self.total = b.as_str().parse().unwrap_or(self.total);
                        } else {
                            self.set_up += 1;
                        }
                    }
                }
            }
        }
        if line.starts_with("==> ") {
            return;
        }
        let kind = if line.starts_with("$ ") {
            LineKind::Cmd
        } else if ERR_LINE.is_match(line) {
            LineKind::Err
        } else if DIM_LINE.is_match(line) {
            LineKind::Dim
        } else {
            LineKind::Plain
        };
        if !line.is_empty() || self.lines.last().is_some_and(|l| !l.0.is_empty()) {
            self.lines.push((line.to_owned(), kind));
        }
        if self.lines.len() > 4000 {
            self.lines.drain(..1000);
        }
    }

    pub fn percent(&self) -> f32 {
        let weight = |k: &str| match k {
            "repair" | "refresh" => 10.,
            "download" => 20.,
            "install" => 55.,
            "reboot" => 5.,
            _ => 10.,
        };
        let total: f32 = self.steps.iter().map(|s| weight(&s.key)).sum();
        if total <= 0. {
            return 0.;
        }
        let mut done = 0.;
        for s in &self.steps {
            let w = weight(&s.key);
            done += match s.state {
                StepState::Done | StepState::Warn | StepState::Failed => w,
                StepState::Running if s.key == "install" && self.total > 0 => w * (self.set_up as f32 / self.total as f32).min(1.),
                StepState::Running => w * 0.3,
                StepState::Waiting => 0.,
            };
        }
        (done / total * 100.).clamp(2., 100.)
    }

    pub fn headline(&self) -> String {
        if let Some((h, s)) = &self.wait {
            return format!("Waiting for {h} to finish · {s} s");
        }
        if let Some(s) = self.steps.iter().find(|s| s.state == StepState::Running) {
            if s.key == "install" && self.total > 0 {
                return format!("Installing {} of {}", (self.set_up).min(self.total).max(1), self.total);
            }
            if s.key == "download" && self.downloads > 0 {
                return format!("Downloading · {} file{}{}", self.downloads, if self.downloads == 1 { "" } else { "s" }, self.dl_size.as_ref().map(|x| format!(" of {x}")).unwrap_or_default());
            }
            return format!("{}…", step_label(&s.key));
        }
        if let Some(k) = &self.current_step {
            return format!("{}…", step_label(k));
        }
        "Preparing…".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apt_sim() {
        let out = "===BUSY===\n===SIM===\nInst libudev1 [255.4-1ubuntu8.18] (255.4-1ubuntu8.19 Ubuntu:24.04/noble-updates [arm64])\nInst gpgv [2.4.4-2ubuntu17.6] (2.4.4-2ubuntu17.7 Ubuntu:24.04/noble-updates, Ubuntu:24.04/noble-security [arm64]) []\nInst docker-ce [5:29.6.0-1~ubuntu.22.04~jammy] (5:29.10.2-1~ubuntu.22.04~jammy Docker CE:jammy [amd64])\nInst libnew (1.0 Ubuntu:24.04/noble-updates [arm64])\n===SIMRC===\nrc=0\n===URIS===\ngpgv_2.4.4-2ubuntu17.7_arm64.deb 1000\nlibnew_1.0_arm64.deb 50\n===REBOOT===\nrequired=yes\npkg=libc6\npkg=linux-base\n===RELEASE===\nNew release '26.04.1 LTS' available.\n===STAMP===\n1797191080\n===AUTO===\ntool=unattended-upgrades\ninstalled=yes\nuu=1\nupl=1\nenable=\ntimer=enabled\nsystemd=yes\nlist=Unattended-Upgrade::Allowed-Origins:: \"${distro_id}:${distro_codename}\";\nlist=Unattended-Upgrade::Allowed-Origins:: \"${distro_id}:${distro_codename}-security\";\nscheduled=(st) \"\" 18446744073709551615\n===END===\n";
        let l = parse_listing(out, Mgr::Apt).unwrap();
        assert_eq!(l.rows.len(), 3);
        let g = l.rows.iter().find(|r| r.name == "gpgv").unwrap();
        assert!(g.security);
        assert_eq!(g.source, "noble-security");
        assert_eq!(g.size, 1000);
        let d = l.rows.iter().find(|r| r.name == "docker-ce").unwrap();
        assert_eq!(d.current, "5:29.6.0-1~ubuntu.22.04~jammy");
        assert_eq!(d.source, "Docker CE:jammy");
        assert_eq!(l.download, 1050);
        assert!(l.reboot_required);
        assert_eq!(l.release.as_deref(), Some("26.04.1 LTS"));
        assert_eq!(l.stamp, Some(1797191080));
        let a = l.auto.unwrap();
        assert!(a.on);
        assert!(a.extras.is_empty());
        assert!(a.scheduled.is_none());
        assert!(l.busy.is_none());
    }

    #[test]
    fn rpm_check() {
        let out = "===BUSY===\n===CHECK===\n\nkernel.x86_64   5.14.0-427.el9   baseos\nvery-long-package-name.noarch\n                 1.2-3.el9        appstream\nObsoleting Packages\nfoo.x86_64 1 2\n===CHECKRC===\nrc=100\n===ADVISORIES===\nRLSA-2024:1 Important/Sec. kernel-5.14.0-427.el9.x86_64\n===SIZES===\nkernel 1234\n===INSTALLED===\nkernel.x86_64 5.14.0-362.el9\n===REBOOT===\nrunning=5.14.0-362.el9.x86_64\nnewest=kernel-5.14.0-362.el9.x86_64\n===END===\n";
        let l = parse_listing(out, Mgr::Dnf).unwrap();
        assert_eq!(l.rows.len(), 2);
        assert_eq!(l.rows[0].name, "kernel");
        assert!(l.rows[0].security);
        assert_eq!(l.rows[0].severity.as_deref(), Some("important"));
        assert_eq!(l.rows[0].current, "5.14.0-362.el9");
        assert!(l.list_error.is_none());
        assert!(!l.reboot_required);
    }

    #[test]
    fn progress_apt() {
        let mut p = Progress::new(Mgr::Apt, true, false);
        for l in "==> STEP refresh 100\n$ sudo apt-get update\nHit:1 x\n==> END refresh rc=0 105\n==> STEP install 105\n2 upgraded, 0 newly installed, 0 to remove\nGet:1 x\nFetched 1 MB in 1s (1 MB/s)\nSetting up tmux (3.4)\nSetting up gpgv:arm64 (2.4)\n==> END install rc=0 120\n==> STEP reboot 120\nREBOOT=no\n==> END reboot rc=0 120\nRESULT rc=0".lines() {
            p.feed(l);
        }
        assert!(p.steps.iter().all(|s| s.state == StepState::Done), "{:?}", p.steps);
        assert_eq!(p.result, Some(0));
        assert_eq!(p.set_up, 2);
        assert_eq!(p.reboot, Some(false));
        assert!(p.lines.iter().all(|l| !l.0.starts_with("==>")));
    }

    #[test]
    fn classifier() {
        assert_eq!(classify("E: Could not get lock /var/lib/dpkg/lock-frontend").kind, "lock_busy");
        assert_eq!(classify("E: dpkg was interrupted, you must manually run").kind, "dpkg_interrupted");
        assert_eq!(classify("nothing").kind, "other");
    }

    #[test]
    fn manager() {
        let d = Detect::parse("===KERNEL===\nkernel=Linux\n===OS===\nid=ubuntu\nversionId=24.04\n===PKG===\npkg=apt-get\n===ACCESS===\nsudo=nopass\n===END===\n").unwrap();
        assert_eq!(d.manager(), Some(Mgr::Apt));
        assert_eq!(d.family(), "ubuntu");
    }
}

#[cfg(test)]
mod real {
    /// `RIGS_LIST=<file with list output> cargo test real_listing -- --nocapture`
    #[test]
    fn real_listing() {
        let Ok(p) = std::env::var("RIGS_LIST") else { return };
        let out = std::fs::read_to_string(p).unwrap();
        let l = super::parse_listing(&out, super::Mgr::Apt).expect("complete");
        for r in &l.rows {
            println!("{:28} {:>10} {} -> {} [{}] sec={} reboot={}", r.name, r.size, r.current, r.next, r.source, r.security, r.needs_reboot);
        }
        let a = l.auto.unwrap();
        println!("rows={} download={} reboot={} {:?} release={:?} stamp={:?} busy={:?}", l.rows.len(), super::fmt_size(l.download), l.reboot_required, l.reboot_reasons, l.release, l.stamp, l.busy.map(|b| b.holder));
        println!("auto on={} reason={:?} set_in={} extras={:?} last={:?} next={:?} result={:?} installed={:?} sched={:?} tz={}", a.on, a.off_reason, a.set_in, a.extras, a.last_run, a.next_run, a.last_result, a.last_installed, a.scheduled, a.tz);
    }
}
