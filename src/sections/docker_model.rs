//! Docker: data types, the shell scripts sent to the server, and the parsers
//! for their output (docker CLI `{{json}}` rows, `key=value` probe sections).

use serde_json::Value;
use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;

pub const PATHFIX: &str = r#"export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH""#;

/// Sets `engine=inactive` when the service manager says docker is down.
pub const ENGINE_CHECK: &str = r#"engine=active
if command -v systemctl >/dev/null 2>&1 && systemctl cat docker.service >/dev/null 2>&1; then systemctl is-active --quiet docker || engine=inactive; elif command -v rc-service >/dev/null 2>&1 && [ -e /etc/init.d/docker ]; then rc-service docker status >/dev/null 2>&1 || engine=inactive; elif command -v snap >/dev/null 2>&1 && $T snap services docker 2>/dev/null | grep -q '^docker[.]'; then $T snap services docker 2>/dev/null | grep -q ' active' || engine=inactive; fi"#;

pub const INSTALL_DIR: &str = "/var/lib/rigs/docker-install";

// ---------------------------------------------------------------- detection

pub fn detect_script() -> String {
    format!(
        r#"{PATHFIX}
LC_ALL=C; export LC_ALL
T=; command -v timeout >/dev/null 2>&1 && T="timeout 10"
echo "===BASE==="
printf 'kernel=%s\n' "$(uname -s 2>/dev/null)"
printf 'arch=%s\n' "$(uname -m 2>/dev/null)"
ID=; VERSION_ID=; PRETTY_NAME=; [ -r /etc/os-release ] && . /etc/os-release
printf 'os=%s\n' "${{PRETTY_NAME:-$ID $VERSION_ID}}"
u=${{SUDO_USER:-$(id -un)}}
printf 'user=%s\n' "$u"
printf 'groups=%s\n' "$(id -nG "$u" 2>/dev/null)"
init=none
if command -v systemctl >/dev/null 2>&1; then s=$(systemctl is-system-running 2>/dev/null); [ -n "$s" ] && [ "$s" != offline ] && init=systemd; fi
[ "$init" = none ] && command -v rc-service >/dev/null 2>&1 && init=openrc
printf 'init=%s\n' "$init"
pkg=; for p in apt-get dnf yum zypper apk pacman; do if command -v "$p" >/dev/null 2>&1; then pkg=$p; break; fi; done
printf 'pkg=%s\n' "$pkg"
command -v sudo >/dev/null 2>&1 && echo "sudo=yes" || echo "sudo=no"
bin=$(command -v docker 2>/dev/null)
printf 'binary=%s\n' "$bin"
[ -n "$bin" ] && printf 'client=%s\n' "$($T docker --version 2>/dev/null | head -n 1)"
snap=no; command -v snap >/dev/null 2>&1 && $T snap list docker >/dev/null 2>&1 && snap=yes
printf 'snap=%s\n' "$snap"
uid=${{SUDO_UID:-$(id -u)}}
if [ -S "/run/user/$uid/docker.sock" ]; then echo "rootless=yes"; else echo "rootless=no"; fi
unit=no; [ "$init" = systemd ] && systemctl cat docker.service >/dev/null 2>&1 && unit=yes
printf 'unit=%s\n' "$unit"
state=unknown
if [ "$snap" = yes ]; then if $T snap services docker 2>/dev/null | grep -q ' active'; then state=active; else state=inactive; fi
elif [ "$unit" = yes ]; then state=$(systemctl is-active docker 2>/dev/null)
elif [ "$init" = openrc ]; then if rc-service docker status >/dev/null 2>&1; then state=active; else state=inactive; fi
fi
printf 'state=%s\n' "$state"
ask=no; case "$state" in active|reloading) ask=yes ;; esac
[ "$state" = unknown ] && [ -n "$bin" ] && ask=yes
echo "===ENGINE==="
rc=
if [ "$ask" = yes ]; then
  out=$($T docker version --format '{{{{.Server.Version}}}}|{{{{.Server.APIVersion}}}}|{{{{range .Server.Components}}}}{{{{if eq .Name "containerd"}}}}{{{{.Version}}}}{{{{end}}}}{{{{end}}}}' 2>&1)
  rc=$?
  printf 'rc=%s\n' "$rc"
  printf 'server=%s\n' "$(printf '%s' "$out" | head -n 1)"
  printf 'err=%s\n' "$(printf '%s' "$out" | tr '\n\r' '  ' | cut -c1-400)"
  if [ "$state" = active ] && [ "$unit" = yes ]; then
    printf 'activeMono=%s\n' "$(systemctl show docker -p ActiveEnterTimestampMonotonic --value 2>/dev/null)"
    printf 'procUptime=%s\n' "$(cut -d' ' -f1 /proc/uptime 2>/dev/null)"
  fi
fi
echo "===COMPOSE==="
if [ -n "$bin" ]; then
  c=$($T docker compose version --short 2>/dev/null) && printf 'v2=%s\n' "$c"
  command -v docker-compose >/dev/null 2>&1 && printf 'v1=%s\n' "$($T docker-compose version --short 2>/dev/null)"
fi
echo "===INFO==="
if [ "$rc" = 0 ]; then
  info=$($T docker info --format '{{{{.LoggingDriver}}}}|{{{{.Swarm.LocalNodeState}}}}|{{{{range .DriverStatus}}}}{{{{index . 1}}}},{{{{end}}}}|{{{{.DockerRootDir}}}}' 2>/dev/null)
  printf 'info=%s\n' "$info"
  root=${{info#*|}}; root=${{root#*|}}; root=${{root#*|}}
  [ -n "$root" ] && printf 'disk=%s\n' "$(df -P "$root" 2>/dev/null | awk 'NR==2 {{print $2" "$3" "$5}}')"
fi
echo "===LOGFLAGS==="
flags=no
{{ [ "$unit" = yes ] && systemctl cat docker.service 2>/dev/null
  cat /etc/sysconfig/docker /etc/conf.d/docker 2>/dev/null; }} | grep -Eq -- '--log-(driver|opt)' && flags=yes
printf 'logFlags=%s\n' "$flags"
echo "===DAEMONJSON==="
[ -r /etc/docker/daemon.json ] && cat /etc/docker/daemon.json
echo "===JOURNAL==="
[ "$state" = failed ] && [ "$unit" = yes ] && $T journalctl -u docker -n 12 --no-pager 2>/dev/null | grep -v '^-- ' | tail -n 12
echo "===JOB==="
J={INSTALL_DIR}
if [ -f "$J/pid" ] && [ ! -f "$J/done" ]; then p=$(cat "$J/pid" 2>/dev/null); [ -n "$p" ] && [ -d "/proc/$p" ] && echo "running=yes"; fi
echo "===END===""#
    )
}

#[derive(Clone, Default, Debug)]
pub struct Detect {
    pub complete: bool,
    pub kernel: String,
    pub arch: String,
    pub os: String,
    pub user: String,
    pub groups: Vec<String>,
    pub init: String,
    pub pkg: String,
    pub sudo_bin: bool,
    pub binary: bool,
    pub client_version: String,
    pub podman: bool,
    pub snap: bool,
    pub rootless: bool,
    pub unit: bool,
    pub state: String,
    pub asked: bool,
    pub rc: Option<i32>,
    pub server_version: String,
    pub api: String,
    pub containerd: String,
    pub engine_err: String,
    pub uptime: Option<u64>,
    pub compose_v2: Option<String>,
    pub compose_v1: bool,
    pub log_driver: String,
    pub swarm: String,
    pub root_dir: String,
    pub image_store: String,
    pub disk: Option<(f64, f64, u32)>,
    pub log_flags: bool,
    pub daemon_json: Option<Value>,
    pub daemon_json_invalid: bool,
    pub journal: Vec<String>,
    pub install_running: bool,
}

fn kv(section: &str) -> HashMap<String, String> {
    section
        .lines()
        .filter_map(|l| l.split_once('=').map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned())))
        .collect()
}

pub fn parse_detect(out: &str) -> Detect {
    let s = crate::remote::sections(out);
    let mut d = Detect { complete: s.contains_key("END"), ..Default::default() };
    let base = kv(s.get("BASE").map(|x| x.as_str()).unwrap_or(""));
    let g = |k: &str| base.get(k).cloned().unwrap_or_default();
    d.kernel = g("kernel");
    d.arch = g("arch");
    d.os = g("os");
    d.user = g("user");
    d.groups = g("groups").split_whitespace().map(str::to_owned).collect();
    d.init = g("init");
    d.pkg = g("pkg");
    d.sudo_bin = g("sudo") != "no";
    d.binary = !g("binary").is_empty();
    let client = g("client");
    static VER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)version\s+v?([0-9][0-9A-Za-z.+~-]*)").unwrap());
    d.client_version = VER.captures(&client).map(|c| c[1].trim_end_matches(',').to_owned()).unwrap_or_default();
    d.podman = client.to_lowercase().contains("podman");
    d.snap = g("snap") == "yes";
    d.rootless = g("rootless") == "yes";
    d.unit = g("unit") == "yes";
    d.state = if g("state").is_empty() { "unknown".into() } else { g("state") };
    let eng = kv(s.get("ENGINE").map(|x| x.as_str()).unwrap_or(""));
    if let Some(rc) = eng.get("rc") {
        d.asked = true;
        d.rc = rc.parse().ok();
        let server = eng.get("server").cloned().unwrap_or_default();
        d.engine_err = eng.get("err").cloned().unwrap_or_default();
        if d.rc == Some(0) {
            let mut p = server.split('|');
            d.server_version = p.next().unwrap_or("").trim().to_owned();
            d.api = p.next().unwrap_or("").trim().to_owned();
            d.containerd = p.next().unwrap_or("").trim().to_owned();
        }
        if let (Some(m), Some(u)) = (eng.get("activeMono").and_then(|x| x.parse::<f64>().ok()), eng.get("procUptime").and_then(|x| x.parse::<f64>().ok())) {
            if m > 0. {
                d.uptime = Some((u - m / 1e6).max(0.) as u64);
            }
        }
    }
    let comp = kv(s.get("COMPOSE").map(|x| x.as_str()).unwrap_or(""));
    d.compose_v2 = comp.get("v2").filter(|v| !v.is_empty()).cloned();
    d.compose_v1 = comp.contains_key("v1");
    let info = kv(s.get("INFO").map(|x| x.as_str()).unwrap_or(""));
    if let Some(i) = info.get("info") {
        let parts: Vec<&str> = i.splitn(4, '|').collect();
        d.log_driver = parts.first().unwrap_or(&"").to_string();
        d.swarm = parts.get(1).unwrap_or(&"").to_string();
        d.image_store = if parts.get(2).is_some_and(|x| x.contains("containerd.snapshotter")) { "containerd".into() } else { "graph".into() };
        d.root_dir = parts.get(3).unwrap_or(&"").to_string();
    }
    if let Some(disk) = info.get("disk") {
        let p: Vec<&str> = disk.split_whitespace().collect();
        if p.len() == 3 {
            d.disk = Some((p[0].parse::<f64>().unwrap_or(0.) * 1024., p[1].parse::<f64>().unwrap_or(0.) * 1024., p[2].trim_end_matches('%').parse().unwrap_or(0)));
        }
    }
    d.log_flags = kv(s.get("LOGFLAGS").map(|x| x.as_str()).unwrap_or("")).get("logFlags").is_some_and(|v| v == "yes");
    let dj = s.get("DAEMONJSON").map(|x| x.trim().to_owned()).unwrap_or_default();
    if !dj.is_empty() {
        match serde_json::from_str::<Value>(&dj) {
            Ok(v) => d.daemon_json = Some(v),
            Err(_) => d.daemon_json_invalid = true,
        }
    }
    d.journal = s.get("JOURNAL").map(|j| j.lines().filter(|l| !l.trim().is_empty()).map(str::to_owned).collect()).unwrap_or_default();
    d.install_running = s.get("JOB").is_some_and(|j| j.contains("running=yes"));
    d
}

