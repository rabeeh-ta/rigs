//! OS Updates: every remote script, built from fixed text. The only values put
//! into scripts are package names (validated), job ids (32 hex) and byte
//! offsets. Section markers are `===NAME===` lines for `remote::sections`.

use super::model::Mgr;

pub const PATH: &str = r#"export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH""#;
pub const APTENV: &str = "DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a NEEDRESTART_SUSPEND=1";

pub const JOBS: &str = "/var/lib/rigs/jobs";
const MARK: &str = "RIGS_JOB_BODY_END";

/// Read-only: OS, package tool and sudo access. Runs as the login user.
pub fn detect() -> String {
    format!(
        r#"{PATH}
LC_ALL=C; export LC_ALL
echo "===KERNEL==="
kernel=$(uname -s 2>/dev/null)
printf 'kernel=%s\n' "$kernel"
if [ "$kernel" != Linux ]; then echo "===END==="; exit 0; fi
echo "===OS==="
ID=; VERSION_ID=; ID_LIKE=; PRETTY_NAME=; UBUNTU_CODENAME=; VERSION_CODENAME=
[ -r /etc/os-release ] && . /etc/os-release
printf 'id=%s\nversionId=%s\nidLike=%s\nname=%s\ncodename=%s\n' "$ID" "$VERSION_ID" "$ID_LIKE" "$PRETTY_NAME" "${{VERSION_CODENAME:-$UBUNTU_CODENAME}}"
printf 'arch=%s\n' "$(uname -m 2>/dev/null)"
echo "===PKG==="
pkg=
for p in apt-get dnf yum zypper apk pacman; do
  if command -v "$p" >/dev/null 2>&1; then pkg=$p; break; fi
done
printf 'pkg=%s\n' "$pkg"
echo "===ACCESS==="
u=$(id -u 2>/dev/null)
printf 'uid=%s\n' "$u"
if [ "$u" = 0 ]; then echo "sudo=root"
elif ! command -v sudo >/dev/null 2>&1; then echo "sudo=missing"
else
  e=$(sudo -n true 2>&1) && echo "sudo=nopass" || {{
    case "$e" in *"not in the sudoers"*|*"may not run sudo"*|*"not allowed to"*) echo "sudo=none" ;; *) echo "sudo=password" ;; esac
    printf 'sudoMsg=%s\n' "$(printf '%s' "$e" | head -n 1)"
  }}
fi
echo "===END==="
"#
    )
}

/// Finds a running package tool. Sets PW (pids) and PKG_WHY. Needs R= first.
const PKG_BUSY: &str = r#"pkg_busy() {
  if command -v fuser >/dev/null 2>&1; then for pl in "$R/var/lib/dpkg/lock-frontend" "$R/var/lib/dpkg/lock" "$R/var/lib/apt/lists/lock" "$R/var/cache/apt/archives/lock" "$R/var/lib/rpm/.rpm.lock"; do
    [ -e "$pl" ] && PW=$(fuser "$pl" 2>/dev/null) && { PKG_WHY="${pl#"$R"} is held by pid $(echo $PW)"; return 0; }
  done; fi
  PW=$(pgrep -f '^([^ ]*/)?(apt|apt-get|aptitude|dpkg|unattended-upgrade|dnf|dnf5|yum|rpm)( |$)|^[^ ]*python[0-9.]*( -[^ ]*)* ([^ ]*/)?(unattended-upgrade|dnf|dnf-3|yum)( |$)' 2>/dev/null) || return 1
  PW=${PW%%[!0-9]*}; PKG_WHY="pid $PW: $(tr '\0' ' ' 2>/dev/null < "/proc/$PW/cmdline")"; return 0
}"#;

fn busy_block() -> String {
    format!(
        r#"echo "===BUSY==="
R=
{PKG_BUSY}
bp=
if pkg_busy; then
  bp=$(echo $PW | awk '{{print $1}}')
  case "$PKG_WHY" in *" is held by pid "*) printf 'lock=%s\n' "${{PKG_WHY%% is held by pid*}}" ;; esac
fi
if [ -n "$bp" ]; then
  printf 'pid=%s\n' "$bp"
  printf 'comm=%s\n' "$(cat /proc/$bp/comm 2>/dev/null)"
  printf 'cmd=%s\n' "$(tr '\0' ' ' < /proc/$bp/cmdline 2>/dev/null | cut -c1-160)"
fi
"#
    )
}

/// Refreshes the package lists unless another tool holds them.
fn refresh_block(cmd: &str) -> String {
    format!(
        r#"echo "===REFRESH==="
if [ -n "$bp" ]; then echo "skipped=busy"
else
  t0=$(date +%s)
  out=$(timeout 240 {cmd} 2>&1); rc=$?
  printf 'rc=%s\nsecs=%s\n' "$rc" "$(( $(date +%s) - t0 ))"
  echo "===REFRESHOUT==="
  printf '%s\n' "$out" | tail -n 30
fi
"#
    )
}

const SCHEDULED: &str = r#"command -v busctl >/dev/null 2>&1 && printf 'scheduled=%s\n' "$(busctl get-property org.freedesktop.login1 /org/freedesktop/login1 org.freedesktop.login1.Manager ScheduledShutdown 2>/dev/null)"
printf 'now=%s\n' "$(date +%s)"
tz="$(timedatectl show -p Timezone --value 2>/dev/null || true)"
[ -n "$tz" ] || tz="$(readlink /etc/localtime 2>/dev/null | sed -n 's|.*/zoneinfo/||p')"
[ -n "$tz" ] || tz="$(cat /etc/timezone 2>/dev/null || true)"
[ -n "$tz" ] || tz="$(date +%Z)"
printf 'tz=%s\n' "$tz"
"#;

