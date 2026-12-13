//! The server-side shell of the Backup section, ported from the CtrlOps spec
//! (docs/spec/files-deploy-backup-ssh-alerts.md §3.6-3.7) with every
//! `ctrlops` token renamed to `rigs`. The `BK=` / `JOB=` / `FOLLOW=` /
//! `CANCEL=` / `BKRESULT` / `==> STEP` protocols are kept as they are.
//!
//! Docker-volume paths are left out. Added: a `db` job kind that dumps a
//! PostgreSQL, MySQL or SQLite database to a temp folder, then archives and
//! uploads it with the same pipeline as a folder.

use crate::ssh::{Output, Session, sh_quote};
use base64::Engine;
use std::time::Duration;

pub const RCLONE_MIN: &str = "1.60.0";
pub const RCLONE_PIN: &str = "1.75.2";
const RCLONE_SUM_AMD64: &str = "349ac8fba6ff65d6247043f1750cdcb518ec5d500ef91463a10d37c0ccdf3702";
const RCLONE_SUM_ARM64: &str = "7e1e8d69654941b7b7df84ee74c5f7fb09cce7d5496947fb7bf16b55ff427d10";
pub const SF_PLACEHOLDER: &str = "__RIGS_SERVER_FOLDER__";

fn q(s: &str) -> String {
    sh_quote(s)
}

pub fn b64(s: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(s.as_bytes())
}

/// Runs `script` with `sh` from a temp file. The script travels on stdin, and
/// so do the secrets (one base64 line each, read into exported variables), so
/// no secret ever appears on a command line.
pub fn run(session: &Session, script: &str, secrets: &[(&str, &str)], timeout: Duration) -> anyhow::Result<Output> {
    let mut cmd = String::new();
    let mut stdin = String::new();
    for (name, value) in secrets {
        cmd.push_str(&format!("IFS= read -r {name}; export {name}; "));
        stdin.push_str(&b64(value));
        stdin.push('\n');
    }
    cmd.push_str(r#"t=$(mktemp 2>/dev/null) || exit 125; trap 'rm -f "$t"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM; cat > "$t"; sh "$t" </dev/null; r=$?; rm -f "$t"; exit $r"#);
    stdin.push_str(script);
    if !script.ends_with('\n') {
        stdin.push('\n');
    }
    session.exec_with_stdin(&cmd, Some(stdin.as_bytes()), Some(timeout))
}

// ---- shared fragments (§3.6) ----

pub const L_PATH: &str = r#"PATH="${PATH:-/usr/bin:/bin}:/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin"; export PATH"#;

pub const L_ROOT: &str = r#"if [ "$(id -u)" = 0 ]; then ROOT=/var/lib/rigs/backups; else [ -n "${HOME:-}" ] || { echo "BK=error reason=home"; exit 0; }; ROOT="$HOME/.local/share/rigs/backups"; fi"#;

const L_BOOT: &str = r#"BOOT=$(cat /proc/sys/kernel/random/boot_id 2>/dev/null) || BOOT=; [ -n "$BOOT" ] || BOOT=none"#;

const L_JSONVAL: &str = r#"jv() { if [ -n "$1" ]; then printf '"%s"' "$1"; else printf null; fi; }
nv() { if [ -n "$1" ]; then printf '%s' "$1"; else printf null; fi; }
now_iso() { date -u +%Y-%m-%dT%H:%M:%SZ; }"#;

const L_ISO: &str = r#"ISO_AWK='function ep(s,  a, y, m, d) { if (split(s, a, /[-T:.Z+]/) < 6) return -1; y = a[1] + 0; m = a[2] + 0; d = a[3] + 0; if (m <= 2) { y--; m += 12 } return (365 * y + int(y / 4) - int(y / 100) + int(y / 400) + int((153 * (m - 3) + 2) / 5) + d - 719469) * 86400 + a[4] * 3600 + a[5] * 60 + a[6] }'
iso_epoch() { printf '%s\n' "$1" | awk "$ISO_AWK"' { print ep($0) }'; }"#;

const L_MKD: &str = r#"mkd() { [ -d "$1" ] && return 0; mkdir -p "$1" && chmod "$2" "$1"; }
case "$(cat "$ROOT/.read" 2>/dev/null)" in group) DM=2750 ;; acl) DM=0750 ;; *) DM=0700 ;; esac"#;

const L_LOCKS: &str = r#"HELD=
mk_lock() {
  ml_d="$ROOT/locks/$1.d"
  if ! mkdir "$ml_d" 2>/dev/null; then
    ml_p=; ml_b=; read -r ml_p ml_b < "$ml_d/owner" 2>/dev/null
    if [ -z "$ml_p" ]; then [ -n "$(find "$ml_d" -maxdepth 0 -mmin -1 2>/dev/null)" ] && return 1
    elif [ "$ml_b" = "$BOOT" ] && kill -0 "$ml_p" 2>/dev/null; then return 1; fi
    rm -rf "$ml_d"; mkdir "$ml_d" 2>/dev/null || return 1
  fi
  printf '%s %s\n' "$$" "$BOOT" > "$ml_d/owner"; HELD="$HELD $1"; return 0
}
free_locks() { for ml_n in $HELD; do rm -rf "$ROOT/locks/$ml_n.d"; done; HELD=; }
lock_8() { if command -v flock >/dev/null 2>&1; then exec 8>>"$ROOT/locks/$1" && flock -n 8; return; fi; mk_lock "$1"; }
lock_7() { if command -v flock >/dev/null 2>&1; then exec 7>>"$ROOT/locks/$1" && flock -n 7; return; fi; mk_lock "$1"; }"#;

const L_KILLTREE: &str = r#"kill_tree() {
  kt=$(ps -e -o pid= -o ppid= 2>/dev/null | awk -v root=$$ '{ par[$1] = $2 } END { for (p in par) { q = p; n = 0; while ((q in par) && q != root && n < 64) { q = par[q]; n++ } if (q == root && p != root) printf "%s ", p } }')
  [ -n "$kt" ] && kill -TERM $kt 2>/dev/null; return 0
}"#;

const L_RECORDS: &str = r#"rec_field() { sed -n "s/.*\"$2\":\"\\([^\"]*\\)\".*/\\1/p" "$1" 2>/dev/null | head -n 1; }
mark_interrupted() {
  sed -e 's/"status":"running"/"status":"interrupted"/' -e 's/"errorKind":null/"errorKind":"interrupted"/' -e "s/\"finishedAt\":null/\"finishedAt\":\"$(now_iso)\"/" "$1" > "$1.tmp" && chmod 0640 "$1.tmp" && mv -f "$1.tmp" "$1"
}
write_last_from() {
  wl_l="$ROOT/status/$2.last.json"; wl_s=; wl_f=; wl_r=; wl_o=
  if [ -f "$wl_l" ]; then wl_s=$(rec_field "$wl_l" lastSuccessAt); wl_f=$(rec_field "$wl_l" lastSuccessFile); wl_r=$(rec_field "$wl_l" lastRealStatus); wl_o=$(rec_field "$wl_l" runId); fi
  wl_i=$(rec_field "$1" runId); wl_t=$(rec_field "$1" status)
  [ -n "$wl_i" ] || return 0
  if [ "${3:-}" != force ] && [ -n "$wl_o" ] && [ "$wl_o" != "$wl_i" ] && [ "$(printf '%s\n%s\n' "$wl_o" "$wl_i" | sort | tail -n 1)" = "$wl_o" ]; then return 0; fi
  case "$wl_t" in success|partial) wl_s=$(rec_field "$1" finishedAt); wl_f=$(rec_field "$1" file) ;; esac
  [ "$wl_t" = skipped ] || wl_r=$wl_t
  printf '%s,"lastSuccessAt":%s,"lastSuccessFile":%s,"lastRealStatus":%s}\n' "$(sed 's/}[[:space:]]*$//' "$1")" "$(jv "$wl_s")" "$(jv "$wl_f")" "$(jv "$wl_r")" > "$wl_l.tmp" && chmod 0640 "$wl_l.tmp" && mv -f "$wl_l.tmp" "$wl_l"
}
prune_records() {
  ls -1 "$1" 2>/dev/null | grep -E '^[0-9]{8}T[0-9]{6}Z-[0-9a-f]{4}\.json$' | sort -r | {
    pr_n=0; pr_s=0
    while read -r pr_f; do
      if grep -q '"status":"skipped"' "$1/$pr_f" 2>/dev/null; then pr_s=$((pr_s + 1)); [ "$pr_s" -gt 20 ] && rm -f "$1/$pr_f"
      else pr_n=$((pr_n + 1)); [ "$pr_n" -gt 50 ] && rm -f "$1/$pr_f"; fi
    done
  }
  ls -1 "$1" 2>/dev/null | grep -E '^[0-9]{8}T[0-9]{6}Z-[0-9a-f]{4}\.log$' | sort -r | tail -n +31 | while read -r pr_f; do rm -f "$1/$pr_f"; done
  return 0
}"#;

const L_REFUSED: &str = r#"refused_path() {
  rp_p=$(printf '%s' "$1" | sed -e 's#//*#/#g' -e 's#\(.\)/$#\1#' -e 's#^/var/run$#/run#' -e 's#^/var/run/#/run/#')
  case "$rp_p" in /|/proc|/proc/*|/sys|/sys/*|/dev|/dev/*|/run|/run/*|/boot|/boot/*|/var/lib/docker|/var/lib/docker/*|/run/docker.sock|/run/docker.sock/*|/var/lib/rigs/backups|/var/lib/rigs/backups/*) return 0 ;; "$ROOT"|"$ROOT"/*|"${ROOTP:-$ROOT}"|"${ROOTP:-$ROOT}"/*) return 0 ;; */.local/share/rigs/backups|*/.local/share/rigs/backups/*) return 0 ;; esac
  return 1
}
risky_path() {
  refused_path "$1" && return 0
  case "$rp_p" in /etc|/etc/*|/root|/root/*) return 0 ;; esac
  return 1
}"#;

const L_SIZING: &str = r#"need_temp_kb() { echo $(( $1 + ($1 + 9) / 10 + 1048576 )); }
chunk_mib() { c=$(( ($1 + 9215999) / 9216000 )); [ "$c" -lt 16 ] && c=16; [ "$c" -gt 512 ] && c=512; echo "$c"; }
free_kb() { df -Pk "$1" 2>/dev/null | awk 'NR==2 { print $4 }'; }
mem_kb() { awk '/^MemAvailable:/ { print $2 }' /proc/meminfo 2>/dev/null; }"#;

const L_RCLONE_KIND: &str = r#"rclone_kind() {
  if grep -Eqi 'SignatureDoesNotMatch|InvalidAccessKeyId|InvalidToken|AuthorizationHeaderMalformed|ExpiredToken|InvalidClientTokenId|NoCredentialProviders|no valid credential' "$1"; then echo destination_auth
  elif grep -Eqi 'NoSuchBucket|bucket does not exist|bucket not found' "$1"; then echo bucket_missing
  elif grep -Eqi 'InvalidObjectState|restore is in progress|storage class' "$1"; then echo needs_thaw
  elif grep -Eqi 'AccessDenied|Access Denied|403' "$1"; then echo "${2:-destination_auth}"
  elif grep -Eqi 'no such host|connection refused|i/o timeout|dial tcp|network is unreachable|x509|certificate|TLS handshake|context deadline exceeded|timeout awaiting' "$1"; then echo endpoint_unreachable
  elif grep -Eqi 'object not found|not found|NoSuchKey|404' "$1"; then echo point_missing
  else echo other; fi
}"#;

const L_VER_GE: &str = r#"ver_ge() { [ "$(printf '%s\n%s\n' "$2" "$1" | sort -t. -k1,1n -k2,2n -k3,3n | head -n 1)" = "$2" ]; }"#;

const L_CRON: &str = r##"cron_read() {
  : > "$W/cur"; : > "$W/err"
  crontab -l > "$W/cur" 2> "$W/err" && return 0
  grep -qi 'no crontab' "$W/err" && { : > "$W/cur"; return 0; }
  return 1
}
CRON_CHANGED=0
cron_commit() {
  cmp -s "$W/cur" "$W/next" && return 0
  : > "$W/latest"; crontab -l > "$W/latest" 2>/dev/null || : > "$W/latest"
  cmp -s "$W/cur" "$W/latest" || return 2
  crontab "$W/next" 2>>"$W/err" || { crontab "$W/cur" >/dev/null 2>&1; return 3; }
  : > "$W/after"; crontab -l > "$W/after" 2>/dev/null || : > "$W/after"
  cmp -s "$W/next" "$W/after" || { crontab "$W/cur" >/dev/null 2>&1; return 3; }
  CRON_CHANGED=1; return 0
}
RLINE="@reboot /bin/sh '$ROOT/recover.sh' # rigs-job_recover"
cron_drop_job() { grep -v -- "# rigs-job_$1\$" "$W/cur" > "$W/next" || :; }
cron_recover_line() {
  if [ "$1" = 1 ]; then grep -Fqx -- "$RLINE" "$W/next" || printf '%s\n' "$RLINE" >> "$W/next"
  else grep -Fvx -- "$RLINE" "$W/next" > "$W/next2" || :; mv -f "$W/next2" "$W/next"; fi
}
other_jobs() { for oj_f in "$ROOT"/jobs/*/job.json; do [ -f "$oj_f" ] || continue; case "$oj_f" in "$ROOT/jobs/$1/job.json") continue ;; esac; return 0; done; return 1; }
cron_fail() { case "$1" in 2) echo "BK=$2 fail=crontab_conflict" ;; *) echo "BK=$2 fail=crontab_install" ;; esac; }"##;