impl Detect {
    pub fn answered(&self) -> bool {
        self.rc == Some(0) && !self.server_version.is_empty()
    }
    pub fn permission_denied(&self) -> bool {
        self.rc.is_some_and(|r| r != 0) && self.engine_err.to_lowercase().contains("permission denied")
    }
    pub fn timed_out(&self) -> bool {
        self.rc == Some(124)
    }
    pub fn in_docker_group(&self) -> bool {
        self.groups.iter().any(|g| g == "docker")
    }
    pub fn version(&self) -> String {
        if self.server_version.is_empty() { self.client_version.clone() } else { self.server_version.clone() }
    }
    /// json-file with no max-size, and nothing else configures logging.
    pub fn needs_log_limits(&self) -> bool {
        if self.snap || self.log_flags || self.daemon_json_invalid {
            return false;
        }
        let dj = self.daemon_json.clone().unwrap_or(Value::Null);
        let driver = if !self.log_driver.is_empty() { self.log_driver.clone() } else { dj.get("log-driver").and_then(|v| v.as_str()).unwrap_or("json-file").to_owned() };
        driver == "json-file" && dj.get("log-opts").and_then(|o| o.get("max-size")).is_none()
    }
    pub fn too_old(&self) -> bool {
        let v = self.version();
        if v.is_empty() {
            return false;
        }
        !ver_ge(&v, (20, 10))
    }
    pub fn init_label(&self) -> &'static str {
        if self.snap {
            "snap"
        } else if self.init == "systemd" {
            "systemd"
        } else if self.init == "openrc" {
            "OpenRC"
        } else {
            "no service manager"
        }
    }
}

pub fn ver_ge(v: &str, min: (u32, u32)) -> bool {
    let n: Vec<u32> = v.split(|c: char| !c.is_ascii_digit()).filter(|x| !x.is_empty()).take(2).map(|x| x.parse().unwrap_or(0)).collect();
    let (a, b) = (n.first().copied().unwrap_or(0), n.get(1).copied().unwrap_or(0));
    (a, b) >= min
}

pub fn fmt_uptime(secs: u64) -> String {
    let (d, h, m) = (secs / 86400, secs / 3600 % 24, secs / 60 % 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{m}m")
    }
}

// ---------------------------------------------------------------- poll

pub const PS_FORMAT: &str = r#"{"id":{{json .ID}},"names":{{json .Names}},"image":{{json .Image}},"state":{{json .State}},"status":{{json .Status}},"ports":{{json .Ports}},"networks":{{json .Networks}},"mounts":{{json .Mounts}},"project":{{json (.Label "com.docker.compose.project")}},"service":{{json (.Label "com.docker.compose.service")}},"oneOff":{{json (.Label "com.docker.compose.oneoff")}},"swarmStack":{{json (.Label "com.docker.stack.namespace")}},"swarmService":{{json (.Label "com.docker.swarm.service.name")}},"workingDir":{{json (.Label "com.docker.compose.project.working_dir")}},"configFiles":{{json (.Label "com.docker.compose.project.config_files")}},"envFile":{{json (.Label "com.docker.compose.project.environment_file")}}}"#;

pub const INSPECT_FORMAT: &str = r#"{"name":{{json .Name}},"startedAt":{{json .State.StartedAt}},"exitCode":{{json .State.ExitCode}},"oomKilled":{{json .State.OOMKilled}},"restartCount":{{json .RestartCount}},"restartPolicy":{{json .HostConfig.RestartPolicy.Name}},"stopTimeout":{{json .Config.StopTimeout}},"imageId":{{json .Image}}}"#;

pub const VOLUME_FORMAT: &str = r#"{"name":{{json .Name}},"driver":{{json .Driver}},"scope":{{json .Scope}},"mountpoint":{{json .Mountpoint}},"project":{{json (.Label "com.docker.compose.project")}},"stack":{{json (.Label "com.docker.stack.namespace")}},"labels":{{json .Labels}}}"#;

pub const NETINSPECT_FORMAT: &str = r#"{"id":{{json .Id}},"name":{{json .Name}},"ipam":{{json .IPAM.Config}},"internal":{{json .Internal}},"attachable":{{json .Attachable}},"ipv6":{{json .EnableIPv6}},"labels":{{json .Labels}}}"#;

#[derive(Clone, Copy, Default)]
pub struct Want {
    pub stats: bool,
    pub inspect: bool,
    pub df: bool,
    pub images: bool,
    pub volumes: bool,
    pub networks: bool,
}

pub fn poll_script(w: Want) -> String {
    let mut s = format!("{PATHFIX}\nT=\"\"; command -v timeout >/dev/null 2>&1 && T=\"timeout 8\"\n{ENGINE_CHECK}\necho '===ENGINE==='\necho \"$engine\"\nif [ \"$engine\" != active ]; then echo '===END==='; exit 0; fi\n");
    if w.stats {
        s.push_str("sp=\"\"; sf=$(mktemp 2>/dev/null) && { trap 'rm -f \"$sf\"' EXIT; ( $T docker stats --no-stream --format '{{json .}}' 2>&1; echo \"rc=$?\" ) > \"$sf\" & sp=$!; }\n");
    }
    s.push_str(&format!("echo '===NOW==='\ndate +%s\necho '===PS==='\n$T docker ps -a --no-trunc --format '{PS_FORMAT}' 2>&1\necho \"rc=$?\"\n"));
    if w.inspect {
        s.push_str(&format!("echo '===INSPECT==='\nids=$($T docker container ls -aq 2>/dev/null)\n[ -z \"$ids\" ] || $T docker container inspect $ids --format '{INSPECT_FORMAT}' 2>&1\necho \"rc=$?\"\n"));
    }
    if w.df {
        s.push_str("echo '===DF==='\n$T docker system df --format '{{json .}}' 2>&1\necho \"rc=$?\"\n");
    }
    if w.images {
        s.push_str("echo '===IMAGES==='\n{ $T docker images --no-trunc --format '{{json .}}' && $T docker images --no-trunc --filter dangling=true --format '{{json .}}'; } 2>&1\necho \"rc=$?\"\n");
    }
    if w.networks {
        s.push_str(&format!("echo '===NETWORKS==='\n$T docker network ls --no-trunc --format '{{{{json .}}}}' 2>&1\necho \"rc=$?\"\necho '===NETINSPECT==='\nnids=$($T docker network ls -q --no-trunc 2>/dev/null); if [ -n \"$nids\" ]; then $T docker network inspect $nids --format '{NETINSPECT_FORMAT}' 2>&1; echo \"rc=$?\"; else echo \"rc=0\"; fi\n"));
    }
    if w.volumes {
        s.push_str(&format!("echo '===VOLUMES==='\n$T docker volume ls --format '{VOLUME_FORMAT}' 2>&1\necho \"rc=$?\"\n"));
    }
    if w.stats {
        s.push_str("echo '===STATS==='\nif [ -n \"$sp\" ]; then wait \"$sp\"; cat \"$sf\"; fi\n");
    }
    s.push_str("echo '===END==='\n");
    s
}

/// A section's data lines and its trailing `rc=N`.
pub fn data_rc(section: &str) -> (Vec<String>, Option<i32>) {
    let mut lines: Vec<String> = section.lines().filter(|l| !l.trim().is_empty()).map(str::to_owned).collect();
    let mut rc = None;
    if let Some(last) = lines.last() {
        if let Some(n) = last.trim().strip_prefix("rc=") {
            rc = n.parse().ok();
            lines.pop();
        }
    }
    (lines, rc)
}