const AUTO_APT: &str = r#"echo "tool=unattended-upgrades"
if dpkg-query -W -f='${Status}' unattended-upgrades 2>/dev/null | grep -q "install ok installed"; then echo "installed=yes"; else echo "installed=no"; fi
UU=; UPL=; EN=; RB=; RBT=
eval "$(apt-config shell UU APT::Periodic::Unattended-Upgrade UPL APT::Periodic::Update-Package-Lists EN APT::Periodic::Enable RB Unattended-Upgrade::Automatic-Reboot RBT Unattended-Upgrade::Automatic-Reboot-Time 2>/dev/null)"
printf 'uu=%s\nupl=%s\nenable=%s\nreboot=%s\nrebootTime=%s\n' "$UU" "$UPL" "$EN" "$RB" "$RBT"
apt-config dump Unattended-Upgrade::Allowed-Origins Unattended-Upgrade::Origins-Pattern Unattended-Upgrade::Package-Blacklist 2>/dev/null | grep -E '^Unattended-Upgrade::(Allowed-Origins|Origins-Pattern|Package-Blacklist):: ' | head -n 60 | sed 's/^/list=/'
uf=
for f in /etc/apt/apt.conf.d/*; do
  b=${f##*/}
  case "$b" in *.conf) ;; *.*) continue ;; esac
  [ -f "$f" ] && grep -Eq '^[[:space:]]*APT::Periodic::Unattended-Upgrade[[:space:]]+"' "$f" 2>/dev/null && uf=$b
done
grep -Eq '^[[:space:]]*APT::Periodic::Unattended-Upgrade[[:space:]]+"' /etc/apt/apt.conf 2>/dev/null && uf=apt.conf
printf 'uuFile=%s\n' "$uf"
[ -f /etc/apt/apt.conf.d/52rigs-auto-updates ] && echo "ours=yes"
if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
  echo "systemd=yes"
  printf 'timer=%s\n' "$(systemctl is-enabled apt-daily-upgrade.timer 2>/dev/null)"
  printf 'listsTimer=%s\n' "$(systemctl is-enabled apt-daily.timer 2>/dev/null)"
  systemctl show apt-daily-upgrade.timer -p LastTriggerUSec -p NextElapseUSecRealtime 2>/dev/null
  systemctl show apt-daily-upgrade.service -p Result 2>/dev/null
else
  echo "systemd=no"
  [ -f /etc/cron.daily/apt-compat ] && echo "cron=yes"
fi
log=/var/log/unattended-upgrades/unattended-upgrades.log
[ -r "$log" ] && tail -n 200 "$log" | grep -E 'Starting unattended upgrades script|Packages that will be upgraded:|No packages found that can be upgraded unattended' | tail -n 6 | sed 's/^/log=/'
for f in /etc/apt/apt.conf.d/20auto-upgrades /etc/apt/apt.conf.d/50unattended-upgrades; do head -n 6 "$f" 2>/dev/null; done | grep -Eio 'ansible managed|puppet|chef|salt' | head -n 1 | sed 's/^/managedMark=/'
if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then for s in puppet chef-client salt-minion; do [ "$(systemctl is-active "$s" 2>/dev/null)" = active ] && echo "managedAgent=$s"; done; fi
"#;