const L_JFIELD: &str = r#"jfield() { sed -n "s/.*\"$2\":\"\\([^\"]*\\)\".*/\\1/p" "$1" 2>/dev/null | head -n 1; }"#;

const L_SETUP_ROOT: &str = r#"setup_root() {
  for sr_d in "" /jobs /runs /status /destinations /tmp /locks; do mkdir -p "$ROOT$sr_d" || return 1; done
  chmod 0700 "$ROOT/destinations" "$ROOT/tmp" "$ROOT/locks"
  READ=user
  if [ "$(id -u)" = 0 ]; then
    READ=root; sr_u=${SUDO_USER:-$(id -un)}
    case "$sr_u" in ''|root|*[!A-Za-z0-9._-]*) sr_u= ;; esac
    sr_g=; [ -n "$sr_u" ] && sr_g=$(id -gn "$sr_u" 2>/dev/null)
    if [ -n "$sr_u" ] && [ "$sr_g" = "$sr_u" ] && chgrp "$sr_g" "$ROOT" "$ROOT/jobs" "$ROOT/runs" "$ROOT/status" 2>/dev/null; then
      chmod 2750 "$ROOT" "$ROOT/jobs" "$ROOT/runs" "$ROOT/status"; READ=group
    elif [ -n "$sr_u" ] && command -v setfacl >/dev/null 2>&1 && setfacl -m "u:$sr_u:rx" -m "d:u:$sr_u:rx" "$ROOT" "$ROOT/jobs" "$ROOT/runs" "$ROOT/status" 2>/dev/null; then
      chmod 0750 "$ROOT" "$ROOT/jobs" "$ROOT/runs" "$ROOT/status"; READ=acl
    else chmod 0700 "$ROOT" "$ROOT/jobs" "$ROOT/runs" "$ROOT/status"; fi
  else chmod 0700 "$ROOT" "$ROOT/jobs" "$ROOT/runs" "$ROOT/status"; fi
  printf '%s\n' "$READ" > "$ROOT/.read.tmp" && chmod 0640 "$ROOT/.read.tmp" && mv -f "$ROOT/.read.tmp" "$ROOT/.read"
  case "$READ" in group) DM=2750 ;; acl) DM=0750 ;; *) DM=0700 ;; esac
  return 0
}"#;

const L_SERVER_FOLDER: &str = r#"server_folder() {
  sf_h=$(hostname -s 2>/dev/null) || sf_h=; [ -n "$sf_h" ] || sf_h=$(cat /etc/hostname 2>/dev/null)
  sf_h=$(printf '%s' "$sf_h" | tr -cd 'A-Za-z0-9._-' | cut -c1-40); [ -n "$sf_h" ] || sf_h=server
  sf_m=; SIDSRC=none
  for sf_f in /etc/machine-id /var/lib/dbus/machine-id "$ROOT/server-id"; do
    [ -r "$sf_f" ] || continue
    sf_m=$(tr -cd '0-9a-f' < "$sf_f" | cut -c1-8)
    if [ ${#sf_m} -eq 8 ]; then case "$sf_f" in /etc/machine-id) SIDSRC=machine-id ;; /var/lib/dbus/machine-id) SIDSRC=dbus ;; *) SIDSRC=server-id ;; esac; break; fi
    sf_m=
  done
  if [ -z "$sf_m" ] && [ "${1:-}" = make ]; then
    od -An -N16 -tx1 /dev/urandom 2>/dev/null | tr -d ' \n' > "$ROOT/server-id.tmp" && chmod 0640 "$ROOT/server-id.tmp" && mv -f "$ROOT/server-id.tmp" "$ROOT/server-id"
    sf_m=$(tr -cd '0-9a-f' < "$ROOT/server-id" 2>/dev/null | cut -c1-8); [ ${#sf_m} -eq 8 ] && SIDSRC=server-id || sf_m=
  fi
  SF=; [ -n "$sf_m" ] && SF="$sf_h-$sf_m"
  return 0
}"#;

const L_JOB_ALIVE: &str = r#"job_alive() {
  if [ -d /proc/self ]; then
    [ -d /proc/1 ] || { echo unknown; return; }
    [ -d "/proc/$2" ] || { echo no; return; }
    if [ -r "/proc/$2/cmdline" ] && ! tr '\000' ' ' < "/proc/$2/cmdline" | grep -qF "$1/run.sh"; then echo no; return; fi
    echo yes
  elif ps -p "$2" >/dev/null 2>&1; then echo yes
  else echo no
  fi
}"#;

const L_CRON_STATE: &str = r#"if ! command -v crontab >/dev/null 2>&1; then CS=missing
elif command -v pgrep >/dev/null 2>&1; then { pgrep -x cron || pgrep -x crond || pgrep -x dcron || pgrep -x cronie; } >/dev/null 2>&1 && CS=ok || CS=stopped
else ps -e -o comm= 2>/dev/null | grep -Eqx 'cron|crond|dcron' && CS=ok || CS=stopped; fi"#;

const L_TZ: &str = r#"tz="$(timedatectl show -p Timezone --value 2>/dev/null || true)"
[ -n "$tz" ] || tz="$(readlink /etc/localtime 2>/dev/null | sed -n 's|.*/zoneinfo/||p')"
[ -n "$tz" ] || tz="$(cat /etc/timezone 2>/dev/null || true)"
[ -n "$tz" ] || tz="${TZ:-}"
[ -n "$tz" ] || tz="$(date +%Z)""#;

const L_RCLONE_CHECK: &str = r#"A=$(uname -m 2>/dev/null); case "$A" in x86_64|amd64) A=amd64 ;; aarch64|arm64) A=arm64 ;; *) A=other ;; esac
if command -v rclone >/dev/null 2>&1; then P=1; V=$(rclone version 2>/dev/null | sed -n '1s/^rclone v\([0-9][0-9.]*\).*/\1/p'); else P=0; V=; fi
PKG=; for m in apt-get dnf yum apk pacman zypper; do command -v $m >/dev/null 2>&1 && { PKG=$m; break; }; done
PV=
case "$PKG" in
  apt-get) PV=$(apt-cache policy rclone 2>/dev/null | sed -n 's/^ *Candidate: *\([^ ]*\).*/\1/p' | head -n 1); [ "$PV" = "(none)" ] && PV= ;;
  dnf|yum) PV=$($PKG -C -q info rclone 2>/dev/null | sed -n 's/^Version *: *\([^ ]*\).*/\1/p' | head -n 1) ;;
  apk) PV=$(apk policy rclone 2>/dev/null | sed -n '2s/^ *\([0-9][^:]*\):.*/\1/p') ;;
esac
echo "BK=rclone present=$P version=${V:--} arch=$A pkg=${PKG:--} pkgVersion=${PV:--}""#;

fn join(parts: &[&str]) -> String {
    let mut s = parts.join("\n");
    s.push('\n');
    s
}

// ---- §3.7.1 read everything (read-only) ----

pub fn read_script() -> String {
    let body = r#"if [ "$(id -u)" = 0 ]; then ROOT=/var/lib/rigs/backups; else ROOT="${HOME:-/nonexistent}/.local/share/rigs/backups"; fi
printf 'BK=env uid=%s user=%s home=%s\n' "$(id -u)" "$(id -un 2>/dev/null | tr -d '\n' | base64 | tr -d '\n')" "$(printf '%s' "${HOME:-}" | base64 | tr -d '\n')"
if [ -d "$ROOT" ]; then
  printf 'BK=root path=%s readable=%s\n' "$(printf '%s' "$ROOT" | base64 | tr -d '\n')" "$( [ -r "$ROOT/jobs" ] && [ -x "$ROOT/jobs" ] && echo 1 || echo 0)"
  for rr_j in "$ROOT"/jobs/*/job.json; do
    [ -r "$rr_j" ] || continue
    rr_i=${rr_j%/job.json}; rr_i=${rr_i##*/}
    case "$rr_i" in *[!0-9a-f]*|'') continue ;; esac
    printf 'BK=job id=%s data=%s\n' "$rr_i" "$(base64 < "$rr_j" 2>/dev/null | tr -d '\n')"
    [ -r "$ROOT/status/$rr_i.last.json" ] && printf 'BK=last id=%s data=%s\n' "$rr_i" "$(base64 < "$ROOT/status/$rr_i.last.json" 2>/dev/null | tr -d '\n')"
    if [ -r "$ROOT/jobs/$rr_i/current" ]; then
      rr_c=$(cat "$ROOT/jobs/$rr_i/current" 2>/dev/null)
      rr_p=$(printf '%s' "$rr_c" | sed -n 's/.*pid=\([0-9][0-9]*\).*/\1/p'); rr_b=$(printf '%s' "$rr_c" | sed -n 's/.*boot=\([^ ]*\).*/\1/p')
      rr_a=0; [ -n "$rr_p" ] && [ "$rr_b" = "$BOOT" ] && { kill -0 "$rr_p" 2>/dev/null || [ -d "/proc/$rr_p" ]; } && rr_a=1
      printf 'BK=current id=%s alive=%s data=%s\n' "$rr_i" "$rr_a" "$(printf '%s' "$rr_c" | base64 | tr -d '\n')"
    fi
  done
  for rr_d in "$ROOT"/destinations/*.conf; do
    [ -r "$rr_d" ] || continue
    rr_i=${rr_d%.conf}; rr_i=${rr_i##*/}
    case "$rr_i" in *[!0-9a-f]*|'') continue ;; esac
    printf 'BK=conf id=%s\n' "$rr_i"
  done