fn s(v: &Value, k: &str) -> String {
    match v.get(k) {
        Some(Value::String(x)) => x.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn csv(x: &str) -> Vec<String> {
    x.split(',').map(|p| p.trim().to_owned()).filter(|p| !p.is_empty()).collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Port {
    pub host_ip: String,
    pub host_port: String,
    pub container_port: String,
    pub proto: String,
    pub loopback: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub image: String,
    pub state: String,
    pub status: String,
    pub uptime: Option<String>,
    pub health: Option<String>,
    pub exit_code: Option<i32>,
    pub ports: Vec<Port>,
    pub networks: Vec<String>,
    pub mounts: Vec<String>,
    pub project: String,
    pub service: String,
    pub swarm: bool,
    pub working_dir: String,
    pub config_files: Vec<String>,
    pub env_file: String,
}

impl Container {
    pub fn short(&self) -> String {
        self.id.chars().take(12).collect()
    }
    pub fn live(&self) -> bool {
        matches!(self.state.as_str(), "running" | "paused" | "restarting")
    }
    /// Named volumes (not host paths, not anonymous).
    pub fn named_volumes(&self) -> Vec<String> {
        self.mounts.iter().filter(|m| !m.starts_with('/') && !is_anon_name(m)).cloned().collect()
    }
}

pub fn is_anon_name(n: &str) -> bool {
    n.len() == 64 && n.bytes().all(|b| b.is_ascii_hexdigit())
}

static HIDDEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^ctrlops-(?:bk|rs)-\d{8}T\d{6}Z-[0-9a-f]{4}(?:-[a-z]+)?$").unwrap());

pub fn parse_ports(text: &str) -> Vec<Port> {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:(.*):)?([\d-]+)->([\d-]+)/(\w+)$").unwrap());
    let mut out: Vec<Port> = vec![];
    for p in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let Some(c) = RE.captures(p) else { continue };
        let ip = c.get(1).map(|m| m.as_str().trim_matches(|ch| ch == '[' || ch == ']')).unwrap_or("").to_owned();
        let loopback = ip == "127.0.0.1" || ip == "::1";
        let port = Port { host_ip: if loopback { ip.clone() } else { "0.0.0.0".into() }, host_port: c[2].to_owned(), container_port: c[3].to_owned(), proto: c[4].to_owned(), loopback };
        match out.iter_mut().find(|q| q.host_port == port.host_port && q.container_port == port.container_port && q.proto == port.proto) {
            Some(q) => {
                if q.loopback && !port.loopback {
                    *q = port;
                }
            }
            None => out.push(port),
        }
    }
    out
}

pub fn parse_ps(lines: &[String]) -> Vec<Container> {
    static UP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^Up (.+?)(?: \(.*\))?$").unwrap());
    static EXIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^Exited \((-?\d+)\)").unwrap());
    lines
        .iter()
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .filter_map(|v| {
            let id = s(&v, "id");
            if id.is_empty() {
                return None;
            }
            let name = s(&v, "names").split(',').next().unwrap_or("").trim_start_matches('/').to_owned();
            let status = s(&v, "status");
            let health = if status.contains("(healthy)") {
                Some("healthy".to_owned())
            } else if status.contains("(unhealthy)") {
                Some("unhealthy".to_owned())
            } else if status.contains("(health: starting)") {
                Some("starting".to_owned())
            } else {
                None
            };
            let swarm_service = s(&v, "swarmService");
            let project = s(&v, "project");
            Some(Container {
                name: if name.is_empty() { id.chars().take(12).collect() } else { name },
                image: s(&v, "image"),
                state: s(&v, "state").to_lowercase(),
                uptime: UP.captures(&status).map(|c| c[1].trim_start_matches("About ").to_owned()),
                exit_code: EXIT.captures(&status).and_then(|c| c[1].parse().ok()),
                health,
                status,
                ports: parse_ports(&s(&v, "ports")),
                networks: csv(&s(&v, "networks")),
                mounts: csv(&s(&v, "mounts")),
                swarm: !swarm_service.is_empty() || (!s(&v, "swarmStack").is_empty() && project.is_empty()),
                service: if s(&v, "service").is_empty() { swarm_service } else { s(&v, "service") },
                project,
                working_dir: s(&v, "workingDir"),
                config_files: csv(&s(&v, "configFiles")),
                env_file: s(&v, "envFile"),
                id,
            })
        })
        .filter(|c| !HIDDEN.is_match(&c.name))
        .collect()
}

/// Docker's human sizes: `43.85MiB`, `1.83GB`, `0B`.
pub fn parse_size(x: &str) -> f64 {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([\d.]+)\s*([a-zA-Z]+)$").unwrap());
    let x = x.trim();
    let Some(c) = RE.captures(x) else { return x.parse().unwrap_or(0.) };
    let n: f64 = c[1].parse().unwrap_or(0.);
    let mul = match c[2].to_lowercase().as_str() {
        "b" => 1.,
        "kb" | "k" => 1e3,
        "mb" | "m" => 1e6,
        "gb" | "g" => 1e9,
        "tb" | "t" => 1e12,
        "kib" => 1024.,
        "mib" => 1024f64.powi(2),
        "gib" => 1024f64.powi(3),
        "tib" => 1024f64.powi(4),
        _ => 1.,
    };
    n * mul
}

fn pair(x: &str) -> (f64, f64) {
    let mut it = x.split('/');
    (parse_size(it.next().unwrap_or("")), parse_size(it.next().unwrap_or("")))
}

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub cpu: f32,
    pub mem: f64,
    pub mem_limit: f64,
    pub net_rx: f64,
    pub net_tx: f64,
    pub blk_read: f64,
    pub blk_write: f64,
    pub pids: String,
}

/// Keyed by the 12-char short id.
pub fn parse_stats(lines: &[String]) -> HashMap<String, Stats> {
    let mut map = HashMap::new();
    for v in lines.iter().filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok()) {
        let id = s(&v, "ID");
        let key: String = if id.is_empty() { s(&v, "Container") } else { id }.chars().take(12).collect();
        if key.is_empty() {
            continue;
        }
        let (mem, mem_limit) = pair(&s(&v, "MemUsage"));
        let (net_rx, net_tx) = pair(&s(&v, "NetIO"));
        let (blk_read, blk_write) = pair(&s(&v, "BlockIO"));
        map.insert(key, Stats { cpu: s(&v, "CPUPerc").trim_end_matches('%').parse().unwrap_or(0.), mem, mem_limit, net_rx, net_tx, blk_read, blk_write, pids: s(&v, "PIDs") });
    }
    map
}

#[derive(Clone, Debug, Default)]
pub struct Slim {
    pub started_at: String,
    pub exit_code: i64,
    pub oom: bool,
    pub restart_count: i64,
    pub image_id: String,
}

/// Keyed by container name.
pub fn parse_inspect(lines: &[String]) -> HashMap<String, Slim> {
    lines
        .iter()
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .map(|v| {
            let name = s(&v, "name").trim_start_matches('/').to_owned();
            (
                name,
                Slim {
                    started_at: s(&v, "startedAt"),
                    exit_code: v.get("exitCode").and_then(|x| x.as_i64()).unwrap_or(0),
                    oom: v.get("oomKilled").and_then(|x| x.as_bool()).unwrap_or(false),
                    restart_count: v.get("restartCount").and_then(|x| x.as_i64()).unwrap_or(0),
                    image_id: s(&v, "imageId"),
                },
            )
        })
        .collect()
}

#[derive(Clone, Debug, Default)]
pub struct DfRow {
    pub count: u64,
    pub active: u64,
    pub size: f64,
    pub reclaimable: f64,
}

#[derive(Clone, Debug, Default)]
pub struct Df {
    pub images: DfRow,
    pub containers: DfRow,
    pub volumes: DfRow,
    pub build_cache: DfRow,
}

impl Df {
    pub fn total(&self) -> f64 {
        self.images.size + self.containers.size + self.volumes.size + self.build_cache.size
    }
}

pub fn parse_df(lines: &[String]) -> Option<Df> {
    let mut df = Df::default();
    let mut any = false;
    for v in lines.iter().filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok()) {
        let rec = s(&v, "Reclaimable");
        let row = DfRow {
            count: s(&v, "TotalCount").parse().unwrap_or(0),
            active: s(&v, "Active").parse().unwrap_or(0),
            size: parse_size(&s(&v, "Size")),
            reclaimable: parse_size(rec.split(" (").next().unwrap_or("")),
        };
        any = true;
        match s(&v, "Type").as_str() {
            "Images" => df.images = row,
            "Containers" => df.containers = row,
            "Local Volumes" => df.volumes = row,
            "Build Cache" => df.build_cache = row,
            _ => {}
        }
    }
    any.then_some(df)
}

#[derive(Clone, Debug, Default)]
pub struct Image {
    pub id: String,
    pub repo: Option<String>,
    pub tag: Option<String>,
    pub size_text: String,
    pub size: f64,
    pub created_since: String,
    pub containers: Option<u64>,
}

impl Image {
    pub fn short(&self) -> String {
        self.id.trim_start_matches("sha256:").chars().take(12).collect()
    }
    pub fn reference(&self) -> String {
        match (&self.repo, &self.tag) {
            (Some(r), Some(t)) => format!("{r}:{t}"),
            _ => self.id.clone(),
        }
    }
    pub fn untagged(&self) -> bool {
        self.repo.is_none() && self.tag.is_none()
    }
    pub fn key(&self) -> String {
        match (&self.repo, &self.tag) {
            (Some(r), Some(t)) => format!("{r}:{t}"),
            (Some(r), None) => format!("{r}@{}", self.id),
            _ => self.id.clone(),
        }
    }
}

pub fn parse_images(lines: &[String]) -> Vec<Image> {
    let none = |x: String| if x.is_empty() || x == "<none>" { None } else { Some(x) };
    let mut seen = std::collections::HashSet::new();
    lines
        .iter()
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .map(|v| Image {
            id: s(&v, "ID"),
            repo: none(s(&v, "Repository")),
            tag: none(s(&v, "Tag")),
            size_text: s(&v, "Size"),
            size: parse_size(&s(&v, "Size")),
            created_since: s(&v, "CreatedSince"),
            containers: s(&v, "Containers").parse().ok(),
        })
        .filter(|i| !i.id.is_empty() && seen.insert(i.key()))
        .collect()
}

#[derive(Clone, Debug, Default)]
pub struct Volume {
    pub name: String,
    pub driver: String,
    pub mountpoint: String,
    pub project: String,
    pub stack: String,
    pub anonymous: bool,
}

pub fn parse_volumes(lines: &[String]) -> Vec<Volume> {
    lines
        .iter()
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .map(|v| {
            let name = s(&v, "name");
            Volume { anonymous: s(&v, "labels").contains("com.docker.volume.anonymous") || is_anon_name(&name), name, driver: s(&v, "driver"), mountpoint: s(&v, "mountpoint"), project: s(&v, "project"), stack: s(&v, "stack") }
        })
        .filter(|v| !v.name.is_empty())
        .collect()
}

#[derive(Clone, Debug, Default)]
pub struct Network {
    pub id: String,
    pub name: String,
    pub driver: String,
    pub scope: String,
    pub internal: bool,
    pub ipv6: bool,
    pub subnet: String,
    pub project: String,
}

pub const SYSTEM_NETWORKS: [&str; 5] = ["bridge", "host", "none", "ingress", "docker_gwbridge"];

impl Network {
    pub fn system(&self) -> bool {
        SYSTEM_NETWORKS.contains(&self.name.as_str())
    }
}