const AUTO_DNF: &str = r#"echo "tool=dnf-automatic"
case "$(readlink -f "$(command -v dnf 2>/dev/null)" 2>/dev/null)" in */dnf5) echo "dnf5=yes" ;; esac
if rpm -q dnf-automatic >/dev/null 2>&1 || rpm -q dnf5-plugin-automatic >/dev/null 2>&1; then echo "installed=yes"; else echo "installed=no"; fi
[ -f /etc/systemd/system/rigs-security-updates.service ] && echo "ours=yes"
for f in /etc/dnf/automatic.conf $(ls /etc/dnf/automatic.conf.d/*.conf 2>/dev/null); do [ -r "$f" ] && awk -F= '/^\[/ {s=$0} s=="[commands]" && $1 ~ /^[[:space:]]*(apply_updates|upgrade_type|reboot)[[:space:]]*$/ {k=$1; v=$2; gsub(/[[:space:]]/, "", k); gsub(/^[[:space:]]+|[[:space:]]+$/, "", v); print "conf." k "=" v}' "$f"; done
if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
  echo "systemd=yes"
  for u in rigs-security-updates dnf-automatic-install dnf-automatic dnf5-automatic; do printf 'unit.%s=%s\n' "$u" "$(systemctl is-enabled "$u.timer" 2>/dev/null)"; done
  t=; for u in rigs-security-updates dnf-automatic-install dnf5-automatic dnf-automatic; do [ "$(systemctl is-enabled "$u.timer" 2>/dev/null)" = enabled ] && { t=$u; break; }; done
  if [ -n "$t" ]; then systemctl show "$t".timer -p LastTriggerUSec -p NextElapseUSecRealtime 2>/dev/null
systemctl show "$t".service -p Result 2>/dev/null; fi
else
  echo "systemd=no"
fi
for f in /etc/dnf/automatic.conf /etc/dnf/dnf.conf; do head -n 6 "$f" 2>/dev/null; done | grep -Eio 'ansible managed|puppet|chef|salt' | head -n 1 | sed 's/^/managedMark=/'
if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then for s in puppet chef-client salt-minion; do [ "$(systemctl is-active "$s" 2>/dev/null)" = active ] && echo "managedAgent=$s"; done; fi
"#;

const AUTO_YUM: &str = r#"echo "tool=yum-cron"
if rpm -q yum-cron >/dev/null 2>&1; then echo "installed=yes"; else echo "installed=no"; fi
if command -v systemctl >/dev/null 2>&1; then echo "systemd=yes"; printf 'yumCron=%s\n' "$(systemctl is-enabled yum-cron 2>/dev/null)"; fi
[ -f /var/lock/subsys/yum-cron ] && echo "yumFlag=yes"
[ -r /etc/yum/yum-cron.conf ] && awk -F= '/^\[/ {s=$0} s=="[commands]" && $1 ~ /^[[:space:]]*(apply_updates|update_cmd)[[:space:]]*$/ {k=$1; v=$2; gsub(/[[:space:]]/, "", k); gsub(/^[[:space:]]+|[[:space:]]+$/, "", v); print "conf." k "=" v}' /etc/yum/yum-cron.conf
"#;

fn auto_block(mgr: Mgr) -> String {
    let tool = match mgr {
        Mgr::Apt => AUTO_APT,
        Mgr::Dnf => AUTO_DNF,
        Mgr::Yum => AUTO_YUM,
    };
    format!("echo \"===AUTO===\"\n{tool}{SCHEDULED}")
}

/// Read-only: the automatic-updates state on its own.
pub fn auto_read(mgr: Mgr) -> String {
    format!("{PATH}\nLC_ALL=C; export LC_ALL\n{}echo \"===END===\"\n", auto_block(mgr))
}

const APT_LIST: &str = r#"sim=$(apt-get -s -o Debug::NoLocking=1 upgrade --with-new-pkgs 2>&1); src=$?
echo "===SIM==="
printf '%s\n' "$sim" | grep -v '^Conf '
echo "===SIMRC==="
printf 'rc=%s\n' "$src"
echo "===URIS==="
apt-get --print-uris -qq -o Debug::NoLocking=1 upgrade --with-new-pkgs 2>/dev/null | awk '{print $2, $3}'
echo "===REBOOT==="
if [ -f /var/run/reboot-required ]; then echo "required=yes"; else echo "required=no"; fi
[ -r /var/run/reboot-required.pkgs ] && sort -u /var/run/reboot-required.pkgs | head -n 20 | sed 's/^/pkg=/'
echo "===RELEASE==="
f=/var/lib/ubuntu-release-upgrader/release-upgrade-available
[ -r "$f" ] && head -n 3 "$f"
echo "===STAMP==="
stat -c %Y /var/lib/apt/periodic/update-success-stamp 2>/dev/null || stat -c %Y /var/cache/apt/pkgcache.bin 2>/dev/null
"#;

fn rpm_list(m: &str) -> String {
    let c = r#"$( [ -n "$bp" ] && echo -C )"#;
    let adv_list = if m == "dnf" { format!("dnf -q {c} updateinfo list --updates 2>/dev/null") } else { format!("yum -q {c} updateinfo list updates 2>/dev/null") };
    let sizes = if m == "dnf" { "dnf -q -C repoquery --upgrades --latest-limit 1 --qf '%{name} %{downloadsize}\\n' 2>/dev/null" } else { ":" };
    format!(
        r#"chk=$({m} -q {c} check-update 2>&1); crc=$?
echo "===CHECK==="
printf '%s\n' "$chk"
echo "===CHECKRC==="
printf 'rc=%s\n' "$crc"
echo "===ADVISORIES==="
{adv_list}
echo "===SIZES==="
{sizes}
echo "===INSTALLED==="
printf '%s\n' "$chk" | awk '/^Obsoleting/ {{exit}} $1 ~ /\./ {{n=$1; sub(/\.[^.]*$/, "", n); print n}}' | sort -u | xargs -r rpm -q --qf '%{{NAME}}.%{{ARCH}} %|EPOCH?{{%{{EPOCH}}:}}:{{}}|%{{VERSION}}-%{{RELEASE}}\n' 2>/dev/null | grep -v 'not installed'
echo "===REBOOT==="
if command -v needs-restarting >/dev/null 2>&1; then nr="needs-restarting -r"
elif {m} needs-restarting --help >/dev/null 2>&1; then nr="{m} needs-restarting -r"
else nr=; fi
if [ -n "$nr" ]; then
  why=$($nr 2>&1)
  case "$why" in *"Reboot is required"*) echo "needsRestarting=1" ;; *"should not be necessary"*|*"No core libraries"*) echo "needsRestarting=0" ;; esac
  printf '%s\n' "$why" | sed -n 's/^ *\* /pkg=/p' | head -n 20
fi
printf 'running=%s\n' "$(uname -r 2>/dev/null)"
printf 'newest=%s\n' "$(rpm -q --last kernel-core kernel 2>/dev/null | grep -v 'not installed' | head -n 1 | awk '{{print $1}}')"
echo "===STAMP==="
find /var/cache/dnf /var/cache/yum -maxdepth 4 -name repomd.xml -printf '%T@\n' 2>/dev/null | sort -n | tail -n 1 | cut -d. -f1
"#
    )
}

/// The update list. `refresh` first refreshes the package lists (needs root);
/// without it the apt list is read-only and works as the login user.
pub fn list(mgr: Mgr, refresh: bool) -> String {
    let mut s = format!("{PATH}\nLC_ALL=C; export LC_ALL\n");
    if mgr == Mgr::Apt {
        s.push_str("DEBIAN_FRONTEND=noninteractive; export DEBIAN_FRONTEND\n");
    }
    s.push_str(&busy_block());
    if refresh {
        s.push_str(&refresh_block(match mgr {
            Mgr::Apt => "apt-get update -q",
            Mgr::Dnf => "dnf -q makecache",
            Mgr::Yum => "yum -q makecache",
        }));
    }
    match mgr {
        Mgr::Apt => s.push_str(APT_LIST),
        Mgr::Dnf => s.push_str(&rpm_list("dnf")),
        Mgr::Yum => s.push_str(&rpm_list("yum")),
    }
    s.push_str(&auto_block(mgr));
    s.push_str("echo \"===END===\"\n");
    s
}

// ---- background jobs ----

const JOB_ALIVE: &str = r#"job_alive() {
  if [ -d /proc/self ]; then
    [ -d /proc/1 ] || { echo unknown; return; }
    [ -d "/proc/$2" ] || { echo no; return; }
    if [ -r "/proc/$2/cmdline" ] && ! tr '\000' ' ' < "/proc/$2/cmdline" | grep -qF "$1/run.sh"; then echo no; return; fi
    echo yes
  elif ps -p "$2" >/dev/null 2>&1; then echo yes
  else echo no
  fi
}"#;

const LAUNCH: &str = r#"set -u
umask 022
ROOT='/var/lib/rigs'
JOBS='/var/lib/rigs/jobs'
LOCKS='/run/rigs/locks'
LOCK="$LOCKS/os-updates"
KIND='@KIND@'
@JOB_ALIVE@
user=${SUDO_USER:-$(id -un)}
case "$user" in ''|*[[:cntrl:]]*) echo "JOB=error reason=user"; exit 0 ;; esac
group=$(id -gn "$user" 2>/dev/null) || group=
mkdir -p "$JOBS" "$LOCKS" || { echo "JOB=error reason=mkdir"; exit 0; }
chmod 0711 "$ROOT" "$JOBS" 2>/dev/null
chmod 0755 "$LOCKS" 2>/dev/null
for d in "$JOBS"/*; do
  case "${d##*/}" in *[!0-9a-f]*) continue ;; esac
  [ ${#d} -eq $((${#JOBS} + 33)) ] || continue
  if [ -f "$d/done" ]; then [ -n "$(find "$d/done" -mmin +1440 2>/dev/null)" ] && rm -rf "$d"
  elif [ -n "$(find "$d" -maxdepth 0 -mmin +1440 2>/dev/null)" ]; then
    p=$(cat "$d/pid" 2>/dev/null)
    if [ -z "$p" ] || [ "$(job_alive "$d" "$p")" = no ]; then rm -rf "$d"; fi
  fi
done
id=$(od -An -N16 -tx1 /dev/urandom 2>/dev/null | tr -d ' \n')
case "$id" in ''|*[!0-9a-f]*) echo "JOB=error reason=id"; exit 0 ;; esac
[ ${#id} -eq 32 ] || { echo "JOB=error reason=id"; exit 0; }
take_lock() { ( set -C; printf 'jobId=%s\nuser=%s\nkind=%s\nstartedAt=%s\n' "$id" "$user" "$KIND" "$(date +%s)" > "$LOCK" ) 2>/dev/null; }
if ! take_lock; then
  held=$(sed -n 's/^jobId=//p' "$LOCK" 2>/dev/null)
  started=$(sed -n 's/^startedAt=//p' "$LOCK" 2>/dev/null)
  pid=$(cat "$JOBS/$held/pid" 2>/dev/null)
  live=no
  if [ -n "$held" ] && [ ! -f "$JOBS/$held/done" ]; then
    if [ -n "$pid" ]; then [ "$(job_alive "$JOBS/$held" "$pid")" = no ] || live=yes
    elif [ $(( $(date +%s) - ${started:-0} )) -lt 60 ]; then live=yes
    fi
  fi
  if [ "$live" = yes ]; then printf 'JOB=running jobId=%s\n' "$held"; cat "$LOCK"; exit 0; fi
  rm -f "$LOCK"
  take_lock || { echo "JOB=error reason=lock"; exit 0; }
fi
J="$JOBS/$id"
mkdir -m 0700 "$J" || { rm -f "$LOCK"; echo "JOB=error reason=mkdir"; exit 0; }
cat > "$J/job.sh" <<'RIGS_JOB_BODY_END'
@BODY@
RIGS_JOB_BODY_END
cat > "$J/meta" <<'RIGS_JOB_BODY_END'
@META@
RIGS_JOB_BODY_END
cat > "$J/run.sh" <<'RIGS_JOB_BODY_END'
J=$1; LOCK=$2; ID=$3
trap 'stopped=1' TERM INT HUP
sh "$J/job.sh" "$J" >> "$J/job.log" 2>&1 < /dev/null
rc=$?
printf 'DONE=%s\n' "$rc" > "$J/done.tmp" && mv -f "$J/done.tmp" "$J/done"
grep -qx "jobId=$ID" "$LOCK" 2>/dev/null && rm -f "$LOCK"
exit 0
RIGS_JOB_BODY_END
: > "$J/job.log"
read=sudo
if [ "$user" = "$(id -un)" ]; then
  read=plain
elif [ -n "$group" ] && [ "$group" = "$user" ] && chgrp "$group" "$J" "$J/job.log" "$J/meta" 2>/dev/null; then
  chmod 0750 "$J"; chmod 0640 "$J/job.log"; read=plain
elif command -v setfacl >/dev/null 2>&1 && setfacl -m "u:$user:rx" "$J" 2>/dev/null && setfacl -m "u:$user:r" "$J/job.log" 2>/dev/null; then
  read=plain
fi
SCOPE=
if [ -d /run/systemd/system ] && command -v systemd-run >/dev/null 2>&1 && systemd-run --scope --quiet --collect true >/dev/null 2>&1; then SCOPE="systemd-run --scope --quiet --collect --unit=rigs-job-$id"; fi
if command -v setsid >/dev/null 2>&1; then
  $SCOPE setsid sh "$J/run.sh" "$J" "$LOCK" "$id" < /dev/null > /dev/null 2>&1 &
else
  nohup sh "$J/run.sh" "$J" "$LOCK" "$id" < /dev/null > /dev/null 2>&1 &
fi
echo $! > "$J/pid"
printf 'JOB=started jobId=%s read=%s\n' "$id" "$read"
"#;

/// Wraps `body` into the detached-job launcher (run as root). None if a line
/// of the body or meta would end the heredoc early.
pub fn launch(kind: &str, body: &str, meta: &str) -> Option<String> {
    if body.lines().chain(meta.lines()).any(|l| l.trim() == MARK) || !kind.chars().all(|c| c.is_ascii_lowercase() || c == '-') {
        return None;
    }
    Some(LAUNCH.replace("@KIND@", kind).replace("@JOB_ALIVE@", JOB_ALIVE).replace("@META@", meta).replace("@BODY@", body.trim_end()))
}

/// Reads the job's state and up to 64 KiB of its log from `offset`.
pub fn follow(job: &str, offset: u64) -> String {
    format!(
        r#"JOBS='{JOBS}'
{JOB_ALIVE}
J="$JOBS/{job}"
[ -d "$J" ] || {{ echo "FOLLOW=gone"; exit 0; }}
[ -r "$J/job.log" ] || {{ echo "FOLLOW=denied"; exit 0; }}
echo "FOLLOW=ok"
if [ -f "$J/done" ]; then cat "$J/done"
else pid=$(cat "$J/pid" 2>/dev/null); [ -n "$pid" ] && printf 'ALIVE=%s\n' "$(job_alive "$J" "$pid")"
fi
printf 'chunk='
tail -c +{} "$J/job.log" | head -c 65536 | base64 | tr -d '\n'
echo
"#,
        offset + 1
    )
}

/// Lists unfinished OS-update jobs (started from any window or device).
pub fn find_runs() -> String {
    format!(
        r#"JOBS='{JOBS}'
LOCKS='/run/rigs/locks'
{JOB_ALIVE}
for L in "$LOCKS"/os-updates*; do
  [ -f "$L" ] || continue
  id=$(sed -n 's/^jobId=//p' "$L" 2>/dev/null); kind=$(sed -n 's/^kind=//p' "$L" 2>/dev/null); s=$(sed -n 's/^startedAt=//p' "$L" 2>/dev/null)
  case "$id" in ''|*[!0-9a-f]*) continue ;; esac
  J="$JOBS/$id"
  [ -f "$J/done" ] && continue
  pid=$(cat "$J/pid" 2>/dev/null)
  [ -n "$pid" ] && [ "$(job_alive "$J" "$pid")" = no ] && continue
  meta=$(base64 < "$J/meta" 2>/dev/null | tr -d '\n')
  printf 'JOBLIST id=%s kind=%s started=%s meta=%s\n' "$id" "$kind" "${{s:-0}}" "$meta"
done
echo "JOBLIST=end"
"#
    )
}

/// Waits (up to 120 s) for another package tool to finish.
fn lock_wait() -> String {
    format!(
        r#"R=
{PKG_BUSY}
waited=0; last=
while pkg_busy; do
  p=$(echo $PW | awk '{{print $1}}')
  if [ "$p" != "$last" ] || [ $((waited % 10)) -eq 0 ]; then
    printf 'WAIT pid=%s waited=%s comm=%s cmd=%s\n' "$p" "$waited" "$(cat /proc/$p/comm 2>/dev/null)" "$(tr '\0' ' ' < /proc/$p/cmdline 2>/dev/null | cut -c1-120)"
    last=$p
  fi
  if [ "$waited" -ge 120 ]; then echo "RESULT=lock_busy"; exit 75; fi
  sleep 2; waited=$((waited + 2))
done
[ "$waited" -gt 0 ] && echo "WAIT=done waited=$waited"
"#
    )
}

fn step(name: &str, shown: &str, command: &str, abort: bool) -> String {
    let mut s = format!("printf '==> STEP %s %s\\n' {name} \"$(date +%s)\"\nprintf '%s\\n' '$ {shown}'\n{command}\nrc=$?\nprintf '==> END %s rc=%s %s\\n' {name} \"$rc\" \"$(date +%s)\"\n");
    if abort {
        s.push_str(&format!("if [ \"$rc\" -ne 0 ]; then printf 'RESULT step={name} rc=%s\\n' \"$rc\"; exit \"$rc\"; fi\n"));
    }
    s
}

/// `apt-get update`, retried while another update holds the lists. A failure
/// here (often one broken third-party repo) is reported but does not stop
/// the install, which still uses the lists it has.
fn apt_refresh_step(sudo: &str) -> String {
    format!(
        r#"printf '==> STEP refresh %s\n' "$(date +%s)"
printf '%s\n' '$ {sudo}apt-get update'
n=0
while :; do
apt-get update
rc=$?
if [ "$rc" -ne 0 ] && [ "$n" -lt 40 ] && tail -n 4 "$1/job.log" 2>/dev/null | grep -q 'Could not get lock /var/lib/apt/lists/lock'; then
  n=$((n + 1)); echo "Another apt-get update holds the package lists; trying again in 3 s"; sleep 3
else break; fi
done
printf '==> END refresh rc=%s %s\n' "$rc" "$(date +%s)"
if [ "$rc" -ne 0 ]; then echo "W: apt-get update exited with $rc; installing from the package lists the server has."; fi
rc=0
"#
    )
}

const REBOOT_DETECT_APT: &str = r#"if [ -f /var/run/reboot-required ]; then echo "REBOOT=yes"; else echo "REBOOT=no"; fi
[ -r /var/run/reboot-required.pkgs ] && sort -u /var/run/reboot-required.pkgs | head -n 20 | sed 's/^/REBOOTPKG=/'
"#;

fn reboot_detect_rpm(m: &str) -> String {
    format!(
        r#"ans=
if command -v needs-restarting >/dev/null 2>&1; then nr="needs-restarting -r"
elif {m} needs-restarting --help >/dev/null 2>&1; then nr="{m} needs-restarting -r"
else nr=; fi
if [ -n "$nr" ]; then
  why=$($nr 2>&1)
  case "$why" in *"Reboot is required"*) ans=yes ;; *"should not be necessary"*|*"No core libraries"*) ans=no ;; esac
  [ "$ans" = yes ] && printf '%s\n' "$why" | sed -n 's/^ *\* /REBOOTPKG=/p' | head -n 20
fi
if [ -z "$ans" ]; then
  newest=$(rpm -q --last kernel-core kernel 2>/dev/null | grep -v 'not installed' | head -n 1 | awk '{{print $1}}')
  case "$newest" in ''|*"$(uname -r)"*) ans=no ;; *) ans=yes; echo "REBOOTPKG=kernel" ;; esac