fi
server_folder; printf 'BK=server folder=%s source=%s\n' "${SF:-none}" "$SIDSRC""#;
    let tail = r#"printf 'BK=tz data=%s\n' "$(printf '%s' "$tz" | base64 | tr -d '\n')"
printf 'BK=now epoch=%s\n' "$(date +%s)""#;
    let cron = r#"printf 'BK=crontab state=%s\n' "$CS"
[ "$CS" = missing ] || crontab -l 2>/dev/null | grep -E '# rigs-job_[A-Za-z0-9_-]+[[:space:]]*$' | while IFS= read -r l; do printf 'BK=cron data=%s\n' "$(printf '%s' "$l" | base64 | tr -d '\n')"; done"#;
    join(&[L_PATH, L_BOOT, L_SERVER_FOLDER, body, L_TZ, tail, L_CRON_STATE, cron, L_RCLONE_CHECK, "echo BK=end"])
}

// ---- job files (§3.7.3, §3.7.4) ----

/// Everything `run.sh` needs to know about a job.
pub struct RunVars {
    pub id: String,
    pub kind: String, // files | db
    pub spath: String,
    pub base: String,
    pub folder: String,
    pub dest_id: String,
    pub rdir: String,
    pub can_delete: bool,
    pub keep: u32,
    pub db_engine: String,
    pub db_name: String,
    pub db_host: String,
    pub db_port: String,
    pub db_user: String,
    pub man_head: String,
    pub app_version: String,
}

pub fn archive_pattern(prefix: &str, base: &str) -> String {
    let esc = |s: &str| s.replace('.', "\\.");
    format!("^{}{}-[0-9]{{8}}T[0-9]{{6}}Z-[0-9a-f]{{4}}\\.tar\\.gz$", esc(prefix), esc(base))
}

const L_BACKUP_FUNCS: &str = r#"say() { printf '%s\n' "$*" >> "$LOG"; [ "$TRIGGER" = manual ] && printf '%s\n' "$*"; return 0; }
warn() { case ",$WARN," in *",\"$1\","*) ;; *) WARN="${WARN:+$WARN,}\"$1\"" ;; esac; }
write_current() { printf 'runId=%s pid=%s startedAt=%s step=%s boot=%s\n' "$RUN" "$$" "$T0" "$STEP" "$BOOT" > "$J/current.tmp" && chmod 0640 "$J/current.tmp" && mv -f "$J/current.tmp" "$J/current"; }
step() { STEP=$1; say "==> STEP $1"; [ "$LOCKED" = 1 ] && write_current; return 0; }
write_rec() {
  wr_f=; wr_d=; [ "$1" = running ] || { wr_f=$(now_iso); wr_d=$(( $(date +%s) - T0 )); }
  printf '{"runId":"%s","jobId":"%s","trigger":"%s","status":"%s","step":"%s","errorKind":%s,"reason":%s,"exitCode":%s,"file":%s,"bytes":%s,"sha256":%s,"startedAt":"%s","finishedAt":%s,"durationSec":%s,"pid":%s,"bootId":"%s","pruned":%s,"pruneError":%s,"needBytes":%s,"freeBytes":%s,"warnings":[%s]}\n' \
    "$RUN" "$ID" "$TRIGGER" "$1" "$STEP" "$(jv "$EKIND")" "$(jv "$REASON")" "$(nv "$EXITC")" "$(jv "$FILE")" "$(nv "$BYTES")" "$(jv "$SHA")" "$STARTED" "$(jv "$wr_f")" "$(nv "$wr_d")" "$$" "$BOOT" \
    "$PRUNED" "$PRUNEERR" "$(nv "$NEEDB")" "$(nv "$FREEB")" "$WARN" > "$REC.tmp" && chmod 0640 "$REC.tmp" && mv -f "$REC.tmp" "$REC"
}
fail() { EKIND=$1; REASON=${2:-}; STATUS=failed; say "Failed: $1${2:+ ($2)}"; exit 1; }
waitbg() { "$@" & BG=$!; wait "$BG"; }
produce() {
  if [ -n "$EXCL" ]; then tar -czf - -C "$PARENT" --exclude="$EXCL" -- "$LEAF"; else tar -czf - -C "$PARENT" -- "$LEAF"; fi
}
stream_job() {
  mkfifo "$WT/f1" "$WT/f2" || exit 90
  sha256sum < "$WT/f1" > "$WT/sha" 2>>"$LOG" &
  wc -c < "$WT/f2" > "$WT/bytes" 2>>"$LOG" &
  sj_t=$( { { produce 2>>"$LOG"; echo $? >&3; } | { tee "$WT/f1" "$WT/f2"; echo $? > "$WT/tee.rc"; } | rclone rcat $UPFLAGS --config "$CONF" "dest:$RDIR/$FILEN" >>"$LOG" 2>&1; echo $? > "$WT/up.rc"; } 3>&1 )
  echo "$sj_t" > "$WT/tar.rc"
  wait
}
file_job() {
  fj_t=0; produce > "$1" 2>>"$LOG" || fj_t=$?
  echo "$fj_t" > "$WT/tar.rc"; echo 0 > "$WT/tee.rc"
  [ -f "$1" ] && chmod 0600 "$1"
  sha256sum < "$1" > "$WT/sha" 2>>"$LOG"; wc -c < "$1" > "$WT/bytes" 2>>"$LOG"
}
check_tar() {
  TRC=$(cat "$WT/tar.rc" 2>/dev/null); [ -n "$TRC" ] || TRC=99
  [ "$TRC" = 0 ] && return 0
  if [ "$KIND" = files ] && [ "$TRC" = 1 ]; then warn files_changed; say "Some files changed during the backup."; return 0; fi
  fail archive_failed "tar exit $TRC"
}
read_sums() {
  [ "$(cat "$WT/tee.rc" 2>/dev/null)" = 0 ] || fail archive_failed tee
  SHA=$(cut -c1-64 "$WT/sha" 2>/dev/null); BYTES=$(tr -dc '0-9' < "$WT/bytes" 2>/dev/null)
  case "$SHA" in *[!0-9a-f]*|'') fail archive_failed sha256 ;; esac
  [ ${#SHA} -eq 64 ] || fail archive_failed sha256
  [ -n "$BYTES" ] && [ "$BYTES" -gt 0 ] || { BYTES=; fail archive_failed empty; }
}
del_obj() { rclone deletefile --config "$CONF" "dest:$RDIR/$1" >>"$LOG" 2>&1; }
drop_partial() {
  [ "$CANDEL" = 1 ] || { say "The keys cannot delete files. The part $FILEN stays."; return 0; }
  rclone lsjson --stat --config "$CONF" "dest:$RDIR/$FILEN" >/dev/null 2>&1 || return 0
  rclone lsjson --stat --config "$CONF" "dest:$RDIR/$FILEN.json" >/dev/null 2>&1 && return 0
  rclone deletefile --config "$CONF" "dest:$RDIR/$FILEN" >>"$LOG" 2>&1 && say "Removed the part $FILEN." || say "Could not remove the part $FILEN."
}
list_dir() {
  TZ=UTC rclone lsjson --files-only --no-mimetype --config "$CONF" "dest:$RDIR" > "$WT/ls.json" 2>>"$LOG" || return 1
  sed -n 's/.*"Name":"\([^"]*\)".*"ModTime":"\([^"]*\)".*/\2 \1/p' "$WT/ls.json"
  return 0
}
prune_set() {
  list_dir > "$WT/all" || { PRUNEERR=true; warn prune_failed; return 0; }
  cut -d' ' -f2 "$WT/all" | grep -E "$PAT" > "$WT/arch"
  awk 'NR == FNR { a[$1] = 1; next } { n = $2; if (substr(n, length(n) - 4) == ".json") { b = substr(n, 1, length(n) - 5); if (b in a) print $1, b } }' "$WT/arch" "$WT/all" > "$WT/set"
  awk -v now="$(date +%s)" "$ISO_AWK"' { t = ep($1); if (t > now + 3600) print "F", $2; else print t, $2 }' "$WT/set" > "$WT/set2"
  grep -q '^F ' "$WT/set2" && { warn future_archives; say "Some backups have a time in the future. Rigs does not remove them."; }
  awk -v m="$FILEN" '$1 != "F" && $2 != m' "$WT/set2" | sort -rn | tail -n +"$KEEP" > "$WT/del"
  while read -r ps_t ps_a; do
    if del_obj "$ps_a" && del_obj "$ps_a.json"; then PRUNED=$((PRUNED + 1)); else PRUNEERR=true; fi
  done < "$WT/del"
  [ "$PRUNED" -gt 0 ] && say "Removed $PRUNED old backups (keep $KEEP)."
  [ "$PRUNEERR" = true ] && warn prune_failed
  return 0
}
dump_db() {
  DD=$WT/dump; mkdir -m 0700 "$DD" || fail permission_denied tmp
  DBPASS=; [ -r "$J/db.secret" ] && DBPASS=$(cat "$J/db.secret")
  case "$DBENGINE" in
    postgres)
      command -v pg_dump >/dev/null 2>&1 || fail dump_tool_missing pg_dump
      set --
      [ -n "$DBHOST" ] && set -- "$@" -h "$DBHOST"
      [ -n "$DBPORT" ] && set -- "$@" -p "$DBPORT"
      [ -n "$DBUSER" ] && set -- "$@" -U "$DBUSER"
      if [ -n "$DBPASS" ]; then PGPASSWORD=$DBPASS; export PGPASSWORD; fi
      say "Dumping the PostgreSQL database $DBNAME with pg_dump."
      waitbg pg_dump --no-password "$@" -f "$DD/$BASE.sql" -d "$DBNAME" || fail dump_failed pg_dump
      unset PGPASSWORD ;;
    mysql)
      DUMP=; for d in mysqldump mariadb-dump; do command -v "$d" >/dev/null 2>&1 && { DUMP=$d; break; }; done
      [ -n "$DUMP" ] || fail dump_tool_missing mysqldump
      set --
      [ -n "$DBHOST" ] && set -- "$@" -h "$DBHOST"
      [ -n "$DBPORT" ] && set -- "$@" -P "$DBPORT"
      [ -n "$DBUSER" ] && set -- "$@" -u "$DBUSER"
      if [ -n "$DBPASS" ]; then MYSQL_PWD=$DBPASS; export MYSQL_PWD; fi
      say "Dumping the MySQL database $DBNAME with $DUMP."
      waitbg "$DUMP" "$@" --single-transaction --quick --routines --triggers "--result-file=$DD/$BASE.sql" "$DBNAME" || fail dump_failed "$DUMP"
      unset MYSQL_PWD ;;
    sqlite)
      [ -r "$SPATH" ] || fail source_missing
      if command -v sqlite3 >/dev/null 2>&1; then
        say "Copying the SQLite database with sqlite3 .backup."
        waitbg sqlite3 "$SPATH" ".backup '$DD/$BASE.sqlite'" || fail dump_failed sqlite3
      else
        cp -p -- "$SPATH" "$DD/$BASE.sqlite" || fail dump_failed copy
        warn copied_live; say "sqlite3 is not on the server, so Rigs copied the file as it is. A write during the copy can leave it inconsistent."
      fi ;;
    *) fail other engine ;;
  esac
  DBPASS=
  for df_f in "$DD"/*; do [ -s "$df_f" ] || fail dump_failed empty; chmod 0600 "$df_f"; done
  say "The dump has $(du -sk "$DD" 2>/dev/null | awk '{ print $1 }') KiB."
}
finish() {
  trap '' HUP INT TERM; trap - EXIT
  if [ -z "$STATUS" ]; then
    if [ "$LOCKED" = 1 ] && [ -f "$J/cancel" ]; then STATUS=cancelled; EKIND=cancelled
    elif [ $(( $(date +%s) - T0 )) -ge 43140 ]; then STATUS=failed; EKIND=timeout
    else STATUS=interrupted; EKIND=interrupted; fi
    say "The run stopped before the end: $STATUS."
  fi
  kill_tree
  unset PGPASSWORD MYSQL_PWD
  [ -n "$TMPF" ] && rm -f -- "$TMPF"
  if [ "$MANDONE" != 1 ] && [ "$UPLOADING" = 1 ]; then drop_partial; fi
  [ -n "$WT" ] && rm -rf -- "$WT"
  case "$STATUS" in success|partial) EXITC=0 ;; skipped) EXITC=75 ;; cancelled) EXITC=130 ;; interrupted) EXITC=143 ;; *) if [ "$EKIND" = timeout ]; then EXITC=124; else EXITC=1; fi ;; esac
  write_rec "$STATUS"; [ "$STATUS" = skipped ] || write_last_from "$REC" "$ID" force; prune_records "$RUNS"
  if [ "$LOCKED" = 1 ]; then rm -f "$J/current" "$J/cancel"; free_locks; fi
  say "BKRESULT rc=$EXITC status=$STATUS step=$STEP kind=${EKIND:--}"
  [ "$STATUS" = skipped ] && rm -f "$LOG"
  exit "$EXITC"
}"#;

const L_BACKUP_MAIN: &str = r#"RUN=$(date -u +%Y%m%dT%H%M%SZ)-$(od -An -N2 -tx1 /dev/urandom 2>/dev/null | tr -d ' \n')
case "$RUN" in [0-9]*Z-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]) ;; *) RUN=$(date -u +%Y%m%dT%H%M%SZ)-0000 ;; esac
RUNS=$ROOT/runs/$ID; FILEN=$PREFIX$BASE-$RUN.tar.gz
mkd "$ROOT/runs" "$DM"; mkd "$RUNS" "$DM"; mkd "$ROOT/status" "$DM"; mkd "$ROOT/tmp" 0700; mkd "$ROOT/locks" 0700
ROOTP=$(cd "$ROOT" 2>/dev/null && pwd -P) || ROOTP=$ROOT
REC=$RUNS/$RUN.json; LOG=$RUNS/$RUN.log
: > "$LOG" && chmod 0640 "$LOG" || { echo "BKRESULT rc=1 status=failed step=lock kind=permission_denied"; exit 1; }
[ "$TRIGGER" = cron ] && exec >/dev/null
exec 2>>"$LOG"
T0=$(date +%s); STARTED=$(now_iso)
STATUS=; STEP=lock; EKIND=; REASON=; EXITC=; FILE=; BYTES=; SHA=; PRUNED=0; PRUNEERR=false; NEEDB=; FREEB=; WARN=
LOCKED=0; UPLOADING=0; MANDONE=0; TMPF=; WT=; EXCL=; REAL=; CONF=; CH=; PARENT=; LEAF=
trap finish EXIT
trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
step lock
if ! lock_8 "bk-$ID"; then STATUS=skipped; EKIND=busy; REASON=job; say "A backup of $BASE runs now."; exit 75; fi
LOCKED=1
WT=$ROOT/tmp/w-$RUN; mkdir -m 0700 "$WT" || fail permission_denied tmp
rm -f "$J/cancel"
write_rec running; write_current
step recover
for rf in "$RUNS"/*.json; do
  [ -f "$rf" ] && [ "$rf" != "$REC" ] && grep -q '"status":"running"' "$rf" && { mark_interrupted "$rf"; say "A run that did not end is now marked interrupted: ${rf##*/}"; }