pub fn parse_networks(ls: &[String], inspect: &[String]) -> Vec<Network> {
    let ins: Vec<Value> = inspect.iter().filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok()).collect();
    ls.iter()
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .map(|v| {
            let id = s(&v, "ID");
            let name = s(&v, "Name");
            let mut n = Network { driver: s(&v, "Driver"), scope: s(&v, "Scope"), internal: s(&v, "Internal") == "true", ipv6: s(&v, "IPv6") == "true", ..Default::default() };
            if let Some(i) = ins.iter().find(|i| s(i, "id") == id || s(i, "name") == name) {
                n.internal = i.get("internal").and_then(|x| x.as_bool()).unwrap_or(n.internal);
                n.ipv6 = i.get("ipv6").and_then(|x| x.as_bool()).unwrap_or(n.ipv6);
                if let Some(arr) = i.get("ipam").and_then(|x| x.as_array()) {
                    n.subnet = arr.iter().filter_map(|c| c.get("Subnet").and_then(|x| x.as_str())).find(|x| !x.contains(':')).unwrap_or("").to_owned();
                }
                n.project = i.get("labels").and_then(|l| l.get("com.docker.compose.project")).and_then(|x| x.as_str()).unwrap_or("").to_owned();
            }
            if n.project.is_empty() {
                let labels = s(&v, "Labels");
                n.project = labels.split(',').find_map(|kv| kv.strip_prefix("com.docker.compose.project=")).unwrap_or("").to_owned();
            }
            n.id = id;
            n.name = name;
            n
        })
        .filter(|n| !n.name.is_empty())
        .collect()
}

// ---------------------------------------------------------------- stacks

#[derive(Clone, Debug, Default)]
pub struct Stack {
    pub project: String,
    pub working_dir: String,
    pub config_files: Vec<String>,
    pub env_file: String,
    pub services: Vec<String>,
    pub total: usize,
    pub running: usize,
    pub swarm: bool,
    pub ids: Vec<String>,
}

pub fn stacks(containers: &[Container]) -> Vec<Stack> {
    let mut out: Vec<Stack> = vec![];
    for c in containers.iter().filter(|c| !c.project.is_empty()) {
        let st = match out.iter_mut().position(|s| s.project == c.project) {
            Some(i) => &mut out[i],
            None => {
                out.push(Stack { project: c.project.clone(), ..Default::default() });
                out.last_mut().unwrap()
            }
        };
        if st.working_dir.is_empty() {
            st.working_dir = c.working_dir.clone();
        }
        for f in &c.config_files {
            if !st.config_files.contains(f) {
                st.config_files.push(f.clone());
            }
        }
        if st.env_file.is_empty() {
            st.env_file = c.env_file.clone();
        }
        if !c.service.is_empty() && !st.services.contains(&c.service) {
            st.services.push(c.service.clone());
        }
        st.total += 1;
        st.running += (c.state == "running") as usize;
        st.swarm |= c.swarm;
        st.ids.push(c.id.clone());
    }
    out.sort_by(|a, b| a.project.cmp(&b.project));
    out
}

pub fn valid_project(p: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9_-]*$").unwrap());
    RE.is_match(p)
}

pub fn valid_volume_name(n: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,254}$").unwrap());
    RE.is_match(n)
}

// ---------------------------------------------------------------- actions

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verb {
    Start,
    Stop,
    Restart,
    Remove,
}

impl Verb {
    pub fn word(self) -> &'static str {
        match self {
            Verb::Start => "start",
            Verb::Stop => "stop",
            Verb::Restart => "restart",
            Verb::Remove => "delete",
        }
    }
    pub fn past(self) -> &'static str {
        match self {
            Verb::Start => "started",
            Verb::Stop => "stopped",
            Verb::Restart => "restarted",
            Verb::Remove => "deleted",
        }
    }
    /// "Already in that state" counts as success.
    pub fn already(self, text: &str) -> bool {
        let t = text.to_lowercase();
        match self {
            Verb::Start => t.contains("already started") || t.contains("is already running"),
            Verb::Stop => t.contains("is not running") || t.contains("is already stopped"),
            Verb::Remove => t.contains("no such container"),
            Verb::Restart => false,
        }
    }
}

pub struct Target {
    pub id: String,
    pub live: bool,
}

const VOL_RM: &str = r#"vol_rm() {
  have=$($T docker volume inspect -- "$1" 2>&1 >/dev/null) || { gone "$have" && echo "gone" || echo "fail $(one "$have")"; return 0; }
  hit=$($T docker ps -a --filter "volume=$1" --format '{{.Names}}' 2>/dev/null | head -n 3 | tr '\n' ' ')
  [ -n "$hit" ] && { echo "inuse $(one "$hit")"; return 0; }
  out=$($T docker volume rm -- "$1" 2>&1) && echo "ok" || { gone "$out" && echo "gone" || echo "fail $(one "$out")"; }
}"#;

const PROLOGUE: &str = r#"T=""; command -v timeout >/dev/null 2>&1 && T="timeout 60"
one() { printf '%s' "$1" | tr '\n' ' ' | cut -c1-300; }
res() { echo "RESULT $1 $(one "$2")"; }
gone() { case "$1" in *"No such"*|*"no such"*|*"not found"*) return 0 ;; esac; return 1; }"#;

pub fn container_action_script(verb: Verb, targets: &[Target], volumes: &[String]) -> String {
    use crate::ssh::sh_quote as q;
    let mut s = format!("{PATHFIX}\n");
    let docker_verb = match verb {
        Verb::Start => "start",
        Verb::Stop => "stop",
        Verb::Restart => "restart",
        Verb::Remove => "rm",
    };
    if matches!(verb, Verb::Start | Verb::Restart) {
        s.push_str("up=\"\"\n");
    }
    for t in targets {
        let id = q(&t.id);
        if verb == Verb::Remove {
            if t.live {
                s.push_str(&format!("docker stop {id} >/dev/null 2>&1\n"));
            }
            s.push_str(&format!("out=$(docker rm -f -v {id} 2>&1); rc=$?\nif [ \"$rc\" -ne 0 ] && printf '%s' \"$out\" | grep -q 'No such container'; then rc=0; out=\"\"; fi\n"));
        } else {
            s.push_str(&format!("out=$(docker {docker_verb} {id} 2>&1); rc=$?\n"));
        }
        s.push_str(&format!("printf 'RESULT %s %s %s\\n' {id} \"$rc\" \"$(printf '%s' \"$out\" | tr '\\n\\r' '  ' | tail -c 600)\"\n"));
        if matches!(verb, Verb::Start | Verb::Restart) {
            s.push_str(&format!("[ \"$rc\" -eq 0 ] && up=\"$up {id}\"\n"));
        }
    }
    if matches!(verb, Verb::Start | Verb::Restart) {
        s.push_str(r#"if [ -n "$up" ]; then
  i=0; while [ $i -lt 2 ]; do sleep 1; down=""; for c in $up; do [ "$(docker container inspect --format '{{.State.Status}}' "$c" 2>/dev/null)" = running ] || down=1; done; [ -n "$down" ] && break; i=$((i+1)); done
  for c in $up; do st=$(docker container inspect --format '{{.State.Status}}|{{.State.ExitCode}}|{{.RestartCount}}' "$c" 2>/dev/null | head -n 1); printf 'STATE %s %s\n' "$c" "$st"; case "${st%%|*}" in running|paused|"") ;; *) docker logs --tail 20 "$c" 2>&1 | tail -n 20 | sed "s/^/LOG $c /" ;; esac; done
fi
"#);
    }
    if verb == Verb::Remove && !volumes.is_empty() {
        s.push_str(PROLOGUE);
        s.push('\n');
        s.push_str(VOL_RM);
        s.push('\n');
        for v in volumes {
            s.push_str(&format!("printf 'VOLRESULT %s %s\\n' {} \"$(vol_rm {})\"\n", q(v), q(v)));
        }
    }
    s.push_str("echo '===END==='\n");
    s
}

#[derive(Debug, Default)]
pub struct ActionResult {
    pub results: Vec<(String, i32, String)>,
    pub states: HashMap<String, String>,
    pub logs: HashMap<String, Vec<String>>,
    pub volumes: Vec<(String, String)>,
    pub complete: bool,
}

pub fn parse_action(out: &str) -> ActionResult {
    static R: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^RESULT (\S+) (-?\d+) ?(.*)$").unwrap());
    static S: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^STATE (\S+)(?: (\S*))?$").unwrap());
    static L: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^LOG (\S+) ?(.*)$").unwrap());
    static V: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^VOLRESULT (\S+) (.*)$").unwrap());
    let mut r = ActionResult { complete: out.contains("===END==="), ..Default::default() };
    for line in out.lines() {
        if let Some(c) = R.captures(line) {
            r.results.push((c[1].to_owned(), c[2].parse().unwrap_or(1), c[3].trim().to_owned()));
        } else if let Some(c) = S.captures(line) {
            r.states.insert(c[1].to_owned(), c.get(2).map(|m| m.as_str().to_owned()).unwrap_or_default());
        } else if let Some(c) = L.captures(line) {
            r.logs.entry(c[1].to_owned()).or_default().push(c[2].to_owned());
        } else if let Some(c) = V.captures(line) {
            r.volumes.push((c[1].to_owned(), c[2].trim().to_owned()));
        }
    }
    r
}

pub fn stack_script(project: &str, cmd: &str, delete: bool, with_volumes: bool) -> String {
    let p = crate::ssh::sh_quote(project);
    let mut s = format!("{PATHFIX}\nunset COMPOSE_FILE COMPOSE_PROJECT_NAME COMPOSE_PROFILES COMPOSE_ENV_FILES\ncd / 2>/dev/null\nout=$(docker compose -p {p} {cmd} 2>&1); rc=$?\n");
    if delete {
        s.push_str(&format!("printf 'STACKLEFT %s\\n' \"$(docker ps -aq --filter label=com.docker.compose.project={project} 2>/dev/null | wc -l | tr -d ' ')\"\n"));
        if with_volumes {
            s.push_str(&format!("docker volume ls -q --filter label=com.docker.compose.project={project} 2>/dev/null | while IFS= read -r v; do printf 'STACKVOLLEFT %s\\n' \"$v\"; done\n"));
        }
    }
    s.push_str("printf 'RESULT %s %s %s\\n' stack \"$rc\" \"$(printf '%s' \"$out\" | tr '\\n\\r' '  ' | tail -c 600)\"\necho '===END==='\n");
    s
}

/// `docker compose up -d` from the stack's own folder and files.
pub fn stack_up_script(st: &Stack) -> String {
    use crate::ssh::sh_quote as q;
    let mut args = format!("-p {} --project-directory {}", q(&st.project), q(&st.working_dir));
    for f in &st.config_files {
        args.push_str(&format!(" -f {}", q(f)));
    }
    if !st.env_file.is_empty() {
        args.push_str(&format!(" --env-file {}", q(&st.env_file)));
    }
    format!(
        "{PATHFIX}\nunset COMPOSE_FILE COMPOSE_PROJECT_NAME COMPOSE_PROFILES COMPOSE_ENV_FILES\ncd {} 2>/dev/null || cd / 2>/dev/null\nout=$(docker compose {args} up -d 2>&1); rc=$?\nprintf 'RESULT %s %s %s\\n' stack \"$rc\" \"$(printf '%s' \"$out\" | tr '\\n\\r' '  ' | tail -c 600)\"\necho '===END==='\n",
        q(&st.working_dir)
    )
}