fi
echo "REBOOT=$ans"
"#
    )
}

pub fn valid_pkg(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty() && b.len() <= 128 && b[0].is_ascii_alphanumeric() && b.iter().all(|c| c.is_ascii_alphanumeric() || b".+_~:-".contains(c))
}

/// The install command for `pkgs`, as run (`real`) and as shown.
pub fn install_cmd(mgr: Mgr, pkgs: &[String]) -> String {
    let list = pkgs.join(" ");
    match mgr {
        Mgr::Apt => format!("{APTENV} apt-get install --only-upgrade -y -o DPkg::Lock::Timeout=120 -o Dpkg::Options::=--force-confdef -o Dpkg::Options::=--force-confold {list}"),
        Mgr::Dnf => format!("dnf upgrade -y {list}"),
        Mgr::Yum => format!("yum update -y {list}"),
    }
}

/// The steps a confirm dialog shows.
pub fn preview(mgr: Mgr, pkgs: &[String], repair: bool, sudo: &str) -> String {
    let mut steps = vec![];
    if repair && mgr == Mgr::Apt {
        steps.push(format!("{sudo}dpkg --configure -a"));
    }
    if mgr == Mgr::Apt {
        steps.push(format!("{sudo}apt-get update"));
    }
    steps.push(format!("{sudo}{}", install_cmd(mgr, pkgs)));
    steps.join(" && \\\n  ")
}