done
step precheck
command -v rclone >/dev/null 2>&1 || fail rclone_missing
RV=$(rclone version 2>/dev/null | sed -n '1s/^rclone v\([0-9][0-9.]*\).*/\1/p')
[ -n "$RV" ] && ver_ge "$RV" "$MINRC" || fail rclone_missing old_version
CONF=$ROOT/destinations/$DESTID.conf
[ -r "$CONF" ] || fail other config_missing
if [ "$KIND" = files ]; then
  [ -e "$SPATH" ] || fail source_missing
  [ -r "$SPATH" ] || fail permission_denied
  REAL=$(cd "$SPATH" 2>/dev/null && pwd -P) || REAL=$(readlink -f "$SPATH" 2>/dev/null) || REAL=$SPATH
  refused_path "$REAL" && fail other refused_path
  [ -d "$REAL" ] || fail source_missing not_a_folder
  case "$ROOTP/" in "$REAL"/*) EXCL=${ROOTP#"$REAL"/} ;; esac
  PARENT=$(dirname -- "$REAL"); LEAF=$(basename -- "$REAL"); [ -n "$EXCL" ] && EXCL="$LEAF/$EXCL"
else
  step dump
  dump_db
  PARENT=$WT; LEAF=dump; REAL=$WT/dump
fi
SIZEK=$(du -sk -- "$REAL" 2>/dev/null | awk '{ print $1 }')
case "$SIZEK" in ''|*[!0-9]*) SIZEK=0 ;; esac
say "Source: $REAL ($SIZEK KiB)."
NEEDK=$(need_temp_kb "$SIZEK"); FREEK=; MODE=stream
CH=$(chunk_mib "$SIZEK"); MEMK=$(mem_kb)
if [ -n "$MEMK" ] && [ "$MEMK" -lt $(( CH * 3072 )) ]; then MODE=temp; FREEK=$(free_kb "$ROOT/tmp"); say "RAM is low for streaming. Rigs uses a temp file."; fi
if [ "$MODE" != stream ] && [ -n "$FREEK" ] && [ "$FREEK" -lt "$NEEDK" ]; then NEEDB=$((NEEDK * 1024)); FREEB=$((FREEK * 1024)); fail disk_full "need $NEEDK KiB, free $FREEK KiB"; fi
UPFLAGS="--s3-chunk-size ${CH}M --s3-upload-concurrency 2${BWLIMIT:+ --bwlimit $BWLIMIT}"
step archive
if [ "$MODE" = stream ]; then
  UPLOADING=1
  say "Archiving and uploading to $RDIR/$FILEN."
  waitbg stream_job
  check_tar; read_sums
  UPRC=$(cat "$WT/up.rc" 2>/dev/null)
  [ "$UPRC" = 0 ] || { STEP=upload; fail upload_failed "rclone exit ${UPRC:-none}"; }
else
  TGT=$ROOT/tmp/$RUN.tar.gz; TMPF=$TGT
  waitbg file_job "$TGT"
  check_tar; read_sums
  step verify
  waitbg gzip -t "$TGT" 2>>"$LOG" || fail archive_failed gzip
  step upload; UPLOADING=1
  waitbg rclone copyto $UPFLAGS --config "$CONF" "$TGT" "dest:$RDIR/$FILEN" >>"$LOG" 2>&1 || fail upload_failed
  rm -f -- "$TGT"; TMPF=
fi
say "Sent $BYTES bytes (sha256 $SHA)."
step verify
RS=$(rclone lsjson --stat --config "$CONF" "dest:$RDIR/$FILEN" 2>>"$LOG" | sed -n 's/.*"Size": *\([0-9][0-9]*\).*/\1/p' | head -n 1)
[ "$RS" = "$BYTES" ] || { say "The remote file has ${RS:-no} bytes. Rigs sent $BYTES."; fail verify_failed; }
step manifest
MAN="$MAN_HEAD\"runId\":\"$RUN\",\"bytes\":$BYTES,\"sha256\":\"$SHA\",\"createdAt\":\"$(now_iso)\",\"appVersion\":\"$APPV\"}"
printf '%s\n' "$MAN" | rclone rcat --config "$CONF" "dest:$RDIR/$FILEN.json" >>"$LOG" 2>&1 || fail upload_failed manifest
MANDONE=1; FILE=$FILEN
if [ "$CANDEL" != 1 ]; then warn cannot_delete; say "Old backups stay: these keys cannot delete files."
else step prune; prune_set; fi
step done
STATUS=success
case ",$WARN," in *'"prune_failed"'*) STATUS=partial ;; esac
exit 0"#;

pub fn run_sh(v: &RunVars) -> String {
    let vars = format!(
        "ID={}\nKIND={}; SPATH={}\nBASE={}; PREFIX=''; FOLDER={}\nDESTID={}; RDIR={}; CANDEL={}; BWLIMIT=''\nKEEP={}; PAT={}\nDBENGINE={}; DBNAME={}; DBHOST={}; DBPORT={}; DBUSER={}\nMINRC={}; APPV={}\nMAN_HEAD={}",
        q(&v.id),
        q(&v.kind),
        q(&v.spath),
        q(&v.base),
        q(&v.folder),
        q(&v.dest_id),
        q(&v.rdir),
        if v.can_delete { 1 } else { 0 },
        v.keep.max(1),
        q(&archive_pattern("", &v.base)),
        q(&v.db_engine),
        q(&v.db_name),
        q(&v.db_host),
        q(&v.db_port),
        q(&v.db_user),
        q(RCLONE_MIN),
        q(&v.app_version),
        q(&v.man_head),
    );
    let head = format!(
        "#!/bin/sh\n# Rigs backup job {}. Rigs writes this file again at each save. Do not edit it.\n{L_PATH}\n{}",
        v.id,
        r#"[ "${BK_INNER:-}" = 1 ] || { if command -v timeout >/dev/null 2>&1; then BK_INNER=1; export BK_INNER; exec timeout -s TERM 43200 /bin/sh "$0" "$@"; fi; }
umask 077
case "$0" in /*/jobs/*/run.sh) ;; *) echo "BKRESULT rc=2 status=failed step=lock kind=other"; exit 2 ;; esac
J=${0%/run.sh}; ROOT=${J%/jobs/*}
TRIGGER=${1:-cron}; case "$TRIGGER" in cron|manual) ;; *) TRIGGER=manual ;; esac"#
    );
    join(&[&head, &vars, L_BOOT, L_JSONVAL, L_ISO, L_MKD, L_LOCKS, L_KILLTREE, L_RECORDS, L_REFUSED, L_SIZING, L_VER_GE, L_BACKUP_FUNCS, L_BACKUP_MAIN])
}

pub fn recover_sh() -> String {
    let head = format!("#!/bin/sh\n# Rigs backup recovery at boot (made by Rigs).\n{L_PATH}\numask 077\n{}", r#"case "$0" in /*/recover.sh) ROOT=${0%/recover.sh} ;; *) exit 2 ;; esac"#);
    let body = r#"RLOG="$ROOT/recover.log"
[ -f "$RLOG" ] && tail -n 200 "$RLOG" > "$RLOG.tmp" 2>/dev/null && mv -f "$RLOG.tmp" "$RLOG"
: >> "$RLOG" && chmod 0640 "$RLOG"
say() { printf '%s %s\n' "$(now_iso)" "$*" >> "$RLOG"; return 0; }"#;
    let main = r#"say "Recovery starts (boot $BOOT)."