pub fn image_delete_script(id: &str, untag: Option<&[String]>) -> String {
    use crate::ssh::sh_quote as q;
    let mut s = format!(
        "{PATHFIX}\n{PROLOGUE}\nIMG={}\nhave=$($T docker image inspect -f '{{{{.Id}}}}' -- \"$IMG\" 2>&1) || {{ gone \"$have\" && res gone \"\" || res fail \"$have\"; exit 0; }}\nids=$($T docker container ls -aq --no-trunc 2>/dev/null)\nuse=\"\"; [ -z \"$ids\" ] || use=$($T docker container inspect $ids --format '{{{{.Image}}}}|{{{{.Config.Image}}}}|{{{{.Name}}}}' 2>/dev/null)\n",
        q(id)
    );
    match untag {
        None => {
            s.push_str("hit=$(printf '%s\\n' \"$use\" | awk -F'|' -v a=\"$IMG\" '$1==a {n=$3; sub(/^\\//,\"\",n); print n}' | head -n 3 | tr '\\n' ' '); [ -n \"$hit\" ] && { res inuse \"$hit\"; exit 0; }\n");
            s.push_str("out=$($T docker rmi -- \"$IMG\" 2>&1); rc=$?\n");
            s.push_str("if [ $rc -ne 0 ] && printf '%s' \"$out\" | grep -qi \"referenced in multiple repositories\"; then out=\"\"; rc=0; for d in $($T docker image inspect -f '{{range .RepoTags}}{{.}} {{end}}' -- \"$IMG\" 2>/dev/null); do o=$($T docker rmi -- \"$d\" 2>&1) || { out=\"$o\"; rc=1; break; }; done; fi\n");
        }
        Some(refs) => {
            let list = refs.iter().map(|r| q(r)).collect::<Vec<_>>().join(" ");
            s.push_str("NORM='function norm(v,  k){k=v; sub(/.*\\//,\"\",k); return (k ~ /[:@]/ || v ~ /^sha256:/) ? v : v \":latest\"} {x=norm($2); r=norm(r)}'\n");
            s.push_str(&format!("for r in {list}; do hit=$(printf '%s\\n' \"$use\" | awk -F'|' -v r=\"$r\" \"$NORM\"' x==r {{n=$3; sub(/^\\//,\"\",n); print n}}' | head -n 3 | tr '\\n' ' '); [ -n \"$hit\" ] && {{ res inuse \"$hit\"; exit 0; }}; done\n"));
            s.push_str(&format!("out=$($T docker rmi -- {list} 2>&1); rc=$?\n"));
        }
    }
    s.push_str("[ $rc -eq 0 ] && res ok \"\" || { gone \"$out\" && res gone \"\" || res fail \"$out\"; }\n");
    s
}

pub fn volume_delete_script(name: &str) -> String {
    format!("{PATHFIX}\n{PROLOGUE}\n{VOL_RM}\necho \"RESULT $(vol_rm {})\"\n", crate::ssh::sh_quote(name))
}

pub fn volume_create_script(name: &str) -> String {
    format!(
        "{PATHFIX}\nV={}\ndocker volume inspect -- \"$V\" >/dev/null 2>&1 && {{ echo \"RESULT exists\"; exit 0; }}\nout=$(docker volume create --label rigs.managed=true -- \"$V\" 2>&1) && echo \"RESULT ok\" || echo \"RESULT fail $(printf '%s' \"$out\" | tr '\\n' ' ' | cut -c1-300)\"\n",
        crate::ssh::sh_quote(name)
    )
}

pub fn network_delete_script(id: &str) -> String {
    format!(
        "{PATHFIX}\n{PROLOGUE}\nN={}\nhave=$($T docker network inspect -- \"$N\" 2>&1 >/dev/null) || {{ gone \"$have\" && res gone \"\" || res fail \"$have\"; exit 0; }}\nhit=$($T docker ps -a --filter \"network=$N\" --format '{{{{.Names}}}}' 2>/dev/null | head -n 3 | tr '\\n' ' ')\n[ -n \"$hit\" ] && {{ res inuse \"$hit\"; exit 0; }}\nout=$($T docker network rm -- \"$N\" 2>&1) && res ok \"\" || {{ gone \"$out\" && res gone \"\" || res fail \"$out\"; }}\n",
        crate::ssh::sh_quote(id)
    )
}

/// The last `RESULT <status> <text>` line.
pub fn last_result(out: &str) -> (String, String) {
    out.lines()
        .rev()
        .find_map(|l| l.strip_prefix("RESULT "))
        .map(|r| {
            let (a, b) = r.split_once(' ').unwrap_or((r, ""));
            (a.trim().to_owned(), b.trim().to_owned())
        })
        .unwrap_or(("none".into(), String::new()))
}

/// docker.sock refused this login (not in the docker group).
pub fn sock_denied(text: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)permission denied while trying to connect|got permission denied|docker\.sock: connect: permission denied").unwrap());
    RE.is_match(text)
}

pub fn daemon_down(text: &str) -> bool {
    let t = text.to_lowercase();
    t.contains("cannot connect to the docker daemon") || t.contains("is the docker daemon running") || t.contains("error during connect")
}

// ---------------------------------------------------------------- engine admin

const WAIT_ENGINE: &str = r#"wait_engine() {
  i=0
  while [ "$i" -lt 30 ]; do
    v=$(docker version --format '{{.Server.Version}}' 2>/dev/null) && [ -n "$v" ] && docker info >/dev/null 2>&1 && { ENGINE_VERSION=$v; return 0; }
    sleep 2
    i=$((i + 1))
  done
  return 1
}"#;

pub fn engine_script(verb: &str) -> String {
    format!(
        r#"{PATHFIX}
ENGINE_VERSION=
{WAIT_ENGINE}
if command -v snap >/dev/null 2>&1 && snap list docker >/dev/null 2>&1; then echo "$ snap {verb} docker"; snap {verb} docker 2>&1 || {{ echo "==> error: docker could not {verb}"; exit 40; }}
elif command -v systemctl >/dev/null 2>&1 && systemctl cat docker.service >/dev/null 2>&1; then echo "$ systemctl {verb} docker"; systemctl {verb} docker 2>&1 || {{ echo "==> error: docker could not {verb}"; journalctl -u docker -n 12 --no-pager 2>/dev/null | grep -v '^-- ' | tail -n 12; exit 40; }}
elif command -v rc-service >/dev/null 2>&1; then echo "$ rc-service docker {verb}"; rc-service docker {verb} 2>&1 || {{ echo "==> error: docker could not {verb}"; exit 40; }}
else echo "==> error: this server has no service manager. Start dockerd by hand."; exit 41; fi
wait_engine || {{ echo "==> error: the Docker Engine does not answer"; journalctl -u docker -n 12 --no-pager 2>/dev/null | grep -v '^-- ' | tail -n 12; exit 20; }}
echo "==> engine $ENGINE_VERSION"
"#
    )
}

pub const RESTART_IMPACT: &str = r#"export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"
if command -v systemctl >/dev/null 2>&1 && systemctl cat docker.service >/dev/null 2>&1; then
  systemctl is-active --quiet docker || { echo "ENGINE=stopped"; exit 0; }
fi
echo "ENGINE=running"
ids=$(docker ps -q 2>/dev/null)
[ -n "$ids" ] && docker inspect --format '{{.Name}}|{{.HostConfig.RestartPolicy.Name}}' $ids 2>/dev/null
exit 0"#;

/// Running containers that won't come back after an engine restart.
pub fn unprotected(out: &str) -> Vec<String> {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/?([^|\s]+)\|(\S*)$").unwrap());
    out.lines().filter_map(|l| RE.captures(l.trim())).filter(|c| c[2].is_empty() || &c[2] == "no").map(|c| c[1].to_owned()).collect()
}

pub fn log_limits_script() -> String {
    format!(
        r#"{PATHFIX}
DAEMON_JSON=/etc/docker/daemon.json
LIMITS_JSON='{{"log-driver":"json-file","log-opts":{{"max-size":"10m","max-file":"3"}}}}'
ENGINE_VERSION=
{WAIT_ENGINE}
restart() {{ if command -v systemctl >/dev/null 2>&1 && systemctl cat docker.service >/dev/null 2>&1; then systemctl restart docker; elif command -v rc-service >/dev/null 2>&1; then rc-service docker restart; else return 1; fi; }}
if {{ systemctl cat docker 2>/dev/null; cat /etc/sysconfig/docker /etc/conf.d/docker 2>/dev/null; }} | grep -Eq -- '--log-(driver|opt)'; then echo "==> the service file sets log options; log limits skipped"; exit 0; fi
mkdir -p /etc/docker
BACKUP=
if [ ! -s "$DAEMON_JSON" ]; then
  echo "$ write $DAEMON_JSON (json-file, 10m x 3)"
  printf '%s\n' "$LIMITS_JSON" > "$DAEMON_JSON"
else
  command -v jq >/dev/null 2>&1 || {{ echo "==> error: jq is missing, so Rigs cannot merge into the existing daemon.json"; exit 41; }}
  drv=$(jq -r '."log-driver" // "json-file"' "$DAEMON_JSON" 2>/dev/null) || {{ echo "==> error: daemon.json is not valid JSON"; exit 41; }}
  [ "$drv" = json-file ] || {{ echo "==> log-driver is $drv; log limits skipped"; exit 0; }}
  jq -e '."log-opts"."max-size"' "$DAEMON_JSON" >/dev/null 2>&1 && {{ echo "==> log limits already set"; exit 0; }}
  BACKUP="$DAEMON_JSON.rigs-$(date +%Y%m%d%H%M%S)"
  cp "$DAEMON_JSON" "$BACKUP"
  echo "$ merge log limits into $DAEMON_JSON (your settings win)"
  printf '%s\n' "$LIMITS_JSON" | jq -s '.[0] * .[1]' - "$DAEMON_JSON" > "$DAEMON_JSON.new" || {{ rm -f "$DAEMON_JSON.new"; echo "==> error: the merge failed"; exit 41; }}
  mv "$DAEMON_JSON.new" "$DAEMON_JSON"
fi
echo "$ restart docker"
restart
if ! wait_engine; then
  if [ -n "$BACKUP" ]; then cp "$BACKUP" "$DAEMON_JSON"; else rm -f "$DAEMON_JSON"; fi
  restart; wait_engine
  echo "==> the engine did not answer with the new log limits; the old settings are back"
  exit 20
fi
echo "==> applied; engine $ENGINE_VERSION"
"#
    )
}