/// The detached job that installs `pkgs`.
pub fn apply_body(mgr: Mgr, pkgs: &[String], repair: bool, sudo: &str) -> Option<String> {
    if pkgs.is_empty() || !pkgs.iter().all(|p| valid_pkg(p)) {
        return None;
    }
    let mut s = format!("set -u\n{PATH}\nLC_ALL=C; export LC_ALL\n{}rc=0\n", lock_wait());
    if repair && mgr == Mgr::Apt {
        s.push_str(&step("repair", &format!("{sudo}dpkg --configure -a"), &format!("{APTENV} dpkg --force-confdef --force-confold --configure -a"), true));
    }
    if mgr == Mgr::Apt {
        s.push_str(&apt_refresh_step(sudo));
    }
    let cmd = install_cmd(mgr, pkgs);
    s.push_str(&step("install", &format!("{sudo}{cmd}"), &cmd, false));
    s.push_str("printf '==> STEP reboot %s\\n' \"$(date +%s)\"\n");
    match mgr {
        Mgr::Apt => s.push_str(REBOOT_DETECT_APT),
        Mgr::Dnf => s.push_str(&reboot_detect_rpm("dnf")),
        Mgr::Yum => s.push_str(&reboot_detect_rpm("yum")),
    }
    s.push_str("printf '==> END reboot rc=0 %s\\n' \"$(date +%s)\"\nprintf 'RESULT rc=%s\\n' \"$rc\"\nexit \"$rc\"\n");
    Some(s)
}