mkdir -p "$ROOT/locks" "$ROOT/status" 2>/dev/null
for jd in "$ROOT"/jobs/*/; do
  id=${jd%/}; id=${id##*/}
  case "$id" in *[!0-9a-f]*|"") continue ;; esac
  lock_8 "bk-$id" || { say "Job $id: a run holds the lock. Skipped."; continue; }
  for rf in "$ROOT/runs/$id"/*.json; do [ -f "$rf" ] && grep -q '"status":"running"' "$rf" && { mark_interrupted "$rf"; write_last_from "$rf" "$id"; say "Job $id: the run ${rf##*/} did not end. It is now interrupted."; }; done
  rm -f "$ROOT/jobs/$id/current" "$ROOT/jobs/$id/cancel"
  free_locks; exec 8>&-
done
say "Recovery ends."
exit 0"#;
    join(&[&head, L_BOOT, L_JSONVAL, body, L_ISO, L_LOCKS, L_RECORDS, main])
}

// ---- §3.7.2 save ----

fn put_file(dest: &str, content: &str) -> String {
    let enc = b64(content);
    let chunks: Vec<String> = enc.as_bytes().chunks(76).map(|c| format!("'{}'", String::from_utf8_lossy(c))).collect();
    let mut s = format!(": > {dest}.b64\n");
    for group in chunks.chunks(64) {
        s.push_str(&format!("printf '%s\\n' {} >> {dest}.b64\n", group.join(" ")));
    }
    s.push_str(&format!(
        "base64 -d < {dest}.b64 > {dest}.tmp 2>/dev/null && chmod 0640 {dest}.tmp && mv -f {dest}.tmp {dest} || {{ rm -f {dest}.tmp {dest}.b64; undo; echo \"BK=save fail=write\"; exit 0; }}\nrm -f {dest}.b64\n"
    ));
    s
}

pub struct SaveArgs<'a> {
    pub id: &'a str,
    pub rev: &'a str,
    pub base_rev: &'a str,
    pub cron: &'a str,
    pub enabled: bool,
    pub dest_id: &'a str,
    /// The server folder of an existing job, or "" to compute it on the server.
    pub server_folder: &'a str,
    pub with_conf: bool,
    /// 0 keep, 1 write S2, 2 remove.
    pub db_secret: u8,
    pub job_json: &'a str,
    pub run_sh: &'a str,
}

pub fn save_script(a: &SaveArgs) -> String {
    let vars = format!(
        "ID={}; REV={}; BASEREV={}; CRON={}; ENABLED={}; WITHCONF={}; WITHDB={}; DESTID={}; SF_IN={}; JD=\"$ROOT/jobs/$ID\"; NEWCONF=0; NEWDB=0; NEWJOB=0",
        q(a.id),
        q(a.rev),
        q(a.base_rev),
        q(a.cron),
        if a.enabled { 1 } else { 0 },
        if a.with_conf { 1 } else { 0 },
        a.db_secret,
        q(a.dest_id),
        q(a.server_folder)
    );
    let pre = r#"if [ "$WITHCONF" = 1 ]; then [ -n "${S1+x}" ] || { echo "BK=save fail=secret"; exit 0; }; fi
if [ "$WITHDB" = 1 ]; then [ -n "${S2+x}" ] || { echo "BK=save fail=secret"; exit 0; }; fi
setup_root || { echo "BK=save fail=mkdir"; exit 0; }
server_folder make
if [ -f "$JD/job.json" ]; then CUR=$(jfield "$JD/job.json" rev); [ "$CUR" = "$BASEREV" ] || { echo "BK=save fail=rev rev=${CUR:-none}"; exit 0; }
elif [ -n "$BASEREV" ]; then echo "BK=save fail=gone"; exit 0; else NEWJOB=1; fi
[ "$NEWJOB" = 1 ] && [ "$WITHCONF" != 1 ] && { echo "BK=save fail=secret"; exit 0; }
[ -d "$JD" ] || { mkdir -p "$JD" && chmod "$DM" "$JD"; } || { echo "BK=save fail=mkdir"; exit 0; }
for f in job.json run.sh; do [ -f "$JD/$f" ] && cp -p "$JD/$f" "$W/old.$f"; done
[ -f "$JD/db.secret" ] && cp -p "$JD/db.secret" "$W/old.db"
CONF="$ROOT/destinations/$DESTID.conf"
undo() {
  for f in job.json run.sh; do if [ -f "$W/old.$f" ]; then mv -f "$W/old.$f" "$JD/$f"; else rm -f "$JD/$f"; fi; done
  if [ "$NEWCONF" = 1 ]; then if [ -f "$W/old.conf" ]; then mv -f "$W/old.conf" "$CONF"; else rm -f "$CONF"; fi; fi
  if [ "$NEWDB" = 1 ]; then if [ -f "$W/old.db" ]; then mv -f "$W/old.db" "$JD/db.secret"; else rm -f "$JD/db.secret"; fi; fi
  [ "$NEWJOB" = 1 ] && rm -rf "$JD"
  return 0
}
if [ -n "$SF_IN" ]; then SF=$SF_IN; else [ -n "$SF" ] || { undo; echo "BK=save fail=server_id"; exit 0; }; fi"#;
    let post = format!(
        r#"for f in job.json run.sh; do sed "s/{SF_PLACEHOLDER}/$SF/g" "$JD/$f" > "$W/sf.tmp" && chmod 0640 "$W/sf.tmp" && mv -f "$W/sf.tmp" "$JD/$f" || {{ undo; echo "BK=save fail=write"; exit 0; }}; done
chmod 0750 "$JD/run.sh" 2>/dev/null"#
    );
    let secrets = r#"if [ "$WITHCONF" = 1 ]; then
  [ -f "$CONF" ] && cp -p "$CONF" "$W/old.conf"
  printf '%s' "$S1" | base64 -d > "$W/conf" 2>/dev/null || { undo; echo "BK=save fail=config"; exit 0; }
  S1=
  case "$(head -n 1 "$W/conf")" in '# rigs-rev:'*) ;; *) undo; echo "BK=save fail=config"; exit 0 ;; esac
  chmod 0600 "$W/conf" && mv -f "$W/conf" "$CONF" || { undo; echo "BK=save fail=config"; exit 0; }
  NEWCONF=1
fi
if [ "$WITHDB" = 1 ]; then
  printf '%s' "$S2" | base64 -d > "$W/db" 2>/dev/null || { undo; echo "BK=save fail=config"; exit 0; }
  S2=
  chmod 0600 "$W/db" && mv -f "$W/db" "$JD/db.secret" || { undo; echo "BK=save fail=config"; exit 0; }
  NEWDB=1
elif [ "$WITHDB" = 2 ]; then rm -f "$JD/db.secret"; fi
LINE="$CRON /bin/sh '$ROOT/jobs/$ID/run.sh' cron # rigs-job_$ID"
cron_apply() {
  if ! command -v crontab >/dev/null 2>&1; then CRONST=missing; return 0; fi
  cron_read || { undo; echo "BK=save fail=crontab_read"; exit 0; }
  cron_drop_job "$ID"
  if [ "$ENABLED" = 1 ]; then printf '%s\n' "$LINE" >> "$W/next"; fi
  if other_jobs "$ID" || [ -f "$ROOT/jobs/$ID/job.json" ]; then cron_recover_line 1; else cron_recover_line 0; fi
  cron_commit; cc_r=$?
  [ "$cc_r" = 0 ] || { undo; cron_fail "$cc_r" save; exit 0; }
  if [ "$CRON_CHANGED" = 1 ]; then CRONST=$1; else CRONST=unchanged; fi
}
if [ "$ENABLED" = 1 ]; then cron_apply installed; else cron_apply removed; fi
echo "BK=save ok=1 rev=$REV serverFolder=${SF:-none} cron=$CRONST read=$READ""#;
    let opening = r#"umask 077"#;
    let wdir = r#"case "$ROOT" in *"'"*|*%*) echo "BK=save fail=root"; exit 0 ;; esac
W=$(mktemp -d 2>/dev/null) || { echo "BK=save fail=tmp"; exit 0; }
trap 'rm -rf "$W"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM"#;
    join(&[
        L_PATH,
        opening,
        L_ROOT,
        wdir,
        L_JFIELD,
        L_CRON,
        L_SETUP_ROOT,
        L_SERVER_FOLDER,
        &vars,
        pre,
        &put_file("\"$JD/job.json\"", a.job_json),
        &put_file("\"$JD/run.sh\"", a.run_sh),
        &post,
        &put_file("\"$ROOT/recover.sh\"", &recover_sh()),
        secrets,
    ])
}

// ---- §3.7.5 detached job runner ----

pub fn launch_script(lock: &str, kind: &str, body: &str) -> String {
    let head = format!(
        "set -u\numask 022\n[ -n \"${{HOME:-}}\" ] || {{ echo \"JOB=error reason=home\"; exit 0; }}\nROOT=\"$HOME\"/'.cache/rigs'\nJOBS=\"$HOME\"/'.cache/rigs/jobs'\nLOCKS=\"$HOME\"/'.cache/rigs/locks'\nLOCK=\"$LOCKS/{lock}\"\nKIND={}",
        q(kind)
    );
    let mid = r#"user=${SUDO_USER:-$(id -un)}
case "$user" in ''|*[[:cntrl:]]*) echo "JOB=error reason=user"; exit 0 ;; esac
group=$(id -gn "$user" 2>/dev/null) || group=
mkdir -p "$JOBS" "$LOCKS" || { echo "JOB=error reason=mkdir"; exit 0; }
chmod 0700 "$ROOT" "$JOBS" "$LOCKS" 2>/dev/null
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
"#;
    let runner = r#"cat > "$J/run.sh" <<'RIGS_JOB_BODY_END'
J=$1; LOCK=$2; ID=$3
trap 'stopped=1' TERM INT HUP
sh "$J/job.sh" "$J" >> "$J/job.log" 2>&1 < /dev/null
rc=$?
printf 'DONE=%s\n' "$rc" > "$J/done.tmp" && mv -f "$J/done.tmp" "$J/done"
grep -qx "jobId=$ID" "$LOCK" 2>/dev/null && rm -f "$LOCK"
exit 0
RIGS_JOB_BODY_END
: > "$J/job.log"
read=plain
if command -v setsid >/dev/null 2>&1; then
  setsid sh "$J/run.sh" "$J" "$LOCK" "$id" < /dev/null > /dev/null 2>&1 &
else
  nohup sh "$J/run.sh" "$J" "$LOCK" "$id" < /dev/null > /dev/null 2>&1 &
fi
echo $! > "$J/pid"
printf 'JOB=started jobId=%s read=%s\n' "$id" "$read""#;
    let body = body.trim_end();
    join(&[&head, L_JOB_ALIVE, mid, "cat > \"$J/job.sh\" <<'RIGS_JOB_BODY_END'", body, "RIGS_JOB_BODY_END", runner])
}

pub fn run_now_body(id: &str) -> String {
    join(&[
        L_PATH,
        L_ROOT,
        &format!("[ -f \"$ROOT/jobs/{id}/run.sh\" ] || {{ echo \"BKRESULT rc=2 status=failed step=lock kind=other\"; exit 2; }}\nexec /bin/sh \"$ROOT/jobs/{id}/run.sh\" manual"),
    ])
}