// ---------------------------------------------------------------- install job

pub fn install_body() -> String {
    format!(
        r#"J=${{1:-/tmp}}
{PATHFIX}
DEBIAN_FRONTEND=noninteractive; export DEBIAN_FRONTEND
LIMITS_JSON='{{"log-driver":"json-file","log-opts":{{"max-size":"10m","max-file":"3"}}}}'
ENGINE_VERSION=
phase() {{ printf '==> [%s/6] %s\n' "$1" "$2"; }}
note() {{ printf '==> %s\n' "$*"; }}
show() {{ printf '$ %s\n' "$*"; }}
die() {{ note "error: $2"; exit "$1"; }}
has_systemd() {{ command -v systemctl >/dev/null 2>&1 && s=$(systemctl is-system-running 2>/dev/null) && [ -n "$s" ] && [ "$s" != offline ]; }}
{WAIT_ENGINE}
phase 1 'Connect over SSH'
note "running as $(id -un)"
phase 2 'Detect operating system'
ID=; VERSION_ID=; PRETTY_NAME=
[ -r /etc/os-release ] && . /etc/os-release
echo "${{PRETTY_NAME:-$ID $VERSION_ID}} $(uname -m)"
if command -v snap >/dev/null 2>&1 && snap list docker >/dev/null 2>&1; then die 41 "Docker from snap is installed; Rigs does not install over it"; fi
if command -v docker >/dev/null 2>&1 && docker --version 2>/dev/null | grep -qi podman; then die 41 "docker here is Podman, not Docker Engine"; fi
phase 3 'Download the Docker installer'
if command -v curl >/dev/null 2>&1; then
  show "curl -fsSL https://get.docker.com -o $J/get-docker.sh"
  curl -fsSL https://get.docker.com -o "$J/get-docker.sh" || die 30 "could not download get.docker.com"
elif command -v wget >/dev/null 2>&1; then
  show "wget -qO $J/get-docker.sh https://get.docker.com"
  wget -qO "$J/get-docker.sh" https://get.docker.com || die 30 "could not download get.docker.com"
else
  die 30 "curl or wget is needed to download the installer"
fi
phase 4 'Install Docker Engine'
show "sh get-docker.sh"
sh "$J/get-docker.sh" || die 40 "the installer failed (see the lines above)"
phase 5 'Enable docker.service'
if [ ! -s /etc/docker/daemon.json ]; then
  show "write /etc/docker/daemon.json (json-file, 10m x 3)"
  mkdir -p /etc/docker && printf '%s\n' "$LIMITS_JSON" > /etc/docker/daemon.json
else
  note "/etc/docker/daemon.json exists; log limits left as they are"
fi
if has_systemd; then show "systemctl enable docker"; systemctl enable docker; show "systemctl restart docker"; systemctl restart docker
elif command -v rc-service >/dev/null 2>&1; then show "rc-update add docker default"; rc-update add docker default; show "rc-service docker restart"; rc-service docker restart
else note "no service manager; start dockerd by hand"; fi
phase 6 'Verify installation'
wait_engine || die 20 "the Docker Engine does not answer"
show "docker version --format '{{{{.Server.Version}}}}'"
echo "$ENGINE_VERSION"
note "engine $ENGINE_VERSION"
note "done"
"#
    )
}

pub fn install_launch_script() -> String {
    format!(
        r#"J={INSTALL_DIR}
mkdir -p /var/lib/rigs && chmod 0755 /var/lib/rigs
if [ -f "$J/pid" ] && [ ! -f "$J/done" ]; then p=$(cat "$J/pid" 2>/dev/null); if [ -n "$p" ] && [ -d "/proc/$p" ]; then echo "JOB=running"; exit 0; fi; fi
rm -rf "$J"
mkdir -m 0755 "$J" || {{ echo "JOB=error reason=mkdir"; exit 0; }}
cat > "$J/job.sh" <<'RIGS_JOB_BODY_END'
{body}
RIGS_JOB_BODY_END
cat > "$J/run.sh" <<'RIGS_JOB_BODY_END'
J=$1
sh "$J/job.sh" "$J" >> "$J/job.log" 2>&1 < /dev/null
rc=$?
printf 'DONE=%s\n' "$rc" > "$J/done.tmp" && mv -f "$J/done.tmp" "$J/done"
exit 0
RIGS_JOB_BODY_END
: > "$J/job.log"; chmod 0644 "$J/job.log"
if command -v setsid >/dev/null 2>&1; then setsid sh "$J/run.sh" "$J" < /dev/null > /dev/null 2>&1 &
else nohup sh "$J/run.sh" "$J" < /dev/null > /dev/null 2>&1 &
fi
echo $! > "$J/pid"
echo "JOB=started"
"#,
        body = install_body()
    )
}

pub fn install_follow_script(offset: u64) -> String {
    format!(
        r#"J={INSTALL_DIR}
[ -d "$J" ] || {{ echo "FOLLOW=gone"; exit 0; }}
[ -r "$J/job.log" ] || {{ echo "FOLLOW=denied"; exit 0; }}
echo "FOLLOW=ok"
if [ -f "$J/done" ]; then cat "$J/done"
else p=$(cat "$J/pid" 2>/dev/null); if [ -n "$p" ] && [ -d "/proc/$p" ]; then echo "ALIVE=yes"; else echo "ALIVE=no"; fi
fi
printf 'chunk='
tail -c +{} "$J/job.log" | head -c 65536 | base64 | tr -d '\n'
echo
"#,
        offset + 1
    )
}

pub const INSTALL_CANCEL: &str = r#"J=/var/lib/rigs/docker-install
[ -f "$J/done" ] && { echo "CANCEL=done"; exit 0; }
grep -Eq '^==> \[[4-9]/[0-9]\]' "$J/job.log" 2>/dev/null && { echo "CANCEL=refused"; exit 0; }
pid=$(cat "$J/pid" 2>/dev/null)
case "$pid" in ''|*[!0-9]*) echo "CANCEL=gone"; exit 0 ;; esac
kill -s TERM -- "-$pid" 2>/dev/null || { pkill -TERM -P "$pid" 2>/dev/null; kill -s TERM "$pid" 2>/dev/null; }
sleep 1
[ -f "$J/done" ] || { printf 'DONE=143\n' > "$J/done.tmp" && mv -f "$J/done.tmp" "$J/done"; }
echo "CANCEL=sent""#;

#[derive(Debug, Default)]
pub struct Follow {
    pub status: String,
    pub done: Option<i32>,
    pub alive: Option<bool>,
    pub chunk: Vec<u8>,
}

pub fn parse_follow(out: &str) -> Follow {
    use base64::Engine;
    let mut f = Follow::default();
    for l in out.lines() {
        let l = l.trim();
        if let Some(x) = l.strip_prefix("FOLLOW=") {
            f.status = x.to_owned();
        } else if let Some(x) = l.strip_prefix("DONE=") {
            f.done = x.parse().ok();
        } else if let Some(x) = l.strip_prefix("ALIVE=") {
            f.alive = Some(x == "yes");
        } else if let Some(x) = l.strip_prefix("chunk=") {
            f.chunk = base64::engine::general_purpose::STANDARD.decode(x).unwrap_or_default();
        }
    }
    f
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LineTag {
    Cmd,
    Err,
    Note,
    Out,
}

pub fn tag_line(l: &str) -> LineTag {
    if l.starts_with("$ ") {
        LineTag::Cmd
    } else if l.starts_with("E: ") || l.starts_with("ERROR") || l.starts_with("Error: ") || l.starts_with("error: ") || l.starts_with("==> error: ") {
        LineTag::Err
    } else if l.starts_with("==> ") {
        LineTag::Note
    } else {
        LineTag::Out
    }
}

pub const PHASES: [&str; 6] = ["Connect over SSH", "Detect operating system", "Download the Docker installer", "Install Docker Engine", "Enable docker.service", "Verify installation"];
const PHASE_START: [u32; 7] = [0, 8, 22, 37, 56, 87, 98];

/// Progress 0..=100 from the phase and lines seen in it.
pub fn install_pct(phase: u8, lines_in_phase: u32, done: bool) -> u32 {
    if done {
        return 100;
    }
    let n = (phase as usize).clamp(1, 6);
    (PHASE_START[n - 1] + 2 * lines_in_phase).min(PHASE_START[n] - 1)
}

pub fn exit_kind(rc: i32) -> &'static str {
    match rc {
        0 => "ok",
        20 => "The Docker Engine does not answer after the install.",
        30 => "A download failed. Check the server's internet access.",
        40 => "The package manager failed, or another install holds its lock.",
        41 | 43 => "This OS is not supported by the Docker installer.",
        42 => "The Docker version is too old.",
        45 => "Packages on this server conflict with Docker.",
        124 => "The install timed out.",
        129 => "The install stopped: its process died.",
        130 | 143 => "The install was cancelled.",
        _ => "The install failed.",
    }
}

// ---------------------------------------------------------------- prune

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PruneKind {
    System,
    Images,
    Volumes,
    Networks,
}

impl PruneKind {
    pub fn title(self) -> &'static str {
        match self {
            PruneKind::System => "Prune system",
            PruneKind::Images => "Remove unused images",
            PruneKind::Volumes => "Prune volumes",
            PruneKind::Networks => "Remove unused networks",
        }
    }
}