/// Turns automatic security updates on or off (apt or dnf).
pub fn auto_body(mgr: Mgr, on: bool, installed: bool, enable_was_zero: bool, dnf5: bool, ours: bool, server_unit: Option<&str>, systemd: bool, sudo: &str) -> Option<String> {
    let who = r#"WHO="Rigs (OS Updates > Automatic security updates) on $(date +%F), SSH user ${SUDO_USER:-$(id -un)}""#;
    let mut s = format!("set -u\n{PATH}\nLC_ALL=C; export LC_ALL\n{who}\n");
    let need_install = on && !installed;
    if need_install {
        s.push_str(&lock_wait());
    }
    s.push_str("rc=0\n");
    let log = |msg: &str| step("log", "logger -t rigs …", &format!("command -v logger >/dev/null 2>&1 && logger -t rigs 'OS Updates: {msg}' || true"), false);
    match (mgr, on) {
        (Mgr::Apt, true) => {
            if need_install {
                s.push_str(&apt_refresh_step(sudo));
                s.push_str(&step("install", &format!("{sudo}apt-get install -y unattended-upgrades"), &format!("{APTENV} apt-get install -y -o DPkg::Lock::Timeout=120 unattended-upgrades"), true));
            }
            let enable = if enable_was_zero { "APT::Periodic::Enable \"1\";\n" } else { "" };
            let write = format!(
                "{{ printf '// Written by %s.\\n' \"$WHO\"; cat <<'EOF'\n// Turns on unattended-upgrades. Overrides 20auto-upgrades, which is not changed. To undo, delete this file.\nAPT::Periodic::Update-Package-Lists \"1\";\nAPT::Periodic::Unattended-Upgrade \"1\";\n{enable}EOF\n}} > /etc/apt/apt.conf.d/52rigs-auto-updates"
            );
            s.push_str(&step("settings", "write /etc/apt/apt.conf.d/52rigs-auto-updates", &write, true));
            if systemd {
                s.push_str(&step(
                    "timers",
                    &format!("{sudo}systemctl enable --now apt-daily.timer apt-daily-upgrade.timer"),
                    "systemctl unmask apt-daily.timer apt-daily-upgrade.timer >/dev/null 2>&1; systemctl enable --now apt-daily.timer apt-daily-upgrade.timer",
                    true,
                ));
            }
            s.push_str(&log("automatic security updates on"));
        }
        (Mgr::Apt, false) => {
            let write = "{ printf '// Written by %s.\\n' \"$WHO\"; cat <<'EOF'\n// Turns off unattended-upgrades. Overrides 20auto-upgrades, which is not changed. To undo, delete this file.\nAPT::Periodic::Unattended-Upgrade \"0\";\nEOF\n} > /etc/apt/apt.conf.d/52rigs-auto-updates";
            s.push_str(&step("settings", "write /etc/apt/apt.conf.d/52rigs-auto-updates", write, true));
            s.push_str(&log("automatic security updates off"));
        }
        (Mgr::Dnf, true) => {
            if !systemd {
                return None;
            }
            if need_install {
                let pkg = if dnf5 { "dnf5-plugin-automatic" } else { "dnf-automatic" };
                s.push_str(&step("install", &format!("{sudo}dnf install -y {pkg}"), &format!("dnf install -y {pkg}"), true));
            }
            if !dnf5 {
                let conf = "{ printf '# Written by %s.\\n' \"$WHO\"; cat <<'EOF'\n# Used only by rigs-security-updates.service; /etc/dnf/automatic.conf is not changed.\n[commands]\nupgrade_type = security\ndownload_updates = yes\napply_updates = yes\n[emitters]\nemit_via = stdio\nEOF\n} > /etc/dnf/rigs-automatic.conf";
                s.push_str(&step("settings", "write /etc/dnf/rigs-automatic.conf", conf, true));
            }
            let exec = if dnf5 { "ExecStart=/usr/bin/dnf5 -y upgrade --security --refresh" } else { "ExecStart=/usr/bin/dnf-automatic /etc/dnf/rigs-automatic.conf --timer --installupdates" };
            let service = format!(
                "{{ printf '# Written by %s.\\n' \"$WHO\"; cat <<'EOF'\n# To undo, turn automatic updates off in Rigs, or: systemctl disable --now rigs-security-updates.timer, then delete this file, rigs-security-updates.timer and /etc/dnf/rigs-automatic.conf.\n[Unit]\nDescription=Rigs: install security updates\nAfter=network-online.target\n[Service]\nType=oneshot\nNice=19\nIOSchedulingClass=2\nIOSchedulingPriority=7\n{exec}\nEOF\n}} > /etc/systemd/system/rigs-security-updates.service"
            );
            s.push_str(&step("service", "write /etc/systemd/system/rigs-security-updates.service", &service, true));
            let timer = "{ printf '# Written by %s.\\n' \"$WHO\"; cat <<'EOF'\n[Unit]\nDescription=Rigs: security updates, daily at 03:00 server time\n[Timer]\nOnCalendar=*-*-* 03:00\nRandomizedDelaySec=0\nPersistent=false\n[Install]\nWantedBy=timers.target\nEOF\n} > /etc/systemd/system/rigs-security-updates.timer";
            s.push_str(&step("window", "write /etc/systemd/system/rigs-security-updates.timer", timer, true));
            s.push_str(&step(
                "reload",
                &format!("{sudo}systemctl enable --now rigs-security-updates.timer"),
                "systemctl daemon-reload && systemctl enable rigs-security-updates.timer && systemctl restart rigs-security-updates.timer",
                true,
            ));
            s.push_str(&log("automatic security updates on, daily at 03:00 server time"));
        }
        (Mgr::Dnf, false) => {
            if ours {
                s.push_str(&step(
                    "settings",
                    &format!("{sudo}systemctl disable --now rigs-security-updates.timer"),
                    "systemctl disable --now rigs-security-updates.timer; rm -f /etc/dnf/rigs-automatic.conf /etc/systemd/system/rigs-security-updates.service /etc/systemd/system/rigs-security-updates.timer && systemctl daemon-reload",
                    true,
                ));
            }
            if let Some(u) = server_unit {
                if !["dnf-automatic-install", "dnf-automatic", "dnf5-automatic"].contains(&u) {
                    return None;
                }
                s.push_str(&step("timers", &format!("{sudo}systemctl disable --now {u}.timer"), &format!("systemctl disable --now {u}.timer"), true));
            }
            s.push_str(&log("automatic security updates off"));
        }
        (Mgr::Yum, _) => return None,
    }
    s.push_str("printf 'RESULT rc=0\\n'\nexit 0\n");
    Some(s)
}