/// §3.7.6. `remote` is a 32-hex job-runner id; `offset` counts bytes already read.
pub fn follow_script(remote: &str, offset: u64) -> String {
    let head = "JOBS=\"$HOME\"/'.cache/rigs/jobs'";
    let body = format!(
        r#"J="$JOBS/{remote}"
[ -d "$J" ] || {{ echo "FOLLOW=gone"; exit 0; }}
[ -r "$J/job.log" ] || {{ echo "FOLLOW=denied"; exit 0; }}
echo "FOLLOW=ok"
if [ -f "$J/done" ]; then cat "$J/done"
else pid=$(cat "$J/pid" 2>/dev/null); [ -n "$pid" ] && printf 'ALIVE=%s\n' "$(job_alive "$J" "$pid")"
fi
printf 'chunk='
tail -c +{} "$J/job.log" | head -c 65536 | base64 | tr -d '\n'
echo"#,
        offset + 1
    );
    join(&[head, L_JOB_ALIVE, &body])
}

/// §3.7.7.
pub fn cancel_backup_script(id: &str) -> String {
    let body = format!(
        r#"J="$ROOT/jobs/{id}"
[ -d "$J" ] || {{ echo "BK=cancel state=gone"; exit 0; }}
[ -f "$J/current" ] || {{ echo "BK=cancel state=done"; exit 0; }}
c=$(cat "$J/current" 2>/dev/null)
pid=$(printf '%s' "$c" | sed -n 's/.*pid=\([0-9][0-9]*\).*/\1/p'); st=$(printf '%s' "$c" | sed -n 's/.*step=\([a-z]*\).*/\1/p'); bt=$(printf '%s' "$c" | sed -n 's/.*boot=\([^ ]*\).*/\1/p')
if [ -z "$pid" ] || [ "$bt" != "$BOOT" ] || ! kill -0 "$pid" 2>/dev/null; then echo "BK=cancel state=done"; exit 0; fi
case "$st" in manifest|prune|done) echo "BK=cancel state=refused"; exit 0 ;; esac
: > "$J/cancel"
kill -TERM "$pid" 2>/dev/null || {{ rm -f "$J/cancel"; echo "BK=cancel state=done"; exit 0; }}
i=0; while [ $i -lt 15 ] && [ -f "$J/current" ]; do sleep 0.2 2>/dev/null || sleep 1; i=$((i + 1)); done
echo "BK=cancel state=sent""#
    );
    join(&[L_PATH, L_ROOT, L_BOOT, &body])
}

/// §3.7.13: stops a detached restore by its process group.
pub fn cancel_runner_script(remote: &str, lock: &str) -> String {
    let body = format!(
        r#"J="$JOBS/{remote}"
[ -d "$J" ] || {{ echo "CANCEL=gone"; exit 0; }}
[ -f "$J/done" ] && {{ echo "CANCEL=done"; exit 0; }}
pid=$(cat "$J/pid" 2>/dev/null)
case "$pid" in ''|*[!0-9]*) echo "CANCEL=gone"; exit 0 ;; esac
kill -s TERM -- "-$pid" 2>/dev/null || {{ pkill -TERM -P "$pid" 2>/dev/null; kill -s TERM "$pid" 2>/dev/null; }}
i=0
while [ $i -lt 20 ] && [ ! -f "$J/done" ] && [ "$(job_alive "$J" "$pid")" = yes ]; do sleep 0.1 2>/dev/null || sleep 1; i=$((i + 1)); done
if [ ! -f "$J/done" ] && [ "$(job_alive "$J" "$pid")" = no ]; then
  printf 'DONE=143\n' > "$J/done.tmp" && mv -f "$J/done.tmp" "$J/done"
  grep -qx "jobId={remote}" "$LOCKS/{lock}" 2>/dev/null && rm -f "$LOCKS/{lock}"
fi
echo "CANCEL=sent""#
    );
    join(&["JOBS=\"$HOME\"/'.cache/rigs/jobs'", "LOCKS=\"$HOME\"/'.cache/rigs/locks'", L_JOB_ALIVE, &body])
}

// ---- §3.7.8 runs + log ----

pub fn runs_script(id: &str) -> String {
    let body = format!(
        r#"if [ -d "$ROOT/runs/{id}" ]; then
  ls -1 "$ROOT/runs/{id}" 2>/dev/null | grep -E '^[0-9]{{8}}T[0-9]{{6}}Z-[0-9a-f]{{4}}\.json$' | sort -r | head -n 20 | while read -r f; do printf 'BK=run data=%s\n' "$(base64 < "$ROOT/runs/{id}/$f" 2>/dev/null | tr -d '\n')"; done
fi
echo BK=end"#
    );
    join(&[L_PATH, L_ROOT, &body])
}

pub fn log_script(id: &str, run: &str) -> String {
    let body = format!(
        r#"F="$ROOT/runs/{id}/{run}.log"
if [ -r "$F" ]; then printf 'BK=log found=1 data=%s\n' "$(tail -n 200 "$F" | base64 | tr -d '\n')"; else echo "BK=log found=0 data="; fi"#
    );
    join(&[L_PATH, L_ROOT, &body])
}

// ---- §3.7.9 restore points ----

pub fn points_script(job_id: &str, dest_id: &str, rdir: &str) -> String {
    let head = r#"umask 077"#;
    let w = r#"W=$(mktemp -d 2>/dev/null) || { echo "BK=points ok=0 kind=other"; exit 0; }
chmod 0700 "$W"; trap 'rm -rf "$W"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
emit() { while read -r n s t; do printf 'BK=%s where=%s name=%s size=%s time=%s\n' "$1" "$2" "$(printf '%s' "$n" | base64 | tr -d '\n')" "$s" "$t"; done; }"#;
    let body = format!(
        r#"CONF="$ROOT/destinations/{dest_id}.conf"; [ -r "$CONF" ] || {{ echo "BK=points ok=0 kind=config_missing"; exit 0; }}
command -v rclone >/dev/null 2>&1 || {{ echo "BK=points ok=0 kind=rclone_missing"; exit 0; }}
D={}
if TZ=UTC rclone lsjson --files-only --no-mimetype --contimeout 5s --timeout 15s --retries 1 --low-level-retries 1 --config "$CONF" "dest:$D" > "$W/ls" 2> "$W/err"; then sed -n 's/.*"Name":"\([^"]*\)".*"Size":\([0-9-]*\).*"ModTime":"\([^"]*\)".*/\1 \2 \3/p' "$W/ls" | emit obj s3
elif ! grep -qi 'directory not found' "$W/err"; then echo "BK=points ok=0 kind=$(rclone_kind "$W/err")"; exit 0; fi
RUNNING=-
c=$(cat "$ROOT/jobs/{job_id}/current" 2>/dev/null); p=$(printf '%s' "$c" | sed -n 's/.*pid=\([0-9][0-9]*\).*/\1/p'); b=$(printf '%s' "$c" | sed -n 's/.*boot=\([^ ]*\).*/\1/p'); r=$(printf '%s' "$c" | sed -n 's/^runId=\([^ ]*\).*/\1/p')
[ -n "$p" ] && [ "$b" = "$BOOT" ] && kill -0 "$p" 2>/dev/null && [ -n "$r" ] && RUNNING=$r
echo "BK=points ok=1 running=$RUNNING now=$(date +%s)""#,
        q(rdir)
    );
    join(&[L_PATH, head, L_ROOT, L_BOOT, w, L_RCLONE_KIND, &body])
}

// ---- §3.7.11 restore precheck ----

pub fn precheck_script(dest_id: &str, rdir: &str, file: &str, target: &str, mode: &str) -> String {
    let w = r#"umask 077"#;
    let w2 = r#"W=$(mktemp -d 2>/dev/null) || { echo "BK=precheck ok=0 reason=other"; exit 0; }
chmod 0700 "$W"; trap 'rm -rf "$W"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM"#;
    let vars = format!("TARGET={}; FILE={}; RDIR={}; MODE={}\nCONF=\"$ROOT/destinations/{dest_id}.conf\"", q(target), q(file), q(rdir), q(mode));
    let body = r#"[ -r "$CONF" ] || { echo "BK=precheck ok=0 reason=config_missing"; exit 0; }
command -v rclone >/dev/null 2>&1 || { echo "BK=precheck ok=0 reason=rclone_missing"; exit 0; }
SIZE=0
rclone cat --config "$CONF" "dest:$RDIR/$FILE.json" > "$W/m" 2> "$W/err" || { k=$(rclone_kind "$W/err" destination_auth); [ "$k" = point_missing ] && k=manifest_missing; echo "BK=precheck ok=0 reason=$k"; exit 0; }
SIZE=$(rclone lsjson --stat --config "$CONF" "dest:$RDIR/$FILE" 2> "$W/err" | sed -n 's/.*"Size": *\([0-9][0-9]*\).*/\1/p'); [ -n "$SIZE" ] || { echo "BK=precheck ok=0 reason=point_missing"; exit 0; }
printf 'BK=manifest data=%s\n' "$(base64 < "$W/m" | tr -d '\n')"
EX=0; [ -e "$TARGET" ] && EX=1
case "$MODE" in sourceFolder) risky_path "$TARGET" && { echo "BK=precheck ok=0 reason=refused_path"; exit 0; } ;; *) refused_path "$TARGET" && { echo "BK=precheck ok=0 reason=refused_path"; exit 0; } ;; esac
FREE=$(free_kb "$ROOT"); [ -n "$FREE" ] || FREE=$(free_kb "${HOME:-/}"); [ -n "$FREE" ] || FREE=-1
echo "BK=precheck ok=1 bytes=${SIZE:-0} free=$FREE targetExists=$EX""#;
    join(&[L_PATH, w, L_ROOT, w2, L_REFUSED, L_SIZING, L_RCLONE_KIND, &vars, body])
}

// ---- §3.7.12 restore body (files: newFolder / sourceFolder) ----

const L_RESTORE_FUNCS: &str = r#"say() { printf '%s\n' "$*"; }
step() { STEP=$1; say "==> STEP $1"; }
fail() { EKIND=$1; REASON=${2:-}; STATUS=failed; say "Failed: $1${2:+ ($2)}"; exit 1; }
waitbg() { "$@" & BG=$!; wait "$BG"; }
finish() {
  trap '' HUP INT TERM; trap - EXIT
  if [ -z "$STATUS" ]; then if [ "$CANCELABLE" = 1 ]; then STATUS=cancelled; EKIND=cancelled; else STATUS=interrupted; EKIND=interrupted; fi; fi
  kill_tree
  if [ "$NEWDIR" = 1 ] && [ "$EXTRACTED" != 1 ]; then rm -rf -- "$TARGET" && say "Removed the new folder $TARGET."; fi
  [ -n "$DL" ] && rm -f -- "$DL"
  case "$STATUS" in success|partial) RC=0 ;; cancelled) RC=130 ;; interrupted) RC=143 ;; *) RC=1 ;; esac
  say "BKRESULT rc=$RC status=$STATUS step=$STEP kind=${EKIND:--}"
  free_locks
  exit "$RC"
}"#;