pub fn prune_preview_script(kind: PruneKind) -> String {
    let mut s = format!("{PATHFIX}\nT=\"\"; TL=\"\"; command -v timeout >/dev/null 2>&1 && {{ T=\"timeout 20\"; TL=\"timeout 60\"; }}\n{ENGINE_CHECK}\necho '===ENGINE==='\necho \"$engine\"\nif [ \"$engine\" != active ]; then echo '===END==='; exit 0; fi\n");
    s.push_str("echo '===USE==='\nids=$($T docker container ls -aq 2>/dev/null); [ -z \"$ids\" ] || $T docker container inspect $ids --format '{\"name\":{{json .Name}},\"state\":{{json .State.Status}},\"image\":{{json .Image}}}' 2>&1\necho \"rc=$?\"\n");
    if kind == PruneKind::System {
        s.push_str("echo '===STOPPED==='\n$T docker ps -a --no-trunc --size --filter status=exited --filter status=created --filter status=dead --format '{\"id\":{{json .ID}},\"name\":{{json .Names}},\"state\":{{json .State}},\"size\":{{json .Size}},\"project\":{{json (.Label \"com.docker.compose.project\")}},\"swarmService\":{{json (.Label \"com.docker.swarm.service.name\")}}}' 2>&1\necho \"rc=$?\"\n");
    }
    if matches!(kind, PruneKind::System | PruneKind::Networks) {
        s.push_str("echo '===NET==='\n$T docker network ls --no-trunc --filter dangling=true --format '{\"id\":{{json .ID}},\"name\":{{json .Name}},\"driver\":{{json .Driver}}}' 2>&1\necho \"rc=$?\"\n");
    }
    if kind == PruneKind::System {
        s.push_str("echo '===IMG==='\n$T docker images --no-trunc --filter dangling=true --format '{{json .}}' 2>&1\necho \"rc=$?\"\n");
    }
    if kind == PruneKind::Images {
        s.push_str("echo '===IMG==='\n{ $T docker images --no-trunc --format '{{json .}}' && $T docker images --no-trunc --filter dangling=true --format '{{json .}}'; } 2>&1\necho \"rc=$?\"\n");
    }
    if kind == PruneKind::Volumes {
        s.push_str(&format!("echo '===VOL==='\n$T docker volume ls --filter dangling=true --format '{VOLUME_FORMAT}' 2>&1\necho \"rc=$?\"\necho '===VOLSIZE==='\n$TL docker system df -v --format '{{{{json .}}}}' 2>&1\necho \"rc=$?\"\n"));
    }
    s.push_str("echo '===DF==='\n$T docker system df --format '{{json .}}' 2>&1\necho \"rc=$?\"\necho '===END==='\n");
    s
}

#[derive(Clone, Debug)]
pub struct PruneItem {
    pub kind: &'static str,
    pub id: String,
    pub label: String,
    pub size: f64,
    pub refs: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct PruneGroup {
    pub key: &'static str,
    pub title: &'static str,
    pub hint: &'static str,
    pub items: Vec<PruneItem>,
    pub on: bool,
    pub size: f64,
}

/// Image ids used by containers, from the USE section.
fn used_images(text: &str) -> std::collections::HashSet<String> {
    text.lines().filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok()).map(|v| s(&v, "image")).collect()
}

/// Volume sizes from `docker system df -v --format json`.
pub fn parse_volsizes(text: &str) -> HashMap<String, f64> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else { continue };
        if let Some(arr) = v.get("Volumes").and_then(|x| x.as_array()) {
            for vol in arr {
                map.insert(s(vol, "Name"), parse_size(&s(vol, "Size")));
            }
        }
    }
    map
}

pub fn parse_prune_preview(kind: PruneKind, out: &str) -> (Vec<PruneGroup>, Option<String>) {
    let sec = crate::remote::sections(out);
    if !sec.contains_key("END") {
        return (vec![], Some("The server sent an incomplete answer.".into()));
    }
    if sec.get("ENGINE").is_some_and(|e| e.trim() != "active") {
        return (vec![], Some("The Docker Engine does not run.".into()));
    }
    let get = |k: &str| data_rc(sec.get(k).map(|x| x.as_str()).unwrap_or(""));
    let used = used_images(&get("USE").0.join("\n"));
    let df = parse_df(&get("DF").0);
    let mut groups = vec![];
    let group = |key, title, hint, items: Vec<PruneItem>, on| {
        let size = items.iter().map(|i| i.size).sum();
        PruneGroup { key, title, hint, items, on, size }
    };
    if kind == PruneKind::System {
        let rows: Vec<Value> = get("STOPPED").0.iter().filter_map(|l| serde_json::from_str(l.trim()).ok()).filter(|v: &Value| s(v, "swarmService").is_empty()).collect();
        let mk = |v: &Value| PruneItem { kind: "container", id: s(v, "id"), label: s(v, "name"), size: parse_size(s(v, "size").split(" (").next().unwrap_or("")), refs: vec![] };
        let plain: Vec<PruneItem> = rows.iter().filter(|v| s(v, "project").is_empty()).map(mk).collect();
        let stacked: Vec<PruneItem> = rows.iter().filter(|v| !s(v, "project").is_empty()).map(|v| {
            let mut i = mk(v);
            i.label = format!("{} · stack {}", i.label, s(v, "project"));
            i
        }).collect();
        groups.push(group("containers", "Stopped containers", "Containers that are not running.", plain, true));
        if !stacked.is_empty() {
            groups.push(group("stacks", "Stopped stack containers", "These stacks do not run. Keep them if you want to start them again.", stacked, false));
        }
    }
    if matches!(kind, PruneKind::System | PruneKind::Networks) {
        let items = get("NET")
            .0
            .iter()
            .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
            .filter(|v| !SYSTEM_NETWORKS.contains(&s(v, "name").as_str()))
            .map(|v| PruneItem { kind: "network", id: s(&v, "id"), label: format!("{} · {}", s(&v, "name"), s(&v, "driver")), size: 0., refs: vec![] })
            .collect();
        groups.push(group("networks", "Unused networks", "Networks no container is attached to.", items, true));
    }
    if matches!(kind, PruneKind::System | PruneKind::Images) {
        let imgs = parse_images(&get("IMG").0);
        let free: Vec<&Image> = imgs.iter().filter(|i| !used.contains(&i.id)).collect();
        let dangling: Vec<PruneItem> = free.iter().filter(|i| i.untagged()).map(|i| PruneItem { kind: "image", id: i.id.clone(), label: format!("{} · {}", i.short(), i.created_since), size: i.size, refs: vec![] }).collect();
        groups.push(group("dangling", "Untagged images", "Images with no name or tag.", dangling, true));
        if kind == PruneKind::Images {
            let digest: Vec<PruneItem> = free.iter().filter(|i| i.repo.is_some() && i.tag.is_none()).map(|i| PruneItem { kind: "image", id: i.id.clone(), label: format!("{}@{}", i.repo.clone().unwrap_or_default(), i.short()), size: i.size, refs: vec![] }).collect();
            if !digest.is_empty() {
                groups.push(group("digest", "Images with a digest only", "A compose file can name an image by its digest.", digest, false));
            }
            // Tagged and unused: group the tags of one id into one item.
            let mut tagged: Vec<PruneItem> = vec![];
            for i in free.iter().filter(|i| i.repo.is_some() && i.tag.is_some()) {
                match tagged.iter_mut().find(|t| t.id == i.id) {
                    Some(t) => {
                        t.refs.push(i.reference());
                        t.label = t.refs.join(", ");
                    }
                    None => tagged.push(PruneItem { kind: "imageref", id: i.id.clone(), label: i.reference(), size: i.size, refs: vec![i.reference()] }),
                }
            }
            groups.push(group("tagged", "Unused tagged images", "You must pull these images again to use them.", tagged, false));
        }
    }
    if kind == PruneKind::Volumes {
        let sizes = parse_volsizes(&get("VOLSIZE").0.join("\n"));
        let items = parse_volumes(&get("VOL").0)
            .into_iter()
            .map(|v| PruneItem { kind: "volume", size: sizes.get(&v.name).copied().unwrap_or(0.), label: if v.project.is_empty() { v.name.clone() } else { format!("{} · stack {}", v.name, v.project) }, id: v.name, refs: vec![] })
            .collect();
        groups.push(group("volumes", "Unused volumes", "Volumes no container uses. You lose the data in them.", items, true));
    }
    if kind == PruneKind::System {
        if let Some(df) = &df {
            if df.build_cache.size > 0. {
                groups.push(PruneGroup { key: "buildcache", title: "Build cache", hint: "Later builds can take more time.", items: vec![PruneItem { kind: "buildcache", id: "all".into(), label: "All build cache".into(), size: df.build_cache.reclaimable.max(df.build_cache.size), refs: vec![] }], on: false, size: df.build_cache.reclaimable.max(df.build_cache.size) });
            }
        }
    }
    (groups, None)
}

pub fn prune_run_script(groups: &[PruneGroup]) -> String {
    use crate::ssh::sh_quote as q;
    let mut s = format!(
        r#"{PATHFIX}
T=""; command -v timeout >/dev/null 2>&1 && T="timeout 30"
{ENGINE_CHECK}
[ "$engine" = active ] || {{ echo "STEP engine inactive"; exit 3; }}
one() {{ printf '%s' "$1" | tr '\n' ' ' | cut -c1-200; }}
res() {{ echo "RESULT $1 $2 $3 $(one "$4")"; }}
gone() {{ case "$1" in *"No such"*|*"not found"*) return 0 ;; esac; return 1; }}
rm_container() {{
  st=$($T docker container inspect -f '{{{{.State.Status}}}}' "$1" 2>&1) || {{ gone "$st" && res container "$1" gone || res container "$1" fail "$st"; return; }}
  case "$st" in running|paused|restarting) res container "$1" changed "$st"; return ;; esac
  out=$($T docker rm "$1" 2>&1) && res container "$1" ok || {{ gone "$out" && res container "$1" gone || res container "$1" kept "$out"; }}
}}
rm_network() {{
  $T docker network inspect "$1" >/dev/null 2>&1 || {{ res network "$1" gone; return; }}
  u=$($T docker ps -aq --filter "network=$1" 2>/dev/null | head -n 1)
  [ -n "$u" ] && {{ res network "$1" kept "in use"; return; }}
  out=$($T docker network rm "$1" 2>&1) && res network "$1" ok || {{ gone "$out" && res network "$1" gone || res network "$1" kept "$out"; }}
}}
img_used() {{
  ids=$($T docker container ls -aq --no-trunc 2>/dev/null); [ -z "$ids" ] && return 1
  $T docker container inspect $ids --format '{{{{.Image}}}}' 2>/dev/null | grep -qx "$1"
}}
base() {{ case "$1" in *"dependent child images"*) echo base ;; *) printf '%s' "$1" ;; esac; }}
rm_image() {{
  tags=$($T docker image inspect -f '{{{{len .RepoTags}}}}' "$1" 2>&1) || {{ gone "$tags" && res image "$1" gone || res image "$1" fail "$tags"; return; }}
  [ "$tags" != 0 ] && [ "${{2:-}}" != any ] && {{ res image "$1" changed "tagged"; return; }}
  img_used "$1" && {{ res image "$1" kept "in use"; return; }}
  out=$($T docker rmi "$1" 2>&1) && res image "$1" ok || {{ gone "$out" && res image "$1" gone || res image "$1" kept "$(base "$out")"; }}
}}
rm_image_refs() {{
  id=$1; shift
  have=$($T docker image inspect -f '{{{{.Id}}}}' "$id" 2>&1) || {{ gone "$have" && res image "$id" gone || res image "$id" fail "$have"; return; }}
  for r in "$@"; do
    now=$($T docker image inspect -f '{{{{.Id}}}}' -- "$r" 2>/dev/null)
    [ "$now" = "$id" ] || {{ res image "$id" changed "tag moved"; return; }}
  done
  img_used "$id" && {{ res image "$id" kept "in use"; return; }}
  out=$($T docker rmi -- "$@" 2>&1) && res image "$id" ok || {{ gone "$out" && res image "$id" gone || res image "$id" kept "$(base "$out")"; }}
}}
rm_volume() {{
  $T docker volume inspect "$1" >/dev/null 2>&1 || {{ res volume "$1" gone; return; }}
  u=$($T docker ps -aq --filter "volume=$1" 2>/dev/null | head -n 1)
  [ -n "$u" ] && {{ res volume "$1" kept "in use"; return; }}
  out=$($T docker volume rm -- "$1" 2>&1) && res volume "$1" ok || {{ gone "$out" && res volume "$1" gone || res volume "$1" kept "$out"; }}
}}
echo '===DFBEFORE==='
$T docker system df --format '{{{{json .}}}}' 2>&1; echo "rc=$?"
echo '===LOG==='
"#
    );
    let on: Vec<&PruneItem> = groups.iter().filter(|g| g.on).flat_map(|g| g.items.iter()).collect();
    s.push_str(&format!("echo \"STEP removing {}\"\n", on.len()));
    for kind in ["container", "network", "imageref", "image", "volume"] {
        for i in on.iter().filter(|i| i.kind == kind) {
            match kind {
                "container" => s.push_str(&format!("rm_container {}\n", q(&i.id))),
                "network" => s.push_str(&format!("rm_network {}\n", q(&i.id))),
                "imageref" => s.push_str(&format!("rm_image_refs {} {}\n", q(&i.id), i.refs.iter().map(|r| q(r)).collect::<Vec<_>>().join(" "))),
                "image" => s.push_str(&format!("rm_image {} {}\n", q(&i.id), if i.label.contains('@') { "any" } else { "" })),
                _ => s.push_str(&format!("rm_volume {}\n", q(&i.id))),
            }
        }
    }
    if on.iter().any(|i| i.kind == "buildcache") {
        s.push_str("out=$(docker builder prune --all --force 2>&1); rc=$?; t=$(printf '%s\\n' \"$out\" | sed -n 's/^Total:[[:space:]]*//p' | tail -n 1); [ \"$rc\" = 0 ] && res buildcache all ok \"$t\" || res buildcache all fail \"$out\"\n");
    }
    s.push_str("echo '===DFAFTER==='\n$T docker system df --format '{{json .}}' 2>&1; echo \"rc=$?\"\necho '===END==='\necho \"STEP done\"\n");
    s
}