// ---- reboot ----

pub const BOOT_READ: &str = r#"printf 'BOOTID=%s\n' "$(cat /proc/sys/kernel/random/boot_id 2>/dev/null)"
printf 'KERNEL=%s\n' "$(uname -r 2>/dev/null)"
"#;

pub fn reboot_send() -> String {
    format!(
        r#"{PATH}
LC_ALL=C; export LC_ALL
via=""
out=""
if command -v systemd-run >/dev/null 2>&1; then
  if out=$(systemd-run --on-active=3 --timer-property=AccuracySec=100ms systemctl reboot 2>&1); then via=systemd-run
  elif out=$(systemd-run --on-active=3 systemctl reboot 2>&1); then via=systemd-run
  fi
fi
if [ -z "$via" ] && command -v shutdown >/dev/null 2>&1; then
  if out2=$(shutdown -r +0 2>&1); then via=shutdown; else out="$out
$out2"; fi
fi
if [ -z "$via" ]; then
  printf '%s\n' "$out" | sed '/^$/d' | tail -n 4 | sed 's/^/ERR=/'
  echo "VIA=none"
  exit 1
fi
echo "VIA=$via"
"#
    )
}

pub fn cancel_reboot() -> String {
    format!("{PATH}\nshutdown -c")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launcher_rejects_marker() {
        assert!(launch("os-updates", "echo hi\nRIGS_JOB_BODY_END\n", "").is_none());
        let s = launch("os-updates", "echo hi", "title=x").unwrap();
        assert!(s.contains("cat > \"$J/job.sh\" <<'RIGS_JOB_BODY_END'\necho hi\nRIGS_JOB_BODY_END"));
        assert!(!s.contains('@'));
    }

    #[test]
    fn pkg_names() {
        assert!(valid_pkg("libstdc++6"));
        assert!(valid_pkg("linux-image-6.8.0-1016-oracle"));
        assert!(!valid_pkg("a;rm"));
        assert!(!valid_pkg("-x"));
        assert!(apply_body(Mgr::Apt, &["x y".into()], false, "").is_none());
    }

    /// Writes every script to $RIGS_DUMP (for `bash -n` / shellcheck by hand).
    #[test]
    fn dump_scripts() {
        let Ok(dir) = std::env::var("RIGS_DUMP") else { return };
        let w = |n: &str, s: String| std::fs::write(format!("{dir}/{n}.sh"), s).unwrap();
        w("detect", detect());
        w("list_apt", list(Mgr::Apt, false));
        w("check_apt", list(Mgr::Apt, true));
        w("list_dnf", list(Mgr::Dnf, true));
        w("list_yum", list(Mgr::Yum, false));
        w("auto_apt", auto_read(Mgr::Apt));
        w("auto_dnf", auto_read(Mgr::Dnf));
        w("follow", follow("0123456789abcdef0123456789abcdef", 10));
        w("find", find_runs());
        let body = apply_body(Mgr::Apt, &["tmux".into(), "gpgv".into()], true, "sudo ").unwrap();
        w("apply_body_apt", body.clone());
        w("launch_apt", launch("os-updates", &body, "title=x").unwrap());
        w("apply_body_dnf", apply_body(Mgr::Dnf, &["kernel.x86_64".into()], false, "sudo ").unwrap());
        w("auto_on_apt", auto_body(Mgr::Apt, true, false, true, false, false, None, true, "sudo ").unwrap());
        w("auto_off_apt", auto_body(Mgr::Apt, false, true, false, false, true, None, true, "sudo ").unwrap());
        w("auto_on_dnf", auto_body(Mgr::Dnf, true, false, false, false, false, None, true, "sudo ").unwrap());
        w("auto_off_dnf", auto_body(Mgr::Dnf, false, true, false, false, true, Some("dnf-automatic"), true, "sudo ").unwrap());
        w("reboot", reboot_send());
    }
}