const L_RESTORE_MAIN: &str = r#"RUN=$(date -u +%Y%m%dT%H%M%SZ)-$(od -An -N2 -tx1 /dev/urandom 2>/dev/null | tr -d ' \n')
STATUS=; STEP=precheck; EKIND=; REASON=; CANCELABLE=1; EXTRACTED=0; NEWDIR=0; DL=
trap finish EXIT
trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
step precheck
mkdir -p "$ROOT/locks" "$ROOT/tmp" 2>/dev/null; chmod 0700 "$ROOT/locks" "$ROOT/tmp" 2>/dev/null
lock_7 "$RSKEY" || fail busy
case "$MODE" in sourceFolder) [ -d "$TARGET" ] || fail source_missing; risky_path "$TARGET" && fail other refused_path ;;
  newFolder) [ -e "$TARGET" ] && fail other target_exists; refused_path "$TARGET" && fail other refused_path ;;
  *) fail other mode ;; esac
[ -r "$CONF" ] || fail other config_missing
command -v rclone >/dev/null 2>&1 || fail rclone_missing
step download
DL=$ROOT/tmp/rs-$RUN.tar.gz
say "Downloading $FILE."
waitbg rclone copyto --config "$CONF" "dest:$RDIR/$FILE" "$DL" 2>"$ROOT/tmp/rs-$RUN.err" || { cat "$ROOT/tmp/rs-$RUN.err" 2>/dev/null | tail -n 5; k=$(rclone_kind "$ROOT/tmp/rs-$RUN.err" point_missing); rm -f "$ROOT/tmp/rs-$RUN.err"; fail "$k"; }
rm -f "$ROOT/tmp/rs-$RUN.err"; chmod 0600 "$DL"
[ -f "$DL" ] || fail point_missing
step checksum
if [ -n "$SHA" ]; then GOT=$(sha256sum < "$DL" | cut -c1-64); [ "$GOT" = "$SHA" ] || fail checksum_mismatch; say "SHA-256 matches."; fi
step extract
[ "$MODE" = sourceFolder ] && CANCELABLE=0
[ "$MODE" = newFolder ] && { mkdir -p -- "$TARGET" || fail permission_denied mkdir; NEWDIR=1; }
say "Extracting into $TARGET."
waitbg tar -xzpf "$DL" --strip-components=1 -C "$TARGET" || fail other extract
EXTRACTED=1; CANCELABLE=0
step done
STATUS=success
exit 0"#;

pub fn restore_body(mode: &str, target: &str, file: &str, sha: &str, dest_id: &str, rdir: &str, rskey: &str) -> String {
    let vars = format!(
        "MODE={}; TARGET={}; FILE={}; SHA={}\nCONF=\"$ROOT/destinations/\"{}; RDIR={}; RSKEY={}",
        q(mode),
        q(target),
        q(file),
        q(sha),
        q(&format!("{dest_id}.conf")),
        q(rdir),
        q(rskey)
    );
    join(&[L_PATH, "umask 077", L_ROOT, L_BOOT, L_LOCKS, L_KILLTREE, L_REFUSED, L_RCLONE_KIND, &vars, L_RESTORE_FUNCS, L_RESTORE_MAIN])
}

// ---- §3.7.14 delete job / point ----

pub fn delete_script(id: &str, also_archives: bool, dest_id: &str, rdir: &str, base: &str) -> String {
    let w = r#"umask 077"#;
    let w2 = r#"case "$ROOT" in *"'"*|*%*) echo "BK=delete fail=root"; exit 0 ;; esac
W=$(mktemp -d 2>/dev/null) || { echo "BK=delete fail=tmp"; exit 0; }
trap 'rm -rf "$W"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM"#;
    let main = format!(
        r#"ID={id}; JD="$ROOT/jobs/$ID"; DEL=0; BAD=0
[ -d "$JD" ] || {{ echo "BK=delete fail=gone"; exit 0; }}
mkdir -p "$ROOT/locks" 2>/dev/null
lock_8 "bk-$ID" || {{ echo "BK=delete fail=busy"; exit 0; }}
LINE=
cron_apply() {{
  if ! command -v crontab >/dev/null 2>&1; then CRONST=missing; return 0; fi
  cron_read || {{ undo; echo "BK=delete fail=crontab_read"; exit 0; }}
  cron_drop_job "$ID"
  if other_jobs "$ID" || [ -f "$ROOT/jobs/$ID/job.json" ]; then cron_recover_line 1; else cron_recover_line 0; fi
  cron_commit; cc_r=$?
  [ "$cc_r" = 0 ] || {{ undo; cron_fail "$cc_r" delete; exit 0; }}
  if [ "$CRON_CHANGED" = 1 ]; then CRONST=$1; else CRONST=unchanged; fi
}}
mv "$JD/job.json" "$W/job.json" 2>/dev/null
undo() {{ mv -f "$W/job.json" "$JD/job.json" 2>/dev/null; free_locks; }}
cron_apply removed"#
    );
    let archives = if also_archives {
        format!(
            r#"PAT={}
CONF="$ROOT/destinations/{dest_id}.conf"; RDIR={}
if [ -r "$CONF" ] && command -v rclone >/dev/null 2>&1; then
  rclone lsf --files-only --config "$CONF" "dest:$RDIR" > "$W/ls" 2>/dev/null || : > "$W/ls"
  grep -E "$PAT" "$W/ls" > "$W/del" || :
  while read -r a; do if rclone deletefile --config "$CONF" "dest:$RDIR/$a" 2>/dev/null; then DEL=$((DEL + 1)); rclone deletefile --config "$CONF" "dest:$RDIR/$a.json" 2>/dev/null; else BAD=$((BAD + 1)); fi; done < "$W/del"
else BAD=-1; fi"#,
            q(&archive_pattern("", base)),
            q(rdir)
        )
    } else {
        String::new()
    };
    let tail = r#"DEST=$(sed -n 's/.*"destination":{"id":"\([0-9a-f]*\)".*/\1/p' "$W/job.json")
rm -rf -- "$JD" "$ROOT/runs/$ID"; rm -f -- "$ROOT/status/$ID.last.json"
if [ -n "$DEST" ] && ! grep -l "\"destination\":{\"id\":\"$DEST\"" "$ROOT"/jobs/*/job.json >/dev/null 2>&1; then rm -f -- "$ROOT/destinations/$DEST.conf"; fi
free_locks
rm -f -- "$ROOT/locks/bk-$ID"
if [ -f "$ROOT/locks/rs-$ID" ] && command -v flock >/dev/null 2>&1; then (exec 9>>"$ROOT/locks/rs-$ID" && flock -n 9 && rm -f -- "$ROOT/locks/rs-$ID") 2>/dev/null; fi
echo "BK=delete ok=1 cron=$CRONST deleted=$DEL failed=$BAD""#;
    join(&[L_PATH, w, L_ROOT, w2, L_JFIELD, L_CRON, L_BOOT, L_LOCKS, &main, &archives, tail])
}

pub fn delete_point_script(id: &str, dest_id: &str, rdir: &str, file: &str) -> String {
    let w = r#"umask 077"#;
    let w2 = r#"W=$(mktemp -d 2>/dev/null) || { echo "BK=save fail=tmp"; exit 0; }
trap 'rm -rf "$W"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM"#;
    let body = format!(
        r#"ID={id}; F={}; GONE=0
mkdir -p "$ROOT/locks" 2>/dev/null
lock_8 "bk-$ID" || {{ echo "BK=save fail=busy"; exit 0; }}
CONF="$ROOT/destinations/{dest_id}.conf"; [ -r "$CONF" ] || {{ echo "BK=save fail=config_missing"; exit 0; }}
RDIR={}
if ! rclone deletefile --config "$CONF" "dest:$RDIR/$F" 2> "$W/err"; then k=$(rclone_kind "$W/err" permission_denied); [ "$k" = point_missing ] || {{ echo "BK=save fail=$k"; exit 0; }}; GONE=1; fi
rclone deletefile --config "$CONF" "dest:$RDIR/$F.json" 2> "$W/err" || {{ k=$(rclone_kind "$W/err" permission_denied); [ "$k" = point_missing ] || {{ echo "BK=save fail=$k"; exit 0; }}; [ "$GONE" = 1 ] && {{ echo "BK=save fail=point_missing"; exit 0; }}; }}
free_locks
echo "BK=save ok=1 rev=none serverFolder=none cron=unchanged read=none""#,
        q(file),
        q(rdir)
    );
    join(&[L_PATH, w, L_ROOT, w2, L_BOOT, L_LOCKS, L_RCLONE_KIND, &body])
}

// ---- §3.7.15 repair / orphan / enable-disable ----

fn cron_head() -> String {
    join(&[
        L_PATH,
        "umask 077",
        L_ROOT,
        r#"case "$ROOT" in *"'"*|*%*) echo "BK=save fail=root"; exit 0 ;; esac
W=$(mktemp -d 2>/dev/null) || { echo "BK=save fail=tmp"; exit 0; }
trap 'rm -rf "$W"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM"#,
        L_JFIELD,
        L_CRON,
    ])
}

const CRON_APPLY_ENABLED: &str = r#"cron_apply() {
  if ! command -v crontab >/dev/null 2>&1; then CRONST=missing; return 0; fi
  cron_read || { undo; echo "BK=save fail=crontab_read"; exit 0; }
  cron_drop_job "$ID"
  if [ "$ON" = 1 ]; then printf '%s\n' "$LINE" >> "$W/next"; fi
  if other_jobs "$ID" || [ -f "$ROOT/jobs/$ID/job.json" ]; then cron_recover_line 1; else cron_recover_line 0; fi
  cron_commit; cc_r=$?
  [ "$cc_r" = 0 ] || { undo; cron_fail "$cc_r" save; exit 0; }
  if [ "$CRON_CHANGED" = 1 ]; then CRONST=$1; else CRONST=unchanged; fi
}"#;

pub fn repair_script(id: &str) -> String {
    let body = format!(
        r#"ID={id}; JD="$ROOT/jobs/$ID"
[ -f "$JD/job.json" ] || {{ echo "BK=save fail=gone"; exit 0; }}
undo() {{ :; }}
CRON=$(sed -n 's/.*"schedule":{{"preset":"[a-z]*","cron":"\([0-9*/, -]*\)"}}.*/\1/p' "$JD/job.json")
[ -n "$CRON" ] || {{ echo "BK=save fail=write"; exit 0; }}
REV=$(jfield "$JD/job.json" rev); SF=$(jfield "$JD/job.json" serverFolder); READ=$(cat "$ROOT/.read" 2>/dev/null)
LINE="$CRON /bin/sh '$ROOT/jobs/$ID/run.sh' cron # rigs-job_$ID"
ON=0; grep -q '"enabled":true' "$JD/job.json" && ON=1
{CRON_APPLY_ENABLED}
cron_apply installed
echo "BK=save ok=1 rev=$REV serverFolder=${{SF:-none}} cron=$CRONST read=${{READ:-user}}""#
    );
    cron_head() + &body + "\n"
}

pub fn orphan_script(line: &str) -> String {
    let body = format!(
        r#"LINE={}
command -v crontab >/dev/null 2>&1 || {{ echo "BK=save fail=crontab_read"; exit 0; }}
cron_read || {{ echo "BK=save fail=crontab_read"; exit 0; }}
grep -Fvx -- "$LINE" "$W/cur" > "$W/next" || :
cron_commit; cc_r=$?; [ "$cc_r" = 0 ] || {{ cron_fail "$cc_r" save; exit 0; }}
if [ "$CRON_CHANGED" = 1 ]; then CRONST=removed; else CRONST=unchanged; fi
echo "BK=save ok=1 rev=none serverFolder=none cron=$CRONST read=none""#,
        q(line)
    );
    cron_head() + &body + "\n"
}