#[derive(Debug, Default)]
pub struct PruneOutcome {
    pub removed: usize,
    pub kept: Vec<(String, String, String)>,
    pub freed: f64,
    pub complete: bool,
}

pub fn parse_prune_run(out: &str) -> PruneOutcome {
    static R: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^RESULT (\S+) (\S+) (ok|kept|changed|gone|fail)\s?(.*)$").unwrap());
    let mut o = PruneOutcome { complete: out.contains("STEP done"), ..Default::default() };
    for l in out.lines() {
        if let Some(c) = R.captures(l.trim()) {
            match &c[3] {
                "ok" | "gone" => o.removed += 1,
                _ => o.kept.push((c[1].to_owned(), c[2].to_owned(), c[4].trim().to_owned())),
            }
        }
    }
    let sec = crate::remote::sections(out);
    let total = |k: &str| parse_df(&data_rc(sec.get(k).map(|x| x.as_str()).unwrap_or("")).0).map(|d| d.images.size + d.containers.size + d.volumes.size + d.build_cache.size);
    if let (Some(a), Some(b)) = (total("DFBEFORE"), total("DFAFTER")) {
        o.freed = (a - b).max(0.);
    }
    o
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps_row() {
        let l = r#"{"id":"27b93114c4872fc0305db3c5bd92964aecd599bc712e524074ac58ba758dee82","names":"instadms-redis","image":"redis:7-alpine","state":"running","status":"Up 4 months (healthy)","ports":"0.0.0.0:6379->6379/tcp, [::]:6379->6379/tcp","networks":"replyr_default","mounts":"replyr_redis-data","project":"replyr","service":"redis","oneOff":"","swarmStack":"","swarmService":"","workingDir":"/opt/replyr","configFiles":"/opt/replyr/docker-compose.yml","envFile":""}"#;
        let c = &parse_ps(&[l.to_owned()])[0];
        assert_eq!(c.name, "instadms-redis");
        assert_eq!(c.health.as_deref(), Some("healthy"));
        assert_eq!(c.uptime.as_deref(), Some("4 months"));
        assert_eq!(c.ports.len(), 1);
        assert_eq!(c.ports[0].host_port, "6379");
        assert!(!c.ports[0].loopback);
        assert_eq!(c.named_volumes(), vec!["replyr_redis-data".to_owned()]);
        let lo = parse_ports("127.0.0.1:9043->3000/tcp");
        assert!(lo[0].loopback);
    }

    #[test]
    fn stats_and_sizes() {
        let l = r#"{"BlockIO":"6.4MB / 20.1GB","CPUPerc":"0.51%","Container":"27b93114c487","ID":"27b93114c487","MemPerc":"0.37%","MemUsage":"14.23MiB / 3.747GiB","Name":"instadms-redis","NetIO":"7.88GB / 2.1GB","PIDs":"6"}"#;
        let m = parse_stats(&[l.to_owned()]);
        let s = &m["27b93114c487"];
        assert!((s.cpu - 0.51).abs() < 1e-3);
        assert!((s.mem - 14.23 * 1048576.).abs() < 1.);
        assert_eq!(parse_size("0B"), 0.);
        assert_eq!(parse_size("28.67kB"), 28670.);
    }

    #[test]
    fn df_rows() {
        let rows = [r#"{"Active":"3","Reclaimable":"419.6MB (22%)","Size":"1.83GB","TotalCount":"4","Type":"Images"}"#, r#"{"Active":"2","Reclaimable":"0B (0%)","Size":"370.8MB","TotalCount":"2","Type":"Local Volumes"}"#];
        let df = parse_df(&rows.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap();
        assert_eq!(df.images.count, 4);
        assert_eq!(df.images.reclaimable, 419.6e6);
        assert_eq!(df.volumes.active, 2);
    }

    #[test]
    fn detect_running() {
        let out = "===BASE===\nkernel=Linux\nuser=ubuntu\ngroups=ubuntu sudo docker\ninit=systemd\npkg=apt-get\nsudo=yes\nbinary=/usr/bin/docker\nclient=Docker version 29.6.0, build fb59821\nsnap=no\nrootless=no\nunit=yes\nstate=active\n===ENGINE===\nrc=0\nserver=29.6.0|1.55|v1.7.27\nerr=29.6.0|1.55|v1.7.27\nactiveMono=1000000000\nprocUptime=7200.5\n===COMPOSE===\nv2=5.1.4\n===INFO===\ninfo=json-file|inactive|overlayfs,|/var/lib/docker\ndisk=100 50 50%\n===LOGFLAGS===\nlogFlags=no\n===DAEMONJSON===\n===JOURNAL===\n===JOB===\n===END===\n";
        let d = parse_detect(out);
        assert!(d.complete && d.binary && d.answered() && !d.permission_denied());
        assert_eq!(d.client_version, "29.6.0");
        assert_eq!(d.containerd, "v1.7.27");
        assert_eq!(d.uptime, Some(6200));
        assert!(d.in_docker_group());
        assert!(d.needs_log_limits());
        assert!(!d.too_old());
        assert_eq!(d.root_dir, "/var/lib/docker");
    }

    #[test]
    fn detect_denied() {
        let out = "===BASE===\nkernel=Linux\nbinary=/usr/bin/docker\nstate=active\n===ENGINE===\nrc=1\nserver=\nerr=permission denied while trying to connect to the Docker daemon socket\n===END===\n";
        let d = parse_detect(out);
        assert!(d.permission_denied() && !d.answered());
    }

    #[test]
    fn action_parse() {
        let out = "RESULT abc 0 \nSTATE abc exited|1|0\nLOG abc boom\nVOLRESULT v1 inuse web \n===END===\n";
        let r = parse_action(out);
        assert!(r.complete);
        assert_eq!(r.results[0].1, 0);
        assert_eq!(r.states["abc"], "exited|1|0");
        assert_eq!(r.logs["abc"], vec!["boom".to_owned()]);
        assert_eq!(r.volumes[0].1, "inuse web");
        assert!(Verb::Stop.already("Error: container x is not running"));
    }

    #[test]
    fn stacks_group() {
        let mk = |n: &str, p: &str, st: &str| Container { id: n.into(), name: n.into(), state: st.into(), project: p.into(), service: n.into(), working_dir: "/opt/x".into(), config_files: vec!["/opt/x/a.yml".into()], ..Default::default() };
        let s = stacks(&[mk("a", "x", "running"), mk("b", "x", "exited"), mk("c", "", "running")]);
        assert_eq!(s.len(), 1);
        assert_eq!((s[0].total, s[0].running), (2, 1));
    }

    #[test]
    fn install_progress() {
        assert_eq!(install_pct(1, 0, false), 0);
        assert_eq!(install_pct(4, 100, false), 55);
        assert_eq!(install_pct(6, 0, true), 100);
        assert_eq!(tag_line("$ sh get-docker.sh"), LineTag::Cmd);
        assert_eq!(tag_line("==> error: x"), LineTag::Err);
    }

    #[test]
    fn impact() {
        assert_eq!(unprotected("/web|no\n/db|always\n/x|\n"), vec!["web".to_owned(), "x".to_owned()]);
    }

    #[test]
    fn networks() {
        let ls = vec![r#"{"Driver":"bridge","ID":"26d5","IPv6":"false","Internal":"false","Labels":"com.docker.compose.project=replyr","Name":"replyr_default","Scope":"local"}"#.to_owned()];
        let ins = vec![r#"{"id":"26d5","name":"replyr_default","ipam":[{"Subnet":"172.18.0.0/16","Gateway":"172.18.0.1"}],"internal":false,"attachable":false,"ipv6":false,"labels":{"com.docker.compose.project":"replyr"}}"#.to_owned()];
        let n = parse_networks(&ls, &ins);
        assert_eq!(n[0].subnet, "172.18.0.0/16");
        assert_eq!(n[0].project, "replyr");
    }
}