pub fn toggle_script(id: &str, on: bool, base_rev: &str) -> String {
    let val = if on { "true" } else { "false" };
    let body = format!(
        r#"ID={id}; JD="$ROOT/jobs/$ID"; ON={}; BASEREV={}
[ -f "$JD/job.json" ] || {{ echo "BK=save fail=gone"; exit 0; }}
CUR=$(jfield "$JD/job.json" rev); [ -z "$BASEREV" ] || [ "$CUR" = "$BASEREV" ] || {{ echo "BK=save fail=rev rev=${{CUR:-none}}"; exit 0; }}
cp -p "$JD/job.json" "$W/old.json"
undo() {{ mv -f "$W/old.json" "$JD/job.json"; }}
REV=$(od -An -N4 -tx1 /dev/urandom 2>/dev/null | tr -d ' \n'); case "$REV" in [0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]) ;; *) echo "BK=save fail=write"; exit 0 ;; esac
sed -e 's/"enabled":true/"enabled":{val}/' -e 's/"enabled":false/"enabled":{val}/' -e "s/\"rev\":\"[0-9a-f]*\"/\"rev\":\"$REV\"/" -e "s/\"updatedAt\":\"[^\"]*\"/\"updatedAt\":\"$(date -u +%Y-%m-%dT%H:%M:%SZ)\"/" "$JD/job.json" > "$W/new.json" && chmod 0640 "$W/new.json" && mv -f "$W/new.json" "$JD/job.json" || {{ echo "BK=save fail=write"; exit 0; }}
CRON=$(sed -n 's/.*"schedule":{{"preset":"[a-z]*","cron":"\([0-9*/, -]*\)"}}.*/\1/p' "$JD/job.json")
[ -n "$CRON" ] || {{ undo; echo "BK=save fail=write"; exit 0; }}
SF=$(jfield "$JD/job.json" serverFolder); READ=$(cat "$ROOT/.read" 2>/dev/null)
LINE="$CRON /bin/sh '$ROOT/jobs/$ID/run.sh' cron # rigs-job_$ID"
{CRON_APPLY_ENABLED}
if [ "$ON" = 1 ]; then cron_apply installed; else cron_apply removed; fi
echo "BK=save ok=1 rev=$REV serverFolder=${{SF:-none}} cron=$CRONST read=${{READ:-user}}""#,
        if on { 1 } else { 0 },
        q(base_rev)
    );
    cron_head() + &body + "\n"
}

// ---- §3.7.16 destination test ----

pub fn test_script(dir: &str) -> String {
    let head = r#"[ -n "${S1+x}" ] || { echo "BK=test ok=0 kind=other"; exit 0; }"#;
    let body = format!(
        r#"umask 077
T=$(mktemp -d 2>/dev/null) || {{ echo "BK=test ok=0 kind=other"; exit 0; }}
chmod 0700 "$T"; trap 'rm -rf "$T"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
printf '%s' "$S1" | base64 -d > "$T/c" 2>/dev/null || {{ echo "BK=test ok=0 kind=other"; exit 0; }}
S1=
command -v rclone >/dev/null 2>&1 || {{ echo "BK=test ok=0 kind=rclone_missing"; exit 0; }}
{L_VER_GE}
RV=$(rclone version 2>/dev/null | sed -n '1s/^rclone v\([0-9][0-9.]*\).*/\1/p'); [ -n "$RV" ] && ver_ge "$RV" '{RCLONE_MIN}' || {{ echo "BK=test ok=0 kind=rclone_missing reason=old_version"; exit 0; }}
{L_RCLONE_KIND}
TO=; command -v timeout >/dev/null 2>&1 && TO="timeout 20"
FL="--contimeout 5s --timeout 15s --retries 1 --low-level-retries 1 --bwlimit 10M"; DIR={}
step_fail() {{ if [ "$1" = 124 ]; then echo "BK=test ok=0 kind=timeout"; else echo "BK=test ok=0 kind=$(rclone_kind "$T/err" "$2")"; fi; tail -n 3 "$T/err" >&2; exit 0; }}
$TO rclone lsf --max-depth 1 $FL --config "$T/c" "dest:$DIR" > /dev/null 2> "$T/err"; r=$?
if [ "$r" != 0 ] && ! grep -qi "directory not found" "$T/err"; then step_fail "$r" destination_auth; fi
printf 'rigs\n' | $TO rclone rcat $FL --config "$T/c" "dest:$DIR/.rigs-test" > /dev/null 2> "$T/err"; r=$?
[ "$r" = 0 ] || step_fail "$r" no_write
CD=1; $TO rclone deletefile $FL --config "$T/c" "dest:$DIR/.rigs-test" > /dev/null 2> "$T/err" || CD=0
echo "BK=test ok=1 canDelete=$CD""#,
        q(dir)
    );
    join(&[head, L_PATH, &body])
}

// ---- §3.7.17 rclone install (run as root through sudo_exec) ----

pub fn rclone_install_script(arch: &str) -> String {
    let (a, sum) = if arch == "arm64" { ("arm64", RCLONE_SUM_ARM64) } else { ("amd64", RCLONE_SUM_AMD64) };
    let v = RCLONE_PIN;
    format!(
        r#"{L_PATH}
umask 022
[ "$(id -u)" = 0 ] || {{ echo "BK=rclone ok=0 fail=root"; exit 0; }}
T=$(mktemp -d 2>/dev/null) || {{ echo "BK=rclone ok=0 fail=download"; exit 0; }}
trap 'rm -rf "$T"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
URL='https://downloads.rclone.org/v{v}/rclone-v{v}-linux-{a}.zip'; SUM='{sum}'
if command -v curl >/dev/null 2>&1; then curl -fsSL --retry 2 --max-time 300 -o "$T/r.zip" "$URL" 2>/dev/null; elif command -v wget >/dev/null 2>&1; then wget -q -T 60 -O "$T/r.zip" "$URL"; else false; fi || {{ echo "BK=rclone ok=0 fail=download"; exit 0; }}
GOT=$( (sha256sum "$T/r.zip" 2>/dev/null || shasum -a 256 "$T/r.zip" 2>/dev/null) | cut -c1-64)
[ "$GOT" = "$SUM" ] || {{ echo "BK=rclone ok=0 fail=checksum"; exit 0; }}
mkdir -p "$T/x"
if command -v unzip >/dev/null 2>&1; then unzip -q -o "$T/r.zip" -d "$T/x"; elif command -v busybox >/dev/null 2>&1; then busybox unzip -q -o "$T/r.zip" -d "$T/x"; elif command -v python3 >/dev/null 2>&1; then python3 -m zipfile -e "$T/r.zip" "$T/x"; else false; fi >/dev/null 2>&1 || {{ echo "BK=rclone ok=0 fail=unzip"; exit 0; }}
B="$T/x/rclone-v{v}-linux-{a}/rclone"; [ -f "$B" ] || {{ echo "BK=rclone ok=0 fail=unzip"; exit 0; }}
mkdir -p /usr/local/bin && {{ install -m 0755 "$B" /usr/local/bin/rclone 2>/dev/null || {{ cp -f "$B" /usr/local/bin/rclone && chmod 0755 /usr/local/bin/rclone; }}; }} || {{ echo "BK=rclone ok=0 fail=install"; exit 0; }}
V=$(/usr/local/bin/rclone version 2>/dev/null | sed -n '1s/^rclone v\([0-9][0-9.]*\).*/\1/p')
[ -n "$V" ] || {{ echo "BK=rclone ok=0 fail=install"; exit 0; }}
echo "BK=rclone ok=1 version=$V"
"#
    )
}

pub fn pkg_install_line(pkg: &str, what: &str) -> Option<String> {
    Some(match pkg {
        "apt-get" => format!("apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y {what}"),
        "dnf" => format!("dnf install -y {what}"),
        "yum" => format!("yum install -y {what}"),
        "apk" => format!("apk add --no-cache {what}"),
        "pacman" => format!("pacman -Sy --noconfirm {what}"),
        "zypper" => format!("zypper --non-interactive install {what}"),
        _ => return None,
    })
}

pub fn rclone_pkg_script(pkg: &str) -> Option<String> {
    let line = pkg_install_line(pkg, "rclone")?;
    Some(format!(
        r#"{L_PATH}
{L_VER_GE}
[ "$(id -u)" = 0 ] || {{ echo "BK=rclone ok=0 fail=root"; exit 0; }}
{{ {line}; }} >/dev/null 2>&1 < /dev/null || {{ echo "BK=rclone ok=0 fail=pkg"; exit 0; }}
V=$(rclone version 2>/dev/null | sed -n '1s/^rclone v\([0-9][0-9.]*\).*/\1/p')
[ -n "$V" ] || {{ echo "BK=rclone ok=0 fail=pkg"; exit 0; }}
ver_ge "$V" '{RCLONE_MIN}' || {{ echo "BK=rclone ok=0 fail=old_version version=$V"; exit 0; }}
echo "BK=rclone ok=1 version=$V"
"#
    ))
}

pub fn rclone_manual_commands(arch: &str) -> String {
    let (a, sum) = if arch == "arm64" { ("arm64", RCLONE_SUM_ARM64) } else { ("amd64", RCLONE_SUM_AMD64) };
    let v = RCLONE_PIN;
    format!(
        "curl -fsSL -o /tmp/rclone.zip https://downloads.rclone.org/v{v}/rclone-v{v}-linux-{a}.zip\necho \"{sum}  /tmp/rclone.zip\" | sha256sum -c -\nunzip -q -o /tmp/rclone.zip -d /tmp/rclone\nsudo install -m 0755 /tmp/rclone/rclone-v{v}-linux-{a}/rclone /usr/local/bin/rclone\nrm -rf /tmp/rclone /tmp/rclone.zip\nrclone version"
    )
}

// ---- §3.7.18 cron install / start (as root) ----

pub fn cron_script(install: bool) -> String {
    let start = "systemctl enable --now cron 2>/dev/null || systemctl enable --now crond 2>/dev/null || systemctl enable --now cronie 2>/dev/null || service cron start 2>/dev/null || service crond start 2>/dev/null || rc-service dcron start 2>/dev/null";
    if install {
        format!(
            r#"{L_PATH}
if command -v apt-get >/dev/null 2>&1; then cmd='apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y cron'; elif command -v dnf >/dev/null 2>&1; then cmd='dnf install -y cronie'; elif command -v yum >/dev/null 2>&1; then cmd='yum install -y cronie'; elif command -v apk >/dev/null 2>&1; then cmd='apk add --no-cache dcron'; elif command -v pacman >/dev/null 2>&1; then cmd='pacman -Sy --noconfirm cronie'; elif command -v zypper >/dev/null 2>&1; then cmd='zypper --non-interactive install cronie'; else echo "ERROR:packageManager"; exit 1; fi
sh -c "$cmd" </dev/null >/tmp/rigs-cron-install.log 2>&1 || {{ tail -n 5 /tmp/rigs-cron-install.log >&2; echo "ERROR:install"; exit 1; }}
rm -f /tmp/rigs-cron-install.log
{{ {start}; }} >/dev/null 2>&1
echo OK
"#
        )
    } else {
        format!("{L_PATH}\n{{ {start}; }} >/dev/null 2>&1 || {{ echo \"ERROR:start\"; exit 1; }}\necho OK\n")
    }
}
